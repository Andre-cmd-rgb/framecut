//! The pictures of the clip in the source viewer: when each is really shown, and how the
//! engine is made to show them.
//!
//! A clip's frame rate only says roughly when its pictures change: phones write variable
//! rates, and cameras drift below the rate on the label. Stepping, marks and the scrub bar go
//! by the times in the file ([`fc_media::FrameTimes`]), read once per clip on a thread
//! ([`PictureTimes`]). Until they are known, or when no provider can read them, the clip's
//! nominal frame grid stands in; marks set on it move to the pictures they were set on once
//! those are known ([`SourceGrid::settle`]).
//!
//! The engine plays the clip as a one-clip sequence on a nominal grid, one tick a frame. Each
//! tick shows the picture on screen half a frame into it, so rounded or drifting timestamps
//! don't flip it to a neighbour ([`SourceTransport`]). Where no tick falls inside the picture
//! asked for (two pictures in one tick, or a grid that has drifted), the program starts a
//! little later instead ([`Program::Source`]'s `offset`), so that one does.

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use fc_core::{FrameRate, MediaId, Rational, Rounding, Time};
use fc_media::{DecodeControl, FrameTimes, ProviderRegistry};
use fc_playback::trace::SeekIntent;
use futures::channel::oneshot;
use gpui::Context;

use crate::media::Marks;
use crate::transport::{Listener, Program, Transport, TransportStatus, TransportSubscription};
use crate::workspace::{ViewerMode, Workspace};

fn half(t: Time) -> Time {
    t.scale(Rational::new(1, 2))
}

/// When a clip's pictures are shown, in source time (zero is where the clip starts).
#[derive(Debug, PartialEq, Eq)]
pub struct Pictures {
    times: FrameTimes,
    start: Time,
    /// The picture on screen at source time zero; the ones before it are never shown.
    first: usize,
}

impl Pictures {
    /// `start` is the clip's source time zero on the file's own clock.
    pub fn new(times: FrameTimes, start: Time) -> Pictures {
        Pictures {
            first: times.index_at(start),
            times,
            start,
        }
    }

    fn time(&self, index: usize) -> Time {
        (self.times.time(index) - self.start).max(Time::ZERO)
    }

    fn end(&self) -> Time {
        (self.times.end() - self.start).max(Time::ZERO)
    }
}

/// The pictures the source viewer steps over: the file's own, or the nominal frame grid.
#[derive(Debug, Clone)]
pub struct SourceGrid {
    rate: FrameRate,
    duration: Time,
    pictures: Option<Arc<Pictures>>,
}

impl SourceGrid {
    pub fn new(rate: FrameRate, duration: Time, pictures: Option<Arc<Pictures>>) -> SourceGrid {
        SourceGrid {
            rate,
            duration,
            pictures,
        }
    }

    fn count(&self) -> i64 {
        match &self.pictures {
            Some(p) => i64::try_from(p.times.len() - p.first).unwrap_or(i64::MAX),
            None => self.rate.frame_at(self.duration, Rounding::Down).max(1),
        }
    }

    fn index_at(&self, time: Time) -> i64 {
        let index = match &self.pictures {
            Some(p) => {
                let index = p.times.index_at(time.max(Time::ZERO) + p.start);
                i64::try_from(index.saturating_sub(p.first)).unwrap_or(i64::MAX)
            }
            None => self.rate.frame_at(time.max(Time::ZERO), Rounding::Down),
        };
        index.min(self.count() - 1)
    }

    /// When picture `index` is first shown; for the count, when the last one ends.
    fn begin(&self, index: i64) -> Time {
        let index = index.clamp(0, self.count());
        match &self.pictures {
            Some(p) => p.time(p.first + usize::try_from(index).unwrap_or(0)),
            None => self.rate.time_of_frame(index),
        }
    }

    /// When the picture on screen at `time` was first shown.
    pub fn picture_at(&self, time: Time) -> Time {
        self.begin(self.index_at(time))
    }

    /// When the picture on screen at `time` gives way to the next, or the clip ends: an out
    /// mark on that picture.
    pub fn picture_end(&self, time: Time) -> Time {
        self.begin(self.index_at(time) + 1)
    }

    /// The picture `count` pictures after (before, if negative) the one on screen at `time`,
    /// inside the clip.
    pub fn step(&self, time: Time, count: i64) -> Time {
        let last = self.count() - 1;
        self.begin(self.index_at(time).saturating_add(count).clamp(0, last))
    }

    /// The picture on screen `by` later (earlier, if negative) than `time`; always another
    /// one, while there is one.
    pub fn jump(&self, time: Time, by: Time) -> Time {
        let at = self.index_at(time);
        let to = self.index_at((time + by).max(Time::ZERO));
        let one = if by.is_negative() { -1 } else { 1 };
        self.step(time, if to == at { one } else { to - at })
    }

