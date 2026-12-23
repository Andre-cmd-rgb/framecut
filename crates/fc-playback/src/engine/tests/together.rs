//! Picture, sound and clock together, on the real threads: several callers do anything in any
//! order, files, screen and sound device take their time, and once everybody is done, what is
//! on screen, what is heard and what time it is agree with the timeline.

use std::collections::VecDeque;

use fc_audio::{AudioError, PlaybackClock};
use fc_core::TimeBase;
use fc_media::AudioBlock;
use fc_timeline::TrackFlags;

use super::anything::{Random, constrained};
use super::pair::Split;
use super::*;
use crate::audio::{OpenOutput, Output, spawn_with};

// ----------------------------------------------------------------------------------------
// A sound device
// ----------------------------------------------------------------------------------------

/// How long anything may take: these tests run beside others, on machines that are busy.
const LIMIT: Duration = Duration::from_secs(20);

fn wait_until(what: &str, done: impl Fn() -> bool) {
    wait_long(what, LIMIT, done);
}

/// Delay from the queue to the ear.
const LATENCY_US: i64 = 20_000;

#[derive(Debug)]
struct CardState {
    rate: u32,
    channels: u16,
    next_format: (u32, u16),
    /// The time of the first frame since the last flush.
    base: Time,
    /// Frames heard before `since`, since the flush.
    heard: i64,
    since: Option<Instant>,
    /// The left channel of the frames queued since the flush, from frame `first` on.
    samples: VecDeque<f32>,
    first: i64,
    lost: bool,
    reopens: bool,
    looks: u64,
    dry: u64,
    wrong: Vec<String>,
}

impl CardState {
    fn end(&self) -> i64 {
        self.first + self.samples.len() as i64
    }
    fn heard_now(&self) -> i64 {
        let run = self.since.map_or(0, |s| {
            (s.elapsed().as_micros() as i64 - LATENCY_US).max(0) * i64::from(self.rate) / 1_000_000
        });
        (self.heard + run).min(self.end())
    }
    /// It plays, and everything queued was heard.
    fn ran_dry(&self) -> bool {
        self.since.is_some() && self.heard_now() == self.end()
    }
    fn settle(&mut self) {
        let heard = self.heard_now();
        self.heard = heard;
        while self.first < heard {
            self.samples.pop_front();
            self.first += 1;
        }
        // Running on from here, with the latency behind it.
        if self.since.is_some() {
            self.since = Instant::now().checked_sub(Duration::from_micros(LATENCY_US as u64));
        }
    }
    fn time_of(&self, frame: i64) -> Time {
        self.base + Time::from_ticks(frame, TimeBase::new(1, i64::from(self.rate)))
    }
    fn index_of(&self, t: Time) -> i64 {
        (t - self.base).to_ticks(TimeBase::new(1, i64::from(self.rate)), Rounding::Nearest)
    }
    fn left(&self, samples: &[f32]) -> Vec<f32> {
        samples
            .iter()
            .step_by(usize::from(self.channels))
            .copied()
            .collect()
    }
}

#[derive(Debug, Clone)]
struct Card(Arc<Mutex<CardState>>);

impl Card {
    fn new() -> Card {
        Card(Arc::new(Mutex::new(CardState {
            rate: 48_000,
            channels: 2,
            next_format: (48_000, 2),
            base: Time::ZERO,
            heard: 0,
            since: None,
            samples: VecDeque::new(),
            first: 0,
            lost: false,
            reopens: true,
            looks: 0,
            dry: 0,
            wrong: Vec::new(),
        })))
    }
    fn st(&self) -> std::sync::MutexGuard<'_, CardState> {
        self.0.lock().unwrap()
    }
    /// The time heard, and the sample; `None` for no sound.
    fn hears(&self) -> (Time, Option<f32>) {
        let s = self.st();
        let n = s.heard_now();
        let sample = s
            .since
            .and_then(|_| s.samples.get((n - s.first) as usize).copied());
        (s.time_of(n), sample)
    }
}

