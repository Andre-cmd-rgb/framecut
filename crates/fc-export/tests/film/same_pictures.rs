//! The preview and the export show the same picture at every frame: a timeline of files whose
//! timestamps are exact, rounded and uneven, or have holes, at other rates than its own, with
//! speed changes, transitions, layers, titles and a proxy, seeked to and played with the engine,
//! then exported.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use fc_color::{BitDepth, ProfileRegistry};
use fc_core::{FrameRate, MediaId, Rational, Rounding, Time, TimeBase, TrackId};
use fc_export::{CancelToken, ExportContext, ExportJob, FrameRenderer, Preset, REC709_LIMITED};
use fc_media::{
    AudioFormat, AudioSession, ChromaSubsampling, ColorTags, CpuPlanes, DecodePath,
    DecodePreferences, FrameData, GpuDevice, MediaError, MediaProvider, PixelLayout, Rect,
    SourceDescription, StreamDescription, StreamKind, StreamTimes, VideoFrame, VideoSession,
    VideoSessionInfo, VideoStreamInfo,
};
use fc_playback::grade::GradeParams;
use fc_playback::plan::{FramePlan, Input, Mix, Target};
use fc_playback::{
    AudioSource, Engine, EngineConfig, PlaybackState, ResolvedSource, RoundedTimes, SinkError,
    SinkPresent, SourceResolver, VideoSink,
};
use fc_power::PreviewCeiling;
use fc_render::{ColorSetup, Finish, OutputEncoding};
use fc_timeline::{
    Alignment, Edit, Generator, NewClip, Opacity, Placement, Project, Sequence, TrackKind,
    TransitionKind, TransitionSpec,
};
use fc_titles::{Template, TitleSpec};

use crate::synthetic::{context, prores, providers, scratch};

const SIZE: (u32, u32) = (64, 36);

/// 23.976, 29.97 and 59.94.
fn ntsc(rate: i64) -> FrameRate {
    FrameRate::new(rate * 1000, 1001)
}

// ----------------------------------------------------------------------------------------
// Files
// ----------------------------------------------------------------------------------------

/// Frames the cut file declares: more than one past its last picture.
const CUT: i64 = 33;

/// A file of nothing but timestamps. Its pictures say which file and which one they are: the
/// width and `visible.x`.
#[derive(Debug)]
struct Clip {
    id: u32,
    stream: StreamDescription,
    stamps: Vec<Time>,
    /// Its rate, when its pictures are due evenly.
    rate: Option<FrameRate>,
    /// How long it says each picture is shown, where that isn't until the next one.
    shown: Option<Time>,
}

fn layout() -> PixelLayout {
    PixelLayout {
        format: "yuv420p".into(),
        bit_depth: 8,
        chroma: ChromaSubsampling::Cs420,
        planar: true,
        alpha: false,
    }
}

impl Clip {
    fn new(id: u32, base: TimeBase, rate: FrameRate, stamps: Vec<Time>, even: bool) -> Clip {
        let mut average = rate;
        if !even {
            // Far enough off for a file recorded at a varying rate.
            let r = rate.as_rational();
            average = FrameRate::new(2 * r.num() - 1, 2 * r.den());
        }
        let stream = StreamDescription {
            index: 0,
            time_base: base,
            start: Some(stamps[0]),
            duration: None,
            cut_off: None,
            frame_count: Some(stamps.len() as u64),
            codec: "test".into(),
            profile: None,
            codec_tag: None,
            kind: StreamKind::Video(VideoStreamInfo {
                width: id,
                height: 1,
                rotation: 0,
                nominal_rate: Some(rate),
                average_rate: Some(average),
                pixel: layout(),
                color: ColorTags::UNKNOWN,
                sample_aspect_ratio: None,
            }),
            tags: Default::default(),
        };
        Clip {
            id,
            stream,
            stamps,
            rate: even.then_some(rate),
            shown: None,
        }
    }

    /// 40 seconds at `rate` from `start`, in ticks of `base`.
    fn even(id: u32, base: TimeBase, rate: FrameRate, start: Time) -> Clip {
        let count = rate.frame_at(Time::from_secs_int(40), Rounding::Down);
        let stamp = |n| (start + rate.time_of_frame(n)).to_ticks(base, Rounding::Nearest);
        let stamps = (0..count).map(|n| Time::from_ticks(stamp(n), base));
        Clip::new(id, base, rate, stamps.collect(), true)
    }