    /// The picture whose number is `frame`, counted at the nominal rate as timecodes show it
    /// (see [`crate::timecode::picture_timecode`]); between two numbers, the one before.
    pub fn numbered(&self, frame: i64) -> Time {
        // Numbers go to the nearest frame, so this one's end half a frame after its start.
        let end = self.rate.time_of_frame(frame.max(0)) + half(self.rate.frame_duration());
        let index = self.index_at(end);
        let next = index > 0 && self.begin(index) >= end;
        self.begin(index - i64::from(next))
    }

    /// The last picture.
    pub fn last(&self) -> Time {
        self.begin(self.count() - 1)
    }

    /// `marks`, with those set on the nominal grid moved to the pictures that were on screen
    /// then: each nominal frame shows the one in its middle. A mark where a picture starts
    /// stays: it was most likely set on that one.
    pub fn settle(&self, marks: Marks) -> Marks {
        let half = half(self.rate.frame_duration());
        let settled = |t: Time| self.picture_at(t) == t || t == self.begin(self.count());
        let mark_in = |t: Time| {
            if settled(t) {
                t
            } else {
                self.picture_at(t + half)
            }
        };
        let mark_out = |t: Time| {
            if settled(t) {
                return t;
            }
            let end = self.picture_end(t - half);
            // Not past the clip's length, as when it was set.
            if t <= self.duration {
                end.min(self.duration)
            } else {
                end
            }
        };
        Marks {
            mark_in: marks.mark_in.map(mark_in),
            mark_out: marks.mark_out.map(mark_out),
        }
    }

    /// The source time a program tick shows when the program starts nowhere special.
    fn plain_offset(&self) -> Time {
        half(self.rate.frame_duration())
    }

    /// The program tick that shows picture `index`, and the offset the program needs for it:
    /// `offset` itself while a tick then falls well inside the picture.
    fn place(&self, index: i64, offset: Time) -> (i64, Time) {
        let frame = self.rate.frame_duration();
        let begin = self.begin(index);
        // Near the start of a picture that stays on screen for long, so playing on from it
        // doesn't skip most of it.
        let shown = (self.begin(index + 1) - begin).min(frame);
        let middle = begin + half(shown);
        let slack = shown.scale(Rational::new(3, 8));
        let tick = self
            .rate
            .frame_at((middle - offset).max(Time::ZERO), Rounding::Nearest);
        let at = offset + self.rate.time_of_frame(tick);
        if (at - middle).max(middle - at) <= slack {
            return (tick, offset);
        }
        let from = (middle - half(frame)).max(Time::ZERO);
        let tick = self.rate.frame_at(from, Rounding::Down);
        (tick, middle - self.rate.time_of_frame(tick))
    }

    /// How many ticks a program that starts at `offset` has.
    fn ticks(&self, offset: Time) -> i64 {
        match &self.pictures {
            // Up to the last tick that still shows the last picture.
            Some(p) => self
                .rate
                .frame_at((p.end() - offset).max(Time::ZERO), Rounding::Up),
            None => self.rate.frame_at(self.duration, Rounding::Down),
        }
    }
}

struct State {
    /// The clip, as the workspace loaded it.
    program: Option<Program>,
    grid: SourceGrid,
    offset: Time,
}

impl State {
    /// The program for the engine: the clip's, shifted and as long as its pictures need.
    fn shifted(&self) -> Option<Program> {
        let mut program = self.program.clone()?;
        if let Program::Source {
            frame_rate,
            duration,
            offset,
            ..
        } = &mut program
        {
            *duration = frame_rate.time_of_frame(self.grid.ticks(self.offset));
            *offset = self.offset;
        }
        Some(program)
    }