impl PlaybackClock for Card {
    fn now(&self) -> Time {
        let s = self.st();
        s.time_of(s.heard_now())
    }
    fn is_running(&self) -> bool {
        self.st().since.is_some()
    }
}

impl Output for Card {
    fn format(&self) -> AudioFormat {
        let s = self.st();
        AudioFormat {
            sample_rate: s.rate,
            channels: s.channels,
        }
    }
    fn clock(&self) -> Arc<dyn PlaybackClock> {
        Arc::new(self.clone())
    }
    fn buffered(&self) -> Time {
        let s = self.st();
        s.time_of(s.end()) - s.time_of(s.heard_now())
    }
    fn push(&mut self, start: Time, samples: &[f32]) -> Result<usize, AudioError> {
        let mut s = self.st();
        if s.lost {
            return Err(AudioError::NoDevice);
        }
        let ran_dry = s.ran_dry();
        s.settle();
        s.dry += u64::from(ran_dry);
        let left = s.left(samples);
        let at = s.index_of(start);
        if (at - s.end()).abs() > 1 {
            let e = format!("pushed {start:?} (frame {at}) after frame {}", s.end());
            s.wrong.push(e);
        }
        let frames = left.len();
        s.samples.extend(left);
        Ok(frames)
    }
    fn flush_to(&mut self, at: Time) {
        let mut s = self.st();
        (s.base, s.heard, s.first) = (at, 0, 0);
        s.samples.clear();
        s.since = s.since.map(|_| Instant::now());
    }
    fn replace_queued(&mut self, start: Time, samples: &[f32]) -> Result<usize, AudioError> {
        let mut s = self.st();
        s.settle();
        let left = s.left(samples);
        let at = s.index_of(start);
        if at > s.heard {
            let e = format!("replaced from frame {at}, heard {}", s.heard);
            s.wrong.push(e);
        }
        let skip = (s.heard - at).clamp(0, left.len() as i64) as usize;
        s.first = s.heard;
        s.samples = left[skip..].iter().copied().collect();
        Ok(left.len())
    }
    fn shift(&mut self, by: Time) {
        self.st().base += by;
    }
    fn finish(&mut self) {}
    fn play(&mut self) -> Result<(), AudioError> {
        let mut s = self.st();
        if s.lost {
            return Err(AudioError::NoDevice);
        }
        s.since = Some(Instant::now());
        Ok(())
    }
    fn pause(&mut self) -> Result<(), AudioError> {
        let mut s = self.st();
        s.settle();
        s.since = None;
        Ok(())
    }
    fn broken(&self) -> bool {
        self.st().lost
    }
    fn reopen(&mut self) -> Result<AudioFormat, AudioError> {
        let mut s = self.st();
        s.settle();
        s.since = None;
        if !s.reopens {
            return Err(AudioError::NoDevice);
        }
        let at = s.time_of(s.heard);
        (s.base, s.heard, s.first) = (at, 0, 0);
        s.samples.clear();
        s.lost = false;
        (s.rate, s.channels) = s.next_format;
        Ok(AudioFormat {
            sample_rate: s.rate,
            channels: s.channels,
        })
    }
    fn period(&self) -> Time {
        Time::ZERO
    }
    fn periods(&self) -> u64 {
        let mut s = self.st();
        s.looks += 1;
        s.looks
    }
    fn underruns(&self) -> (u64, u64) {
        (self.st().dry, 0)
    }
}

// ----------------------------------------------------------------------------------------
// Files with sound
// ----------------------------------------------------------------------------------------

const SOUND: AudioFormat = AudioFormat {
    sample_rate: 48_000,
    channels: 2,
};

/// [`Files`], with a sound that says where it is from: its level rises slowly for a second,
/// from another one for every file.
#[derive(Debug)]
struct Reels {
    files: Files,
    read_us: Arc<AtomicU64>,
    open: Arc<AtomicUsize>,
}

fn level(file: u32, sample: i64) -> f32 {
    0.05 + 0.1 * file as f32 + 0.05 * (sample.rem_euclid(48_000) as f32 / 48_000.0)
}