    /// About 30 pictures a second, none due when it should be.
    fn uneven(id: u32) -> Clip {
        let base = TimeBase::new(1, 90_000);
        let ticks = |n: i64| n * 3000 + n * 7919 % 1700;
        let stamps = (0..1200).map(|n| Time::from_ticks(ticks(n), base));
        Clip::new(id, base, FrameRate::FPS_30, stamps.collect(), false)
    }

    /// Cut without encoding: 30 pictures at 24 a second, three missing before the last one, in
    /// a file that says it is [`CUT`] long.
    fn cut(id: u32) -> Clip {
        let (base, rate) = (TimeBase::new(1, 24_000), FrameRate::FPS_24);
        let there = (0..30).filter(|n| !(26..29).contains(n));
        let stamps = there.map(|n| rate.time_of_frame(n)).collect();
        let mut clip = Clip::new(id, base, rate, stamps, true);
        clip.rate = None;
        clip.shown = Some(rate.frame_duration());
        clip.stream.duration = Some(rate.time_of_frame(CUT));
        clip
    }

    fn picture(&self, n: usize) -> VideoFrame {
        let next = self.stamps.get(n + 1);
        let until_next = next.map(|next| *next - self.stamps[n]);
        VideoFrame {
            stream: 0,
            pts: self.stamps[n],
            duration: self.shown.or(until_next),
            width: self.id,
            height: 1,
            visible: Rect {
                x: n as u32,
                y: 0,
                width: self.id,
                height: 1,
            },
            layout: layout(),
            color: ColorTags::UNKNOWN,
            data: FrameData::Cpu(Arc::new(Nothing)),
        }
    }

    /// The pictures that may show at source time `t`: the last one due, or, when timestamps are
    /// rounded, one due within a unit of `t`.
    fn due(&self, t: Time) -> std::ops::RangeInclusive<i64> {
        let Some(rate) = self.rate else {
            let n = self.stamps.partition_point(|s| *s - self.stamps[0] <= t) as i64 - 1;
            return n..=n;
        };
        let at = |t| rate.frame_at(t, Rounding::Down);
        at(t)..=at(t + Time::from_ticks(1, self.stream.time_base))
    }
}

#[derive(Debug)]
struct Nothing;

impl CpuPlanes for Nothing {
    fn plane_count(&self) -> usize {
        0
    }
    fn plane(&self, _: usize) -> &[u8] {
        &[]
    }
    fn stride(&self, _: usize) -> usize {
        0
    }
}

#[derive(Debug, Clone, Default)]
struct Clips(Arc<HashMap<PathBuf, Clip>>);

impl Clips {
    fn get(&self, path: &Path) -> Result<&Clip, MediaError> {
        let missing = || MediaError::Unsupported(format!("not {}", path.display()));
        self.0.get(path).ok_or_else(missing)
    }
}

impl MediaProvider for Clips {
    fn name(&self) -> &'static str {
        "test"
    }
    fn version(&self) -> String {
        "1".into()
    }
    fn probe(&self, path: &Path) -> Result<SourceDescription, MediaError> {
        Ok(SourceDescription {
            path: path.into(),
            container: "test".into(),
            photo: false,
            duration: None,
            streams: vec![self.get(path)?.stream.clone()],
            tags: Default::default(),
            probed_by: "test".into(),
        })
    }
    fn stream_times(&self, path: &Path, _: u32) -> Result<StreamTimes, MediaError> {
        let stamps = &self.get(path)?.stamps;
        Ok(StreamTimes {
            first: stamps[0],
            last: stamps[stamps.len() - 1],
            last_duration: None,
            cut_off: false,
        })
    }
    fn is_gap(&self, path: &Path, _: u32, after: Time, before: Time) -> Result<bool, MediaError> {
        let stamps = &self.get(path)?.stamps;
        Ok(stamps.windows(2).any(|w| w == [after, before]))
    }
    fn open_video(
        &self,
        path: &Path,
        _: u32,
        _: &DecodePreferences,
    ) -> Result<Box<dyn VideoSession>, MediaError> {
        self.get(path)?;
        Ok(Box::new(Reading {
            clips: self.clone(),
            path: path.into(),
            next: 0,
            info: VideoSessionInfo {
                provider: "test",
                decoder: "test".into(),
                path: DecodePath::Software { threads: 1 },
                fallback_reason: None,
            },
        }))
    }
    fn open_audio(
        &self,
        _: &Path,
        _: u32,
        _: AudioFormat,
    ) -> Result<Box<dyn AudioSession>, MediaError> {
        Err(MediaError::Unsupported("no sound".into()))
    }
}