    /// The picture a program time shows, in source time.
    fn picture(&self, status: TransportStatus) -> TransportStatus {
        TransportStatus {
            time: self.grid.picture_at(self.offset + status.time),
            ..status
        }
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// The source viewer's transport: times are the pictures' own times, whatever grid the
/// transport underneath plays on.
pub struct SourceTransport {
    inner: Rc<dyn Transport>,
    /// Shared with the listeners, which the engine calls from its present thread. Never held
    /// while calling `inner`, which may call them.
    state: Arc<Mutex<State>>,
}

impl SourceTransport {
    pub fn new(inner: Rc<dyn Transport>) -> SourceTransport {
        let grid = SourceGrid::new(FrameRate::FPS_24, Time::ZERO, None);
        SourceTransport {
            inner,
            state: Arc::new(Mutex::new(State {
                program: None,
                offset: grid.plain_offset(),
                grid,
            })),
        }
    }

    /// The pictures of the clip loaded.
    pub fn grid(&self) -> SourceGrid {
        lock(&self.state).grid.clone()
    }

    /// Goes by `pictures` from now on (`None`: by the nominal grid), if `media` is still the
    /// clip loaded. Returns whether that is new.
    pub fn set_pictures(&self, media: MediaId, pictures: Option<Arc<Pictures>>) -> bool {
        let program = {
            let mut st = lock(&self.state);
            let loaded =
                matches!(&st.program, Some(Program::Source { media: m, .. }) if *m == media);
            if !loaded || st.grid.pictures == pictures {
                return false;
            }
            st.grid.pictures = pictures;
            st.shifted()
        };
        if let Some(p) = program {
            self.inner.load(p);
        }
        true
    }

    /// Makes the program one that can show the picture at `time`, and returns where the picture
    /// is in it.
    fn ready_for(&self, time: Time) -> Time {
        let (moved, to) = {
            let mut st = lock(&self.state);
            let (tick, offset) = st.grid.place(st.grid.index_at(time), st.offset);
            let moved = offset != st.offset;
            st.offset = offset;
            let program = if moved { st.shifted() } else { None };
            (program, st.grid.rate.time_of_frame(tick))
        };
        if let Some(p) = moved {
            self.inner.load(p);
        }
        to
    }
}

impl Transport for SourceTransport {
    fn load(&self, program: Program) {
        let shifted = {
            let mut st = lock(&self.state);
            let same = match (&st.program, &program) {
                (Some(Program::Source { media: a, .. }), Program::Source { media: b, .. }) => {
                    a == b
                }
                _ => false,
            };
            let rate = program.frame_rate();
            let pictures = st.grid.pictures.take().filter(|_| same);
            let keep = same && st.grid.rate == rate;
            st.grid = SourceGrid::new(rate, program.duration(), pictures);
            if !keep {
                st.offset = st.grid.plain_offset();
            }
            st.program = Some(program);
            st.shifted()
        };
        if let Some(p) = shifted {
            self.inner.load(p);
        }
    }

    fn unload(&self) {
        {
            let mut st = lock(&self.state);
            st.program = None;
            st.grid = SourceGrid::new(st.grid.rate, Time::ZERO, None);
            st.offset = st.grid.plain_offset();
        }
        self.inner.unload();
    }

    fn play(&self, rate: Rational) {
        self.inner.play(rate);
    }

    fn pause(&self) {
        self.inner.pause();
    }

    fn seek(&self, time: Time) {
        let to = self.ready_for(time);
        self.inner.seek(to);
    }

    fn scrub(&self, time: Time, intent: SeekIntent) {
        let to = self.ready_for(time);
        self.inner.scrub(to, intent);
    }

    /// Two of its pictures may need two programs ([`SourceTransport::ready_for`]).
    fn show_pair(&self, _: Time, _: Time) -> bool {
        false
    }

    fn frame_at(&self, time: Time) -> Time {
        lock(&self.state).grid.picture_at(time)
    }

    fn status(&self) -> TransportStatus {
        let status = self.inner.status();
        lock(&self.state).picture(status)
    }

    fn subscribe(&self, listener: Listener) -> TransportSubscription {
        let state = Arc::clone(&self.state);
        self.inner.subscribe(Box::new(move |status| {
            let status = lock(&state).picture(status);
            listener(status);
        }))
    }

    fn supports_rate(&self, rate: Rational) -> bool {
        self.inner.supports_rate(rate)
    }

    fn activate(&self) {
        self.inner.activate();
    }
}

/// Which file's times to read: another path, or the same file changed, is another key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PictureSource {
    pub path: PathBuf,
    /// Distinguishes versions of the file.
    pub stamp: fc_catalog::FileStamp,
    pub stream: u32,
    /// The clip's source time zero on the file's clock.
    pub start: Time,
}

/// A finished read. `None` when the times can't be read: the nominal grid stays.
#[derive(Debug)]
pub struct PicturesRead {
    pub media: MediaId,
    source: PictureSource,
    pictures: Option<Arc<Pictures>>,
}

/// The picture times read so far, one entry per clip opened. They take a few bytes for a
/// constant-rate clip, so none is ever dropped while the project is open.
#[derive(Debug, Default)]
pub struct PictureTimes {
    known: HashMap<MediaId, (PictureSource, Option<Arc<Pictures>>)>,
    /// The read under way, cancelled by moving `generation` on.
    reading: Option<(MediaId, PictureSource)>,
    generation: Arc<AtomicU64>,
}

impl PictureTimes {
    /// The clip in the source viewer. Its times if they are known; otherwise reads them on a
    /// thread, which `done` hears about, in place of any read for another clip.
    pub fn want(
        &mut self,
        media: MediaId,
        source: PictureSource,
        providers: &ProviderRegistry,
        done: impl FnOnce(PicturesRead) + Send + 'static,
    ) -> Option<Arc<Pictures>> {
        let wanted = (media, source);
        if self.reading.as_ref() == Some(&wanted) {
            return None;
        }
        self.cancel();
        if let Some((known, pictures)) = self.known.get(&media)
            && *known == wanted.1
        {
            return pictures.clone();
        }
        let control = DecodeControl::current(&self.generation);
        let providers = providers.clone();
        let (media, source) = wanted.clone();
        let read = move || {
            let pictures = match providers.frame_times(&source.path, source.stream, &control) {
                Ok(times) => Some(Arc::new(Pictures::new(times, source.start))),
                Err(e) if e.is_cancelled() => return,
                Err(e) => {
                    log::info!(
                        "{}: stepping by the nominal frame rate ({e})",
                        source.path.display()
                    );
                    None
                }
            };
            done(PicturesRead {
                media,
                source,
                pictures,
            });
        };
        match std::thread::Builder::new()
            .name("framecut-frame-times".into())
            .spawn(read)
        {
            Ok(_) => self.reading = Some(wanted),
            Err(e) => log::warn!("cannot read picture times: {e}"),
        }
        None
    }