/// Whether `heard` is the sound of `file` at `source_time`, give or take a millisecond.
fn sounds(heard: f32, file: u32, source_time: Time) -> bool {
    let sample = source_time.to_ticks(TimeBase::new(1, 48_000), Rounding::Down);
    let within = sample.rem_euclid(48_000);
    if !(100..=47_900).contains(&within) {
        // Where it starts again from the bottom, resampling rings.
        return (heard - level(file, 24_000)).abs() < 0.04;
    }
    (heard - level(file, sample)).abs() < 0.05 / 1000.0
}

#[derive(Debug)]
struct Reel {
    file: u32,
    next: i64,
    read_us: Arc<AtomicU64>,
    open: Arc<AtomicUsize>,
}

impl Drop for Reel {
    fn drop(&mut self) {
        self.open.fetch_sub(1, Ordering::SeqCst);
    }
}

impl AudioSession for Reel {
    fn format(&self) -> AudioFormat {
        SOUND
    }
    fn seek(&mut self, time: Time) -> Result<(), MediaError> {
        let n = time
            .to_ticks(TimeBase::new(1, 48_000), Rounding::Down)
            .max(0);
        self.next = n - n % 1024;
        Ok(())
    }
    fn next_block(&mut self) -> Result<Option<AudioBlock>, MediaError> {
        std::thread::sleep(Duration::from_micros(self.read_us.load(Ordering::Relaxed)));
        let from = self.next;
        self.next += 1024;
        Ok(Some(AudioBlock {
            stream: 1,
            start: Time::from_ticks(from, TimeBase::new(1, 48_000)),
            format: SOUND,
            samples: (from..self.next)
                .flat_map(|n| [level(self.file, n); 2])
                .collect(),
        }))
    }
}

impl MediaProvider for Reels {
    fn name(&self) -> &'static str {
        "reels"
    }
    fn version(&self) -> String {
        "1".into()
    }
    fn probe(&self, path: &Path) -> Result<SourceDescription, MediaError> {
        self.files.probe(path)
    }
    fn open_video(
        &self,
        path: &Path,
        stream: u32,
        prefs: &DecodePreferences,
    ) -> Result<Box<dyn VideoSession>, MediaError> {
        self.files.open_video(path, stream, prefs)
    }
    fn open_audio(
        &self,
        path: &Path,
        _: u32,
        format: AudioFormat,
    ) -> Result<Box<dyn AudioSession>, MediaError> {
        assert_eq!(format, SOUND);
        self.open.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Reel {
            file: source_id(path),
            next: 0,
            read_us: self.read_us.clone(),
            open: self.open.clone(),
        }))
    }
}

/// [`Names`] with their sound.
#[derive(Debug)]
struct Sounding(Names);

impl SourceResolver for Sounding {
    fn preview(&self, media: MediaId, ceiling: PreviewCeiling) -> Option<ResolvedSource> {
        self.0.preview(media, ceiling)
    }
    fn original(&self, media: MediaId) -> Option<ResolvedSource> {
        self.0.original(media)
    }
    fn unsupported_color(&self, _: MediaId) -> Option<String> {
        None
    }
    fn audio(&self, media: MediaId, _: bool) -> Option<AudioSource> {
        let (_, name) = self.0.0.iter().find(|(m, _)| *m == media)?;
        Some(AudioSource {
            path: name.into(),
            version: None,
            stream: 1,
            start: Time::ZERO,
            format: Some(SOUND),
        })
    }
}

// ----------------------------------------------------------------------------------------
// Films
// ----------------------------------------------------------------------------------------