#[derive(Debug)]
struct Reading {
    clips: Clips,
    path: PathBuf,
    next: usize,
    info: VideoSessionInfo,
}

impl VideoSession for Reading {
    fn info(&self) -> &VideoSessionInfo {
        &self.info
    }
    fn seek(&mut self, time: Time) -> Result<(), MediaError> {
        let stamps = &self.clips.get(&self.path)?.stamps;
        self.next = stamps.partition_point(|s| *s <= time).saturating_sub(1);
        Ok(())
    }
    fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        let clip = self.clips.get(&self.path)?;
        let frame = (self.next < clip.stamps.len()).then(|| clip.picture(self.next));
        self.next += 1;
        Ok(frame)
    }
    fn switch_source(&mut self, path: &Path, _: u32) -> Result<bool, MediaError> {
        self.clips.get(path)?;
        (self.path, self.next) = (path.into(), 0);
        Ok(true)
    }
}

/// Media by file, and the proxy of those that have one.
#[derive(Debug)]
struct Files {
    clips: Clips,
    media: HashMap<MediaId, (PathBuf, Option<PathBuf>)>,
}

impl Files {
    fn source(&self, path: &Path, is_proxy: bool) -> Option<ResolvedSource> {
        let stream = &self.clips.get(path).ok()?.stream;
        let profiles = ProfileRegistry::with_builtins();
        let profile = &profiles.profiles().next()?.profile;
        Some(ResolvedSource {
            path: path.into(),
            version: None,
            stream: 0,
            rotation: 0,
            color: ColorSetup::from_profile(profile, None, None, BitDepth::EIGHT),
            start: stream.start?,
            rounded: RoundedTimes::of(stream),
            audio_stream: None,
            pixel_aspect: (1, 1),
            is_proxy,
        })
    }
}

impl SourceResolver for Files {
    fn preview(&self, media: MediaId, _: PreviewCeiling) -> Option<ResolvedSource> {
        match self.media.get(&media)? {
            (_, Some(proxy)) => self.source(proxy, true),
            (original, None) => self.source(original, false),
        }
    }
    fn original(&self, media: MediaId) -> Option<ResolvedSource> {
        self.source(&self.media.get(&media)?.0, false)
    }
    fn unsupported_color(&self, _: MediaId) -> Option<String> {
        None
    }
    fn audio(&self, media: MediaId, original: bool) -> Option<AudioSource> {
        AudioSource::from_pictures(self, media, original)
    }
}

// ----------------------------------------------------------------------------------------
// What a frame is drawn with
// ----------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Fill {
    /// File, picture, the source time it stands for, exposure.
    Picture(u32, i64, Time, f64),
    /// Where its image is, and the sum of its pixels.
    Title([i32; 2], [u32; 2], u64),
    /// Not there yet.
    NoTitle,
    Solid([f32; 3]),
    Nothing,
}

#[derive(Debug, Clone, PartialEq)]
struct Drawn {
    mix: Mix,
    sides: Vec<(Fill, f32)>,
}