    /// Stops reading: no clip is open, or another one.
    pub fn cancel(&mut self) {
        if self.reading.take().is_some() {
            self.generation.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Keeps a finished read. Its pictures, if it is the one that was wanted and found any.
    pub fn finished(&mut self, read: PicturesRead) -> Option<Arc<Pictures>> {
        let PicturesRead {
            media,
            source,
            pictures,
        } = read;
        let wanted = (media, source);
        if self.reading.as_ref() != Some(&wanted) {
            return None;
        }
        self.reading = None;
        self.known.insert(media, (wanted.1, pictures.clone()));
        pictures
    }

    /// Another project: its clips are other files.
    pub fn clear(&mut self) {
        self.cancel();
        self.known.clear();
    }
}

impl Workspace {
    /// Reads when the pictures of the clip in the source viewer are shown, once it is looked
    /// at and unless that is known already.
    pub(crate) fn read_picture_times(&mut self, cx: &mut Context<Self>) {
        if self.effective_viewer() != ViewerMode::Source {
            return;
        }
        let wanted = self.selected_media.and_then(|id| {
            let original = &self.library.catalog.get(id)?.original;
            let (stream, _) = original.video()?;
            let source = PictureSource {
                path: original.path().to_path_buf(),
                stamp: original.stamp,
                stream: stream.index,
                start: stream.start.unwrap_or(Time::ZERO),
            };
            Some((id, source))
        });
        let Some((id, source)) = wanted else {
            self.picture_times.cancel();
            return;
        };
        let (tx, rx) = oneshot::channel();
        let known = self
            .picture_times
            .want(id, source, &self.providers, move |read| {
                let _ = tx.send(read);
            });
        let is_known = known.is_some();
        // Not known: the file changed, or its times can't be read. Those of the file that was
        // there before are not this one's.
        self.use_pictures(id, known, cx);
        if is_known {
            return;
        }
        // Ends without an answer when the read is cancelled or none was started.
        cx.spawn(async move |this, cx| {
            let Ok(read) = rx.await else { return };
            let _ = this.update(cx, |this, cx| {
                let id = read.media;
                if let Some(pictures) = this.picture_times.finished(read) {
                    this.use_pictures(id, Some(pictures), cx);
                }
            });
        })
        .detach();
    }

    fn use_pictures(
        &mut self,
        id: MediaId,
        pictures: Option<Arc<Pictures>>,
        cx: &mut Context<Self>,
    ) {
        // What a nominal frame shows is the picture on screen in its middle.
        let shown = self.source_time + half(self.source_frame_rate().frame_duration());
        let known = pictures.is_some();
        if !self.source_transport.set_pictures(id, pictures) {
            return;
        }
        if known && let Some(marks) = self.marks.get_mut(&id) {
            let settled = self.source_transport.grid().settle(*marks);
            if *marks != settled {
                *marks = settled;
                self.marks_rev += 1;
                cx.notify();
            }
        }
        if self.source_rate.is_zero() {
            self.seek_source(shown, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::Path;
    use std::sync::mpsc;
    use std::time::Duration;

    use fc_core::TimeBase;
    use fc_media::{
        ChromaSubsampling, ColorPrimaries, ColorRange, ColorTags, Container, EncodePreferences,
        MatrixCoefficients, ProResProfile, RateControl, Rgba16Picture, TransferCharacteristic,
        VideoCodec, VideoEncoding, WriterSpec,
    };
    use fc_playback::plan::{FramePlan, Target};
    use fc_playback::{
        AudioSource, EngineConfig, ResolvedSource, SinkError, SinkPresent, SourceResolver,
        VideoSink,
    };
    use fc_power::{MachineInfo, PowerObservation, PreviewCeiling, UserOverride, decide};
    use fc_render::{Finish, OutputEncoding};

    use super::*;
    use crate::playback::PlaybackHub;
    use crate::testing::{TempDir, registry};
    use crate::transport::Slot;

    const MEDIA: MediaId = MediaId(3);

    fn ms() -> TimeBase {
        TimeBase::new(1, 1000)
    }

    fn at(ticks: i64) -> Time {
        Time::from_ticks(ticks, ms())
    }

    fn pictures(ticks: &[i64], last: i64) -> Arc<Pictures> {
        let times = FrameTimes::new(ms(), ticks.to_vec(), Some(last)).unwrap();
        Arc::new(Pictures::new(times, Time::ZERO))
    }

    /// Around 30 pictures a second with dropped, late and doubled ones, as phones write.
    const PHONE: [i64; 12] = [0, 33, 66, 100, 108, 133, 400, 433, 441, 450, 3000, 3033];

    #[test]
    fn stepping_and_marks_use_the_pictures_own_times() {
        let grid = SourceGrid::new(FrameRate::FPS_30, at(3066), Some(pictures(&PHONE, 33)));
        let mut t = Time::ZERO;
        for next in &PHONE[1..] {
            assert_eq!(grid.picture_end(t), at(*next));
            t = grid.step(t, 1);
            assert_eq!(t, at(*next));
        }
        assert_eq!(grid.step(t, 1), t, "stops at the last picture");
        assert_eq!(grid.picture_end(t), at(3066));
        assert_eq!(grid.last(), at(3033));
        assert_eq!(grid.step(t, -2), at(450));
        assert_eq!(grid.step(t, -100), Time::ZERO);
        // Anywhere inside a picture is that picture.
        assert_eq!(grid.picture_at(at(399)), at(133));
        assert_eq!(grid.picture_at(at(9999)), at(3033));
        // A second on from 0.45 s is still that picture, so the jump goes to the next.
        assert_eq!(grid.jump(at(450), Time::from_secs_int(1)), at(3000));
        assert_eq!(grid.jump(at(3033), Time::from_secs_int(-1)), at(450));
        assert_eq!(grid.jump(at(3033), Time::from_secs_int(1)), at(3033));
    }

    #[test]
    fn a_typed_timecode_finds_the_picture_that_shows_it() {
        use crate::timecode::{picture_timecode, timecode_of_frame};
        let rate = FrameRate::new(24_000, 1001);
        // What a file that counts milliseconds says, and the grid before it is read.
        let ticks: Vec<i64> = (0..200)
            .map(|i| rate.time_of_frame(i).to_ticks(ms(), Rounding::Nearest))
            .collect();
        let read = SourceGrid::new(rate, at(8342), Some(pictures(&ticks, 42)));
        let nominal = SourceGrid::new(rate, at(8342), None);
        for grid in [read, nominal] {
            for n in 0..200 {
                let t = grid.numbered(n);
                assert_eq!(t, grid.picture_at(t));
                assert_eq!(picture_timecode(t, rate), timecode_of_frame(n, rate));
            }
            assert_eq!(grid.numbered(5000), grid.last());
            assert_eq!(grid.numbered(-3), Time::ZERO);
        }
        // Between pictures far apart: the one on screen then.
        let phone = SourceGrid::new(FrameRate::FPS_30, at(3066), Some(pictures(&PHONE, 33)));
        assert_eq!(phone.numbered(30), at(450));
    }

    #[test]
    fn the_nominal_grid_stands_in_until_the_times_are_known() {
        let rate = FrameRate::FPS_24;
        let grid = SourceGrid::new(rate, Time::from_secs_int(1), None);
        let f = |i| rate.time_of_frame(i);
        assert_eq!(grid.step(f(3), 1), f(4));
        assert_eq!(grid.picture_end(f(3)), f(4));
        assert_eq!(grid.last(), f(23));
        assert_eq!(grid.jump(f(2), Time::from_secs_int(-1)), Time::ZERO);
        assert_eq!(grid.picture_at(Time::from_secs_int(5)), f(23));
        let empty = SourceGrid::new(rate, Time::ZERO, None);
        assert_eq!(
            (empty.last(), empty.step(f(3), 1)),
            (Time::ZERO, Time::ZERO)
        );
    }

    #[test]
    fn a_clip_that_starts_before_its_time_zero_begins_with_the_picture_shown_there() {
        let times = FrameTimes::new(ms(), vec![900, 940, 980, 1020, 1060], Some(40)).unwrap();
        let shown = Arc::new(Pictures::new(times, Time::from_secs_int(1)));
        let grid = SourceGrid::new(FrameRate::FPS_24, at(100), Some(shown));
        assert_eq!(grid.picture_at(Time::ZERO), Time::ZERO);
        assert_eq!(grid.step(Time::ZERO, 1), at(20));
        assert_eq!(grid.step(at(20), -5), Time::ZERO);
        assert_eq!(grid.last(), at(60));
    }

    /// Keeps the program and time it was given, and counts the programs.
    #[derive(Default)]
    struct Recorder {
        program: RefCell<Option<Program>>,
        time: RefCell<Time>,
        loads: RefCell<usize>,
        intents: RefCell<Vec<SeekIntent>>,
    }

    impl Transport for Recorder {
        fn load(&self, program: Program) {
            *self.program.borrow_mut() = Some(program);
            *self.loads.borrow_mut() += 1;
        }
        fn unload(&self) {
            *self.program.borrow_mut() = None;
        }
        fn play(&self, _: Rational) {}
        fn pause(&self) {}
        fn seek(&self, time: Time) {
            *self.time.borrow_mut() = time;
        }
        fn scrub(&self, time: Time, intent: SeekIntent) {
            self.seek(time);
            self.intents.borrow_mut().push(intent);
        }
        fn show_pair(&self, _: Time, _: Time) -> bool {
            false
        }
        fn frame_at(&self, time: Time) -> Time {
            time
        }
        fn status(&self) -> TransportStatus {
            TransportStatus {
                time: *self.time.borrow(),
                rate: Rational::ZERO,
            }
        }
        fn supports_rate(&self, _: Rational) -> bool {
            true
        }
        fn activate(&self) {}
        fn subscribe(&self, _: Listener) -> TransportSubscription {
            TransportSubscription::new(|| {})
        }
    }

    impl Recorder {
        /// The source time an engine shows a picture of now.
        fn source_time(&self) -> Time {
            let Some(Program::Source {
                frame_rate,
                duration,
                offset,
                ..
            }) = *self.program.borrow()
            else {
                panic!("no source program");
            };
            let time = *self.time.borrow();
            assert!(time < duration, "{time:?} is past the program's end");
            let tick = frame_rate.frame_at(time, Rounding::Down);
            assert_eq!(time, frame_rate.time_of_frame(tick), "on the grid");
            offset + time
        }
    }

    fn source(rate: FrameRate, duration: Time) -> Program {
        Program::Source {
            media: MEDIA,
            frame_rate: rate,
            duration,
            has_video: true,
            has_audio: false,
            offset: Time::ZERO,
        }
    }

    fn check_every_picture(rate: FrameRate, ticks: &[i64], last: i64) -> usize {
        let inner = Rc::new(Recorder::default());
        let transport = SourceTransport::new(Rc::clone(&inner) as _);
        transport.load(source(rate, at(ticks[ticks.len() - 1] + last)));
        assert!(transport.set_pictures(MEDIA, Some(pictures(ticks, last))));
        *inner.loads.borrow_mut() = 0;
        let shown = |i: usize| {
            let t = inner.source_time();
            let end = ticks.get(i + 1).map_or(ticks[i] + last, |t| *t);
            assert!(at(ticks[i]) <= t && t < at(end), "picture {i} at {t:?}");
            assert_eq!(transport.status().time, at(ticks[i]));
        };
        for (i, tick) in ticks.iter().enumerate() {
            transport.seek(at(*tick));
            shown(i);
        }
        for (i, tick) in ticks.iter().enumerate().rev() {
            transport.seek(at(*tick));
            shown(i);
        }
        *inner.loads.borrow()
    }

    #[test]
    fn every_picture_can_be_shown_whatever_the_grid() {
        check_every_picture(FrameRate::FPS_30, &PHONE, 33);
        // The rate on the label is 2% too high: the grid drifts away by a frame every 50, and
        // the program is shifted only when it has drifted by three eighths of one.
        let slow: Vec<i64> = (0..3000).map(|i| i * 34).collect();
        let loads = check_every_picture(FrameRate::FPS_30, &slow, 34);
        assert!((1..400).contains(&loads), "{loads} programs for 6000 steps");
        // Rounded to milliseconds, a constant rate never needs another program.
        let rate = FrameRate::new(24_000, 1001);
        let rounded: Vec<i64> = (0..3000)
            .map(|i| rate.time_of_frame(i).to_ticks(ms(), Rounding::Nearest))
            .collect();
        assert_eq!(check_every_picture(rate, &rounded, 42), 0);
    }

    /// The engine hears that the pointer still moves, and of the picture under it.
    #[test]
    fn a_scrub_reaches_the_engine_as_one() {
        let inner = Rc::new(Recorder::default());
        let transport = SourceTransport::new(Rc::clone(&inner) as _);
        let ticks = [0, 40, 90, 120];
        transport.load(source(FrameRate::FPS_25, at(160)));
        assert!(transport.set_pictures(MEDIA, Some(pictures(&ticks, 40))));
        for intent in [SeekIntent::Dragging, SeekIntent::Settle] {
            transport.scrub(at(100), intent);
            assert_eq!(transport.status().time, at(90));
        }
        assert_eq!(
            *inner.intents.borrow(),
            [SeekIntent::Dragging, SeekIntent::Settle]
        );
    }

    #[test]
    fn another_clip_forgets_the_pictures_of_the_last() {
        let inner = Rc::new(Recorder::default());
        let transport = SourceTransport::new(Rc::clone(&inner) as _);
        let program = source(FrameRate::FPS_30, at(3066));
        transport.load(program.clone());
        let known = pictures(&PHONE, 33);
        let known = || Some(Arc::clone(&known));
        assert!(transport.set_pictures(MEDIA, known()));
        assert!(!transport.set_pictures(MEDIA, known()), "known");
        assert!(!transport.set_pictures(MediaId(8), known()));
        // The same clip again (its proxy was verified, for one) keeps them.
        transport.load(program.clone());
        assert_eq!(transport.frame_at(at(399)), at(133));
        transport.unload();
        transport.load(program.clone());
        let frame = |i| FrameRate::FPS_30.time_of_frame(i);
        assert_eq!(transport.frame_at(at(399)), frame(11));
        // The file was replaced: its old times don't outlive the wait for the new ones, which
        // may never come.
        assert!(transport.set_pictures(MEDIA, known()));
        transport.load(program);
        assert!(transport.set_pictures(MEDIA, None));
        assert_eq!(transport.frame_at(at(399)), frame(11));
        assert_eq!(
            inner.program.borrow().as_ref().unwrap().duration(),
            frame(91)
        );
    }

    #[test]
    fn marks_set_before_the_times_are_known_move_to_their_pictures() {
        let rate = FrameRate::FPS_30;
        let duration = at(3066);
        let nominal = SourceGrid::new(rate, duration, None);
        let read = SourceGrid::new(rate, duration, Some(pictures(&PHONE, 33)));
        let marks = |i, o| Marks {
            mark_in: Some(i),
            mark_out: Some(o),
        };
        let shown = |n| rate.time_of_frame(n) + half(rate.frame_duration());
        for (a, b) in [(1, 2), (4, 11), (11, 13), (0, 90)] {
            // Marked while frame `a` and then `b` of the nominal grid were on screen.
            let set = marks(
                rate.time_of_frame(a),
                nominal.picture_end(rate.time_of_frame(b)),
            );
            let moved = read.settle(set);
            assert_eq!(moved.mark_in, Some(read.picture_at(shown(a))), "{a}");
            let end = read.picture_end(shown(b)).min(duration);
            assert_eq!(moved.mark_out, Some(end), "{b}");
            assert!(moved.range(None).is_some());
            assert_eq!(read.settle(moved), moved, "moves once");
        }
        // Marks on pictures stay, on the shortest and at the end too.
        for (i, o) in [(441, 450), (100, 108), (3033, 3066)] {
            let m = marks(at(i), at(o));
            assert_eq!(read.settle(m), m);
        }
        assert_eq!(read.settle(Marks::default()), Marks::default());
    }

    /// Records when each picture shown starts, on the file's clock.
    #[derive(Debug)]
    struct Screen(Mutex<mpsc::Sender<Time>>);

    impl VideoSink for Screen {
        fn target(&self, output: OutputEncoding) -> Target {
            Target {
                width: 320,
                height: 240,
                finish: Finish {
                    output,
                    dither_bits: Some(8),
                },
                matte: [0.0; 3],
                device: 0,
                surface: 0,
            }
        }
        fn show_plan(&self, plan: &FramePlan<'_>) -> Result<SinkPresent, SinkError> {
            let picture = plan
                .top_picture()
                .ok_or_else(|| SinkError::Failed("no gaps in a source clip".into()))?;
            let _ = self.0.lock().unwrap().send(picture.frame.frame().pts);
            Ok(SinkPresent::default())
        }
        fn show_gap(&self) -> Result<SinkPresent, SinkError> {
            Err(SinkError::Failed("no gaps in a source clip".into()))
        }
    }

    #[derive(Debug)]
    struct Only(ResolvedSource);

    impl SourceResolver for Only {
        fn preview(&self, media: MediaId, _: PreviewCeiling) -> Option<ResolvedSource> {
            self.original(media)
        }
        fn original(&self, media: MediaId) -> Option<ResolvedSource> {
            (media == MEDIA).then(|| self.0.clone())
        }
        fn unsupported_color(&self, _: MediaId) -> Option<String> {
            None
        }
        fn audio(&self, media: MediaId, original: bool) -> Option<AudioSource> {
            AudioSource::from_pictures(self, media, original)
        }
    }

    /// Writes a picture at each of `ticks` of a millisecond grid.
    fn write_clip(path: &Path, ticks: &[i64]) {
        let (width, height) = (320, 240);
        let spec = WriterSpec {
            container: Container::Mov,
            video: VideoEncoding {
                codec: VideoCodec::ProRes(ProResProfile::Proxy),
                width,
                height,
                frame_rate: FrameRate::new(1000, 1),
                bit_depth: 10,
                chroma: ChromaSubsampling::Cs422,
                color: ColorTags {
                    matrix: MatrixCoefficients::Bt709,
                    primaries: ColorPrimaries::Bt709,
                    transfer: TransferCharacteristic::Bt709,
                    range: ColorRange::Limited,
                },
                rate: RateControl::CodecDefined,
                keyframe_interval: 1,
            },
            audio: None,
            fast_start: true,
        };
        let mut writer = registry()
            .create_writer(path, &spec, &EncodePreferences::default())
            .unwrap();
        let pixels = vec![u16::MAX / 2; (width * height * 4) as usize];
        for t in ticks {
            let picture = Rgba16Picture {
                width,
                height,
                pixels: &pixels,
            };
            writer.write_video(at(*t), picture).unwrap();
        }
        writer.finish().unwrap();
    }

    /// The whole way with a real variable-rate file: its times are read on a thread, and the
    /// engine then shows exactly the picture each step asks for.
    #[test]
    fn stepping_through_a_variable_rate_file_shows_each_picture_once() {
        let dir = TempDir::new("source-frames");
        let path = dir.path().join("phone.mov");
        write_clip(&path, &PHONE);

        let mut times = PictureTimes::default();
        let key = PictureSource {
            path: path.clone(),
            stamp: fc_catalog::FileStamp {
                size: 1,
                modified: None,
            },
            stream: 0,
            start: Time::ZERO,
        };
        let (tx, rx) = mpsc::channel();
        let send = move |read| tx.send(read).unwrap();
        assert!(times.want(MEDIA, key.clone(), &registry(), send).is_none());
        let read = rx.recv_timeout(Duration::from_secs(30)).unwrap();
        let known = times.finished(read).expect("the file has times");
        let again = times.want(MEDIA, key, &registry(), |_| panic!("read again"));
        assert_eq!(again.as_ref(), Some(&known));

        let depth = fc_color::BitDepth::new(10).unwrap();
        let profiles = crate::testing::profiles();
        let resolver = Only(ResolvedSource {
            path,
            version: None,
            stream: 0,
            rotation: 0,
            color: fc_render::ColorSetup::from_profile(
                profiles.get("rec709").unwrap(),
                None,
                None,
                depth,
            ),
            start: Time::ZERO,
            rounded: None,
            audio_stream: None,
            pixel_aspect: (1, 1),
            is_proxy: false,
        });
        let (tx, screen) = mpsc::channel();
        let hub = PlaybackHub::new(
            Arc::new(Screen(Mutex::new(tx))),
            registry(),
            decide(
                &PowerObservation::DESKTOP,
                UserOverride::Automatic,
                MachineInfo::detect(),
            ),
            Arc::new(resolver),
            EngineConfig {
                audio: false,
                ..EngineConfig::default()
            },
        );
        let transport = SourceTransport::new(Rc::new(hub.transport(Slot::Source)));
        transport.load(source(FrameRate::FPS_30, at(3066)));
        transport.set_pictures(MEDIA, Some(known));
        let (tx, positions) = mpsc::channel();
        let tx = Mutex::new(tx);
        let _heard = transport.subscribe(Box::new(move |s| {
            let _ = tx.lock().unwrap().send(s.time);
        }));
        transport.activate();

        let mut t = Time::ZERO;
        for (i, tick) in PHONE.iter().enumerate() {
            let next = transport.grid().step(t, i64::from(i > 0));
            assert_eq!(next, at(*tick));
            transport.seek(next);
            while positions.recv_timeout(Duration::from_secs(30)).unwrap() != next {}
            let on_screen = screen.try_iter().last();
            assert_eq!(on_screen, Some(at(*tick)), "picture {i}");
            t = next;
        }
    }

    #[test]
    fn reads_for_a_clip_no_longer_open_are_dropped() {
        let mut times = PictureTimes::default();
        let key = |name: &str| PictureSource {
            path: name.into(),
            stamp: fc_catalog::FileStamp {
                size: 1,
                modified: None,
            },
            stream: 0,
            start: Time::ZERO,
        };
        let none = ProviderRegistry::new();
        let (tx, rx) = mpsc::channel();
        let first = tx.clone();
        times.want(MediaId(1), key("a"), &none, move |r| {
            let _ = first.send(r);
        });
        let a = rx.recv_timeout(Duration::from_secs(30)).unwrap();
        times.want(MediaId(2), key("b"), &none, move |r| {
            let _ = tx.send(r);
        });
        assert!(times.finished(a).is_none());
        assert!(!times.known.contains_key(&MediaId(1)));
        // No provider can read these: remembered, so it isn't tried at every click.
        let b = rx.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(times.finished(b).is_none());
        let again = times.want(MediaId(2), key("b"), &none, |_| panic!("read again"));
        assert!(again.is_none() && times.reading.is_none());
    }
}