struct Film {
    seq: Arc<Sequence>,
    names: Vec<(MediaId, &'static str)>,
}

impl Film {
    fn file_at(&self, kind: TrackKind, t: Time) -> Option<(u32, Time)> {
        let track = self.seq.tracks_of(kind).next()?;
        let clip = track.clip_at(t).filter(|_| !track.flags().muted)?;
        let (_, name) = self.names.iter().find(|(m, _)| *m == clip.media)?;
        Some((source_id(Path::new(name)), clip.source_time_at(t)?))
    }
    fn rate(&self) -> FrameRate {
        self.seq.frame_rate()
    }
    /// The file and its frame that frame `n` shows.
    fn picture(&self, n: i64) -> Option<(u32, i64)> {
        let (file, at) = self.file_at(TrackKind::Video, self.rate().time_of_frame(n))?;
        Some((file, RATE.frame_at(at, Rounding::Down)))
    }
    fn is_heard(&self, t: Time, sample: f32) -> bool {
        let near = [-1, 0, 1].map(|ms| t + Time::from_ticks(ms, TimeBase::new(1, 1000)));
        // At a cut either side may be heard.
        near.into_iter()
            .any(|near| match self.file_at(TrackKind::Audio, near) {
                Some((file, at)) => sounds(sample, file, at + (t - near)),
                None => sample == 0.0,
            })
    }
    fn has_sound(&self) -> bool {
        self.seq.has_sound()
    }
}

/// `shots` of `frames` each at `rate`, with sound, all from one file.
fn film(rate: FrameRate, shots: i64, frames: i64) -> Film {
    let mut p = Project::new();
    let seq = p.add_sequence("t", rate);
    let media = p.add_media("a.mov");
    p.media_mut(media).unwrap().duration = Some(Time::from_secs_int(1600));
    let tracks = [TrackKind::Video, TrackKind::Audio].map(|kind| {
        let edit = Edit::AddTrack { kind, index: None };
        p.apply(seq, edit).unwrap().track.unwrap()
    });
    let edits = (0..shots).map(|i| Edit::Append {
        tracks: tracks.to_vec(),
        clip: NewClip::new(
            media,
            rate.time_of_frame(7 * i + 3),
            rate.time_of_frame(frames),
        ),
    });
    let edits: Vec<_> = edits.collect();
    if !edits.is_empty() {
        p.apply(seq, Edit::Batch { edits }).unwrap();
    }
    Film {
        seq: Arc::new(p.sequence(seq).unwrap().clone()),
        names: vec![(media, "a.mov")],
    }
}

/// Five shots of ten seconds, the same with shots gone, moved within their files, and silent.
fn films() -> Vec<Film> {
    let mut p = Project::new();
    let seq = p.add_sequence("t", RATE);
    let add = |p: &mut Project, kind| {
        let edit = Edit::AddTrack { kind, index: None };
        p.apply(seq, edit).unwrap().track.unwrap()
    };
    let tracks = vec![add(&mut p, TrackKind::Video), add(&mut p, TrackKind::Audio)];
    let sound = tracks[1];
    let mut names = Vec::new();
    for (i, name) in ["a.mov", "b.mov", "c.mov", "d.mov", "a.mov"]
        .into_iter()
        .enumerate()
    {
        let media = match names.iter().find(|(_, n)| *n == name) {
            Some(&(m, _)) => m,
            None => {
                let m = p.add_media(name);
                p.media_mut(m).unwrap().duration = Some(Time::from_secs_int(1000));
                names.push((m, name));
                m
            }
        };
        let clip = NewClip::new(
            media,
            RATE.time_of_frame(100 + 1000 * i as i64),
            RATE.time_of_frame(600),
        );
        p.apply(
            seq,
            Edit::Append {
                tracks: tracks.clone(),
                clip,
            },
        )
        .unwrap();
    }
    let ids: Vec<ClipId> = {
        let s = p.sequence(seq).unwrap();
        let v = s.tracks_of(TrackKind::Video).next().unwrap();
        v.clips().iter().map(|c| c.id).collect()
    };
    let mut films = Vec::new();
    let mut take = |p: &Project| {
        films.push(Film {
            seq: Arc::new(p.sequence(seq).unwrap().clone()),
            names: names.clone(),
        });
    };
    take(&p);
    p.apply(
        seq,
        Edit::RippleDelete {
            clip: ids[1],
            with_linked: true,
        },
    )
    .unwrap();
    take(&p);
    p.apply(
        seq,
        Edit::Slip {
            clip: ids[0],
            delta: RATE.time_of_frame(33),
            with_linked: true,
        },
    )
    .unwrap();
    take(&p);
    p.apply(
        seq,
        Edit::Split {
            clip: ids[2],
            at: RATE.time_of_frame(777),
            with_linked: true,
        },
    )
    .unwrap();
    take(&p);
    let flags = TrackFlags {
        muted: true,
        ..TrackFlags::default()
    };
    p.apply(
        seq,
        Edit::SetTrackFlags {
            track: sound,
            flags,
        },
    )
    .unwrap();
    take(&p);
    films
}

// ----------------------------------------------------------------------------------------
// The whole
// ----------------------------------------------------------------------------------------

struct Whole {
    engine: Engine,
    screen: Arc<Screen>,
    half: Arc<Screen>,
    counts: Arc<Counts>,
    card: Card,
    read_us: Arc<AtomicU64>,
    readers: Arc<AtomicUsize>,
    /// The last position reported.
    told: Arc<Mutex<Option<(Time, PlaybackState)>>>,
}

fn split(screen: &Arc<Screen>, half: &Arc<Screen>) -> Arc<dyn VideoSink> {
    Arc::new(Split::of(Arc::clone(screen), Arc::clone(half)))
}

fn whole() -> Whole {
    let counts = Arc::new(Counts::default());
    counts.gop.store(12, Ordering::SeqCst);
    counts.keyframes.store(true, Ordering::SeqCst);
    let (read_us, readers): (Arc<AtomicU64>, Arc<AtomicUsize>) = Default::default();
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(Reels {
        files: Files {
            counts: Arc::clone(&counts),
            frames: 100_000,
        },
        read_us: Arc::clone(&read_us),
        open: Arc::clone(&readers),
    }));
    let (screen, half): (Arc<Screen>, Arc<Screen>) = Default::default();
    let card = Card::new();
    let timer = Timer::default();
    let link = Arc::new(ClockLink::by(timer.clone()));
    let opened = card.clone();
    let open: OpenOutput = Box::new(move || {
        opened.clone().reopen()?;
        Ok(Box::new(opened.clone()) as Box<dyn Output>)
    });
    let (feed, thread) = spawn_with(providers.clone(), Arc::clone(&link), open);
    let clock = EngineClock::new(Some(feed), link);
    let sink = split(&screen, &half);
    let config = EngineConfig::default();
    let engine = Engine::by(
        timer,
        clock,
        Some(thread),
        sink,
        providers,
        profile(),
        config,
    );
    let told = Arc::new(Mutex::new(None));
    let last = told.clone();
    engine.on_position(move |t, state| *last.lock().unwrap() = Some((t, state)));
    Whole {
        engine,
        screen,
        half,
        counts,
        card,
        read_us,
        readers,
        told,
    }
}