fn drawn(plan: &FramePlan<'_>) -> Vec<Drawn> {
    let fill = |side| match side {
        &fc_playback::plan::Side {
            input: Input::File { look, .. },
            source_time,
            ..
        } => plan.picture(side).map_or(Fill::Nothing, |p| {
            let frame = p.frame.frame();
            let look = plan.appearance(look).expect("a look for every file");
            let exposure = look.grade.exposure_stops;
            Fill::Picture(frame.width, frame.visible.x.into(), source_time, exposure)
        }),
        fc_playback::plan::Side { input, .. } => match *input {
            Input::Title(id) => plan.titles.get(id).map_or(Fill::NoTitle, |t| {
                let (at, size) = ([t.crop.x, t.crop.y], [t.crop.width, t.crop.height]);
                Fill::Title(at, size, t.pixels.iter().map(|v| u64::from(*v)).sum())
            }),
            Input::Solid(rgb) => Fill::Solid(rgb),
            _ => Fill::Nothing,
        },
    };
    let layers = plan.slot.layers.iter();
    let layers = layers.map(|l| Drawn {
        mix: l.mix,
        sides: l.sides().map(|s| (fill(s), s.opacity)).collect(),
    });
    layers.collect()
}

type Frames = Vec<(i64, Vec<Drawn>)>;

/// A viewer that remembers what it drew.
#[derive(Default)]
struct Viewer {
    frames: Mutex<Frames>,
    changed: Condvar,
}

impl Viewer {
    /// Waits for frame `n` to be on screen as `want`.
    fn wait(&self, n: i64, want: &[Drawn]) {
        let there = |f: &mut Frames| f.last().is_none_or(|(i, d)| (*i, &d[..]) != (n, want));
        let frames = self.frames.lock().unwrap();
        let limit = Duration::from_secs(20);
        let (frames, timed) = (self.changed)
            .wait_timeout_while(frames, limit, there)
            .unwrap();
        let last = frames.last();
        assert!(
            !timed.timed_out(),
            "frame {n} exports {want:#?}, shown {last:#?}"
        );
    }
}

struct Sink(Arc<Viewer>);

impl VideoSink for Sink {
    fn target(&self, output: OutputEncoding) -> Target {
        Target {
            width: SIZE.0,
            height: SIZE.1,
            finish: Finish {
                output,
                dither_bits: Some(8),
            },
            matte: [0.0; 3],
            device: 1,
            surface: 1,
        }
    }
    fn show_plan(&self, plan: &FramePlan<'_>) -> Result<SinkPresent, SinkError> {
        assert_eq!(plan.slot.error, None, "frame {}", plan.slot.index);
        let frame = (plan.slot.index, drawn(plan));
        self.0.frames.lock().unwrap().push(frame);
        self.0.changed.notify_all();
        Ok(SinkPresent::default())
    }
    fn show_gap(&self) -> Result<SinkPresent, SinkError> {
        Ok(SinkPresent::default())
    }
}

/// Exports black, and remembers what it was to draw.
#[derive(Default)]
struct Recorder(Frames);

impl FrameRenderer for Recorder {
    fn device(&self) -> Option<Arc<dyn GpuDevice>> {
        None
    }
    fn begin_plan(&mut self, plan: &FramePlan<'_>) -> Result<(), String> {
        self.0.push((plan.slot.index, drawn(plan)));
        Ok(())
    }
    fn finish(&mut self, out: &mut Vec<u16>) -> Result<(), String> {
        out.clear();
        out.resize(SIZE.0 as usize * SIZE.1 as usize * 4, 0);
        Ok(())
    }
    fn describe(&self) -> String {
        "a recorder".into()
    }
}

// ----------------------------------------------------------------------------------------
// The timeline
// ----------------------------------------------------------------------------------------

struct Tl {
    p: Project,
    rate: FrameRate,
    v: Vec<TrackId>,
}

impl Tl {
    fn f(&self, n: i64) -> Time {
        self.rate.time_of_frame(n)
    }

    fn edit(&mut self, edit: Edit) -> fc_timeline::Created {
        let failed = |e| panic!("{edit:?}: {e}");
        self.p.apply(0, edit.clone()).unwrap_or_else(failed)
    }

    /// `frames` frames of `media` at the end of track `t`, from `source_in`.
    fn add(
        &mut self,
        t: usize,
        media: MediaId,
        source_in: Time,
        frames: i64,
        speed: Rational,
    ) -> fc_core::ClipId {
        let clip = NewClip::new(media, source_in, self.f(frames)).with_speed(speed);
        let tracks = vec![self.v[t]];
        self.edit(Edit::Append { tracks, clip }).clips[0]
    }