impl Whole {
    fn set(&self, film: &Film) {
        let names = Sounding(Names(film.names.clone()));
        self.engine
            .set_timeline(Arc::clone(&film.seq), Arc::new(names));
    }

    fn last_plan(&self) -> Option<(i64, Option<(u32, i64)>)> {
        let n = self.screen.plans.lock().unwrap().last().map(|(n, _)| *n)?;
        Some((n, *self.screen.shown.lock().unwrap().last()?))
    }

    /// What is wrong with what plays now, if anything.
    fn playing_wrong(&self, film: &Film) -> Option<String> {
        if self.engine.state() != PlaybackState::Playing {
            return Some("it doesn't play".into());
        }
        let driven = self.engine.audio_driven();
        if film.has_sound() != driven {
            return Some(format!("driven by sound: {driven}"));
        }
        if let Some(e) = self.heard_wrong(film) {
            return Some(e);
        }
        let now = self.engine.shared.clock.now();
        let now = film.rate().frame_at(now, Rounding::Down);
        let (n, shown) = self.last_plan()?;
        if (now - n).abs() > 10 || shown != film.picture(n) {
            let right = film.picture(n);
            return Some(format!(
                "frame {n} shows {shown:?}, not {right:?}, at frame {now}"
            ));
        }
        None
    }