    fn join(&mut self, clip: fc_core::ClipId, kind: TransitionKind, frames: i64) {
        let transition =
            TransitionSpec::new(kind, self.f(frames)).with_alignment(Alignment::Center);
        self.edit(Edit::AddTransition {
            clip,
            transition,
            with_linked: false,
        });
    }
}

/// Every kind of file and of clip, over 270 frames at `rate`.
fn timeline(dir: &Path, rate: FrameRate) -> (Arc<Sequence>, Files) {
    let ms = TimeBase::new(1, 1000);
    let files = [
        // A Matroska file: milliseconds, its first picture a little late.
        (
            "film.mkv",
            Clip::even(1, ms, ntsc(24), Time::from_ticks(7, ms)),
        ),
        (
            "sport.mov",
            Clip::even(2, TimeBase::new(1, 60_000), ntsc(60), Time::ZERO),
        ),
        ("phone.mp4", Clip::uneven(3)),
        (
            "camera.mov",
            Clip::even(
                4,
                TimeBase::new(1, 24_000),
                ntsc(24),
                Time::from_secs_int(36_000),
            ),
        ),
        // The same pictures, in ticks that can't hold their rate.
        (
            "camera_proxy.mp4",
            Clip::even(4, TimeBase::new(1, 90_000), ntsc(24), Time::ZERO),
        ),
        ("trimmed.mp4", Clip::cut(5)),
    ];
    let mut p = Project::new();
    p.add_sequence("t", rate);
    let mut media = HashMap::new();
    let mut add = |name: &str, proxy: Option<&str>| {
        let id = p.add_media(dir.join(name));
        p.media_mut(id).unwrap().duration = Some(Time::from_secs_int(39));
        media.insert(id, (dir.join(name), proxy.map(|n| dir.join(n))));
        id
    };
    let film = add("film.mkv", None);
    let sport = add("sport.mov", None);
    let phone = add("phone.mp4", None);
    let camera = add("camera.mov", Some("camera_proxy.mp4"));
    let trimmed = add("trimmed.mp4", None);
    let track = Edit::AddTrack {
        kind: TrackKind::Video,
        index: None,
    };
    let v = (0..3).map(|_| p.apply(0, track.clone()).unwrap().track.unwrap());
    let v = v.collect();
    let mut t = Tl { p, rate, v };

    let one = Rational::ONE;
    let half = Rational::new(1, 2);
    let stamp = |n: usize| files[0].1.stamps[n] - files[0].1.stamps[0];
    let a = t.add(0, film, t.f(30), 40, one);
    let b = t.add(0, sport, t.f(20), 30, one);
    // The same file twice, both in the dissolve between them.
    let c = t.add(0, phone, t.f(100), 30, one);
    t.add(0, phone, t.f(20), 30, one);
    let gap = t.add(0, sport, t.f(0), 10, one);
    let e = t.add(0, camera, t.f(48), 40, one);
    // Marked at a picture's own timestamp, which is early or late by the rounding.
    t.add(0, film, stamp(101), 30, one);
    let h = t.add(0, film, stamp(200), 30, half);
    t.add(0, sport, t.f(40), 30, Rational::new(5, 4));
    // All of a file as long as it says, as projects from before its pictures were measured.
    let declared = FrameRate::FPS_24.time_of_frame(CUT);
    let all = rate.frame_at(declared, Rounding::Down);
    t.add(0, trimmed, Time::ZERO, all, one);
    t.join(a, TransitionKind::CrossDissolve, 12);
    t.join(c, TransitionKind::CrossDissolve, 10);
    t.join(e, TransitionKind::DipToBlack, 8);
    t.join(h, TransitionKind::CrossDissolve, 6);
    let grade = GradeParams {
        exposure: 0.5,
        ..Default::default()
    };
    t.edit(Edit::SetOperations {
        clip: b,
        operations: vec![grade.to_operation(1)],
    });
    // A gap on V1, which the layers above cross.
    t.edit(Edit::Delete {
        clips: vec![gap],
        with_linked: false,
    });
    let over = t.add(1, film, t.f(7), 90, one);
    let opacity = Opacity::new(0.5).with_fades(t.f(9), t.f(11));
    t.edit(Edit::SetOpacity {
        clip: over,
        opacity,
    });
    t.add(1, camera, t.f(60), 100, half);
    let mut spec = TitleSpec::new(Template::LowerThird, ["Amina", "Guide"]);
    (spec.fade_in, spec.fade_out) = (t.f(8), t.f(8));
    let place = Edit::PlaceGenerator {
        tracks: vec![t.v[2]],
        placement: Placement::Overwrite(t.f(25)),
        generator: Generator::title(fc_titles::FORMAT_VERSION, spec.to_value()),
        duration: t.f(130),
    };
    t.edit(place);

    let clips = files.map(|(name, clip)| {
        // The export looks whether they are there.
        std::fs::write(dir.join(name), "").unwrap();
        (dir.join(name), clip)
    });
    let files = Files {
        clips: Clips(Arc::new(HashMap::from(clips))),
        media,
    };
    (Arc::new(t.p.sequence(0).unwrap().clone()), files)
}