    fn heard_wrong(&self, film: &Film) -> Option<String> {
        if !film.has_sound() {
            let s = self.card.st();
            return s
                .since
                .is_some()
                .then(|| "the device runs without sound".into());
        }
        let (t, heard) = self.card.hears();
        let clock = self.engine.shared.clock.now();
        if clock < t || clock - t > RATE.time_of_frame(3) {
            return Some(format!("the clock says {clock:?}, the sound is at {t:?}"));
        }
        match heard {
            None => Some(format!("no sound at {t:?}")),
            Some(heard) if !film.is_heard(t, heard) => Some(format!(
                "{heard} heard at {t:?}, which is {:?}",
                film.file_at(TrackKind::Audio, t)
            )),
            _ => None,
        }
    }

    /// Waits until everything about what plays is right, and stays so for longer than the
    /// audio thread sleeps: it may not have taken in yet what was asked for last. Where the
    /// machine is too busy to mix the sound in time, the clock waits for more of it: that is
    /// neither right nor wrong.
    fn plays(&self, film: &Film, what: &str) {
        let deadline = Instant::now() + LIMIT;
        let mut right = 0;
        while right < 25 {
            let ran_dry = self.card.st().ran_dry();
            match self.playing_wrong(film) {
                None => right += 1,
                Some(wrong) => {
                    assert!(Instant::now() < deadline, "{what}: {wrong}");
                    if !ran_dry {
                        right = 0;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Paused at `at`, or wherever it is: picture, position and clock agree, and everything
    /// sleeps.
    fn rests(&self, film: &Film, at: Option<i64>, what: &str) {
        assert_eq!(self.engine.state(), PlaybackState::Paused, "{what}");
        let deadline = Instant::now() + LIMIT;
        loop {
            let n = film.rate().frame_at(self.engine.position(), Rounding::Down);
            let plan = self.last_plan();
            if plan == Some((n, film.picture(n))) && at.is_none_or(|at| at == n) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{what}: at frame {n}, told {at:?}: {plan:?} instead of {:?}",
                film.picture(n)
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        wait_until(&format!("the position to be told, {what}"), || {
            let is = (self.engine.position(), PlaybackState::Paused);
            *self.told.lock().unwrap() == Some(is)
        });
        wait_until(&format!("the sound to stop, {what}"), || {
            self.card.st().since.is_none()
        });
        let now = || {
            (
                self.engine.shared.sleeps.load(Ordering::Relaxed),
                self.card.st().looks,
                self.screen.shown().len(),
                self.counts.decoded.load(Ordering::SeqCst),
            )
        };
        // Longer than anybody waits who plays, once what was asked for before is done.
        let seen = Mutex::new(now());
        wait_until(&format!("the threads to sleep, {what}"), || {
            std::thread::sleep(Duration::from_millis(250));
            std::mem::replace(&mut *seen.lock().unwrap(), now()) == now()
        });
    }
}

fn nap(random: &mut Random, us: u64) {
    if random.below(3) > 0 {
        std::thread::sleep(Duration::from_micros(random.below(us)));
    }
}

#[test]
fn whatever_many_do_at_once_picture_sound_and_clock_agree_in_the_end() {
    // Side by side: most of the time is spent waiting.
    std::thread::scope(|s| {
        for seed in 1..=2 {
            s.spawn(move || many_at_once(seed));
        }
    });
}

fn many_at_once(seed: u64) {
    let films = films();
    let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let r = whole();
    let mut film = &films[0];
    r.set(film);
    for round in 0..5 {
        let what = format!("seed {seed} round {round}");
        let seeds = [0; 4].map(|_| random.below(u64::MAX) | 1);
        film = std::thread::scope(|s| {
            // Playing and moving about.
            s.spawn(|| {
                let mut random = Random(seeds[0]);
                for _ in 0..40 {
                    let at = RATE.time_of_frame(random.below(2900) as i64);
                    match random.below(12) {
                        0 | 1 => r.engine.seek(at),
                        2..=4 => r.engine.scrub(at, SeekIntent::Dragging),
                        5 => r.engine.scrub(at, SeekIntent::Settle),
                        6 | 7 => r.engine.play(),
                        8 => r.engine.pause(),
                        9 => r.engine.step(random.below(5) as i64 - 2),
                        10 => _ = r.engine.show_pair(at, RATE.time_of_frame(7)),
                        _ => r.engine.end_pair(),
                    }
                    nap(&mut random, 30_000);
                }
            });
            // The window and the graphics device.
            s.spawn(|| {
                let mut random = Random(seeds[1]);
                for _ in 0..25 {
                    match random.below(8) {
                        0 | 1 => r.engine.set_video_visible(random.below(2) == 0),
                        2 | 3 => r.screen.resize(600 + 2 * random.below(9) as u32, 360),
                        4 => {
                            r.screen.broken.store(true, Ordering::SeqCst);
                            r.screen.notify();
                        }
                        5 => r.screen.replace_device(),
                        6 => r.engine.set_sink(split(&r.screen, &r.half)),
                        _ => {
                            *r.screen.draw_time.lock().unwrap() =
                                Duration::from_micros(random.below(6000));
                        }
                    }
                    nap(&mut random, 40_000);
                }
            });
            // The sound device, the disk and the battery.
            s.spawn(|| {
                let mut random = Random(seeds[2]);
                for _ in 0..20 {
                    match random.below(8) {
                        0 | 1 => {
                            let mut s = r.card.st();
                            s.next_format = [(48_000, 2), (44_100, 2), (96_000, 6), (48_000, 1)]
                                [random.below(4) as usize];
                            s.reopens = random.below(4) > 0;
                            s.settle();
                            s.lost = true;
                        }
                        2 => r.engine.try_sound(),
                        3 => r.read_us.store(random.below(20_000), Ordering::Relaxed),
                        4 => r
                            .counts
                            .set_delay(Duration::from_micros(random.below(4000))),
                        5 => r.counts.open_ms.store(random.below(30), Ordering::SeqCst),
                        6 => r.engine.set_profile(constrained()),
                        _ => r.engine.set_profile(profile()),
                    }
                    nap(&mut random, 50_000);
                }
            });
            // Edits.
            let edits = s.spawn(|| {
                let mut random = Random(seeds[3]);
                let mut now = film;
                for _ in 0..25 {
                    if random.below(12) == 0 {
                        r.engine.clear();
                    }
                    now = &films[random.below(films.len() as u64) as usize];
                    r.set(now);
                    nap(&mut random, 40_000);
                }
                now
            });
            edits.join().unwrap()
        });
        // Everybody is done, and everything works again.
        r.read_us.store(0, Ordering::Relaxed);
        r.counts.set_delay(Duration::from_micros(200));
        r.counts.open_ms.store(0, Ordering::SeqCst);
        *r.screen.draw_time.lock().unwrap() = Duration::ZERO;
        r.card.st().reopens = true;
        // It keeps no pictures to show again.
        r.engine.set_profile(profile());
        r.screen.replace_device();
        r.engine.set_video_visible(true);
        if random.below(2) == 0 {
            r.engine.pause();
            r.engine.end_pair();
            r.rests(film, None, &format!("{what}, paused"));
        }
        r.engine.pause();
        let at = random.below(1500) as i64;
        r.engine.seek(RATE.time_of_frame(at));
        if random.below(2) == 0 {
            r.rests(film, Some(at), &format!("{what}, after a jump"));
        }
        r.engine.play();
        r.plays(film, &format!("{what}, playing from {at}"));
        for _ in 0..3 {
            let then = match random.below(4) {
                0 => {
                    film = &films[random.below(films.len() as u64) as usize];
                    r.set(film);
                    "edited"
                }
                1 => {
                    r.engine.seek(RATE.time_of_frame(random.below(1000) as i64));
                    "jumping"
                }
                2 if film.has_sound() => {
                    {
                        let mut s = r.card.st();
                        s.next_format = [(48_000, 2), (44_100, 2)][random.below(2) as usize];
                        s.settle();
                        s.lost = true;
                    }
                    // What is queued plays on until the engine looks.
                    wait_until("another device", || !r.card.st().lost);
                    "on another device"
                }
                _ => {
                    r.engine.set_video_visible(false);
                    std::thread::sleep(Duration::from_millis(random.below(30)));
                    r.engine.set_video_visible(true);
                    "hidden and back"
                }
            };
            r.plays(film, &format!("{what}, playing, {then}"));
        }
        r.engine.pause();
        r.rests(film, None, &format!("{what}, paused again"));
        let end = film.seq.frames();
        r.engine
            .seek(RATE.time_of_frame(end - 2 - random.below(30) as i64));
        r.engine.play();
        wait_until(&format!("the end, {what}"), || {
            r.engine.state() == PlaybackState::Paused
        });
        r.rests(film, Some(end - 1), &format!("{what}, at the end"));
        let limit = fc_power::composition_limits(&profile(), fc_power::Pressure::None);
        let sessions = r.counts.sessions.load(Ordering::SeqCst);
        assert!(
            sessions <= usize::from(limit.max_sessions),
            "{what}: {sessions} open"
        );
        let live = r.counts.live.load(Ordering::SeqCst);
        assert!(
            live <= 2 + 3 * sessions,
            "{what}: {live} pictures held by {sessions}"
        );
        let readers = r.readers.load(Ordering::SeqCst);
        assert!(readers <= 8, "{what}: {readers} sounds open");
        assert_eq!(r.card.st().wrong, [""; 0], "{what}");
    }
    let (counts, readers) = (Arc::clone(&r.counts), Arc::clone(&r.readers));
    drop(r);
    assert_eq!(counts.sessions.load(Ordering::SeqCst), 0);
    assert_eq!(counts.live.load(Ordering::SeqCst), 0);
    assert_eq!(readers.load(Ordering::SeqCst), 0);
}

/// From nothing to ten hours, at rates whose frames fall on no sample: what is heard and seen
/// fits to the last frame.
#[test]
fn films_of_any_length_play_to_their_end() {
    std::thread::scope(|s| {
        for rate in [
            FrameRate::FPS_60,
            FrameRate::new(24_000, 1001),
            FrameRate::new(30_000, 1001),
        ] {
            s.spawn(move || any_length_at(rate));
        }
    });
}

fn any_length_at(rate: FrameRate) {
    let r = whole();
    let ended = |film: &Film, what: &str| {
        wait_until(what, || r.engine.state() == PlaybackState::Paused);
        r.rests(film, Some(film.seq.frames() - 1), what);
    };
    for (shots, frames) in [(1, 1), (1, 2), (2, 1), (5, 1)] {
        let film = film(rate, shots, frames);
        let what = format!("{shots} of {frames} at {rate:?}");
        r.set(&film);
        r.engine.seek(Time::ZERO);
        for _ in 0..2 {
            r.engine.play();
            ended(&film, &what);
        }
    }
    // Thirty-six shots of a little over 1000 seconds.
    let shot = rate.frame_at(Time::from_secs_int(1000), Rounding::Up);
    let long = film(rate, 36, shot);
    assert!(long.seq.duration() >= Time::from_secs_int(36_000));
    r.set(&long);
    for cut in [18, 35] {
        r.engine.seek(rate.time_of_frame(cut * shot - 9));
        r.engine.play();
        r.plays(&long, &format!("cut {cut} at {rate:?}"));
        let after = rate.time_of_frame(cut * shot + 9);
        wait_until("the cut", || r.engine.position() > after);
        r.plays(&long, &format!("after cut {cut} at {rate:?}"));
        r.engine.pause();
        r.rests(&long, None, "after a cut");
    }
    let end = long.seq.frames();
    r.engine.seek(rate.time_of_frame(end - 20));
    r.engine.play();
    r.plays(&long, "near the end");
    ended(&long, "ten hours");
    // Nothing at all.
    let nothing = film(rate, 0, 1);
    r.set(&nothing);
    r.engine.play();
    r.engine.seek(Time::from_secs_int(5));
    wait_until("it stops", || r.engine.state() == PlaybackState::Paused);
    wait_until("no picture", || {
        r.screen.shown.lock().unwrap().last().unwrap().is_none()
    });
    wait_until("no sound", || r.card.st().since.is_none());
    assert_eq!(r.engine.position(), Time::ZERO);
    assert_eq!(r.card.st().wrong, [""; 0]);
}