#[test]
fn preview_and_export_show_the_same_pictures() {
    for rate in [ntsc(24), FrameRate::FPS_24, ntsc(30), ntsc(60)] {
        let dir = scratch(&format!("same-{}", rate.as_rational().num()));
        let (seq, files) = timeline(&dir, rate);
        let clips = files.clips.clone();
        let mut both = fc_media::ProviderRegistry::new();
        both.register(Arc::new(clips.clone()));
        let ctx = context(Arc::new(files));
        let engine_providers = both.clone();
        for p in providers().providers() {
            both.register(p.clone());
        }
        let ctx = ExportContext {
            providers: both,
            ..ctx
        };

        let mut job = ExportJob::whole(seq.clone(), Preset::MasterProRes422Hq, dir.join("out.mov"));
        let mut spec = prores(SIZE.0, SIZE.1, rate, REC709_LIMITED);
        spec.audio = None;
        job.format = Some(spec);
        let mut recorder = Recorder::default();
        fc_export::export(&job, &ctx, &mut recorder, None, &CancelToken::new()).unwrap();
        let exported = recorder.0;
        let frames = seq.frames();
        assert!(exported.iter().map(|(n, _)| *n).eq(0..frames));

        // The export shows what is due.
        let by_id: HashMap<u32, &Clip> = (clips.0.values())
            .filter(|c| c.id != 4 || c.stamps[0] > Time::ZERO)
            .map(|c| (c.id, c))
            .collect();
        let mut kinds = [0; 5];
        for (n, layers) in &exported {
            for (fill, _) in layers.iter().flat_map(|l| &l.sides) {
                kinds[match fill {
                    Fill::Picture(..) => 0,
                    Fill::Title(..) => 1,
                    Fill::Solid(_) => 2,
                    Fill::Nothing => 3,
                    Fill::NoTitle => 4,
                }] += 1;
                if let Fill::Picture(id, picture, t, _) = fill {
                    let due = by_id[id].due(*t);
                    assert!(
                        due.contains(picture),
                        "{rate:?} frame {n}: picture {picture} of file {id}, due {due:?}"
                    );
                }
            }
        }
        assert!(
            kinds[0] > 300 && kinds[1] > 100 && kinds[4] == 0,
            "{kinds:?}"
        );

        // The preview, seeking to every frame: forward, back, and jumping about.
        let viewer = Arc::new(Viewer::default());
        let engine = Engine::new(
            Arc::new(Sink(viewer.clone())),
            engine_providers,
            ctx.profile,
            EngineConfig {
                audio: false,
                step_down: false,
                ..EngineConfig::default()
            },
        );
        engine.set_timeline(seq.clone(), ctx.resolver.clone());
        let jumps = (0..frames).map(|i| i * 97 % frames);
        for n in (0..frames).chain((0..frames).rev()).chain(jumps) {
            engine.seek(rate.time_of_frame(n));
            viewer.wait(n, &exported[n as usize].1);
        }
        // And playing, where decoders are opened and positioned ahead.
        if rate == ntsc(60) {
            engine.seek(Time::ZERO);
            viewer.wait(0, &exported[0].1);
            engine.play();
            while engine.state() == PlaybackState::Playing {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        drop(engine);
        // Whatever was drawn on the way was right too.
        for (n, layers) in viewer.frames.lock().unwrap().iter() {
            assert_eq!(layers, &exported[*n as usize].1, "{rate:?} frame {n}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
