//! What the check before an export refuses: everything at once, by clip and time, and before
//! any file, writer or decoder exists.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use fc_color::ProfileRegistry;
use fc_core::{ClipId, FrameRate, MediaId, Time, TrackId};
use fc_export::{
    CancelToken, CpuFrameRenderer, ExportContext, ExportError, ExportFiles, ExportJob,
    FrameRenderer, Preset, ProblemKind, REC709_LIMITED, preflight, sweep_leftovers,
};
use fc_ffmpeg::FfmpegProvider;
use fc_media::{
    AudioFormat, AudioSession, ColorTags, DecodePreferences, EncodePreferences, GpuDevice,
    MediaError, MediaProvider, MediaWriter, ProviderRegistry, TransferCharacteristic, VideoSession,
    WriterSpec,
};
use fc_playback::ProbeResolver;
use fc_playback::grade::{GRADE_KIND, GradeParams};
use fc_playback::plan::{FramePlan, Input, PictureState};
use fc_timeline::{
    Edit, Generator, NewClip, Opacity, Operation, Placement, Project, Sequence, TrackFlags,
    TrackKind, TransitionKind, TransitionSpec,
};
use fc_titles::{Template, TitleSpec};
use serde_json::json;

use crate::pass_on;
use crate::synthetic::*;

const RATE: FrameRate = FrameRate::FPS_24;

fn f(n: i64) -> Time {
    RATE.time_of_frame(n)
}

/// Looks at files and never opens a decoder or a writer.
#[derive(Debug)]
struct OnlyLooks {
    inner: FfmpegProvider,
}

impl MediaProvider for OnlyLooks {
    pass_on!(about);
    fn open_video(
        &self,
        path: &Path,
        _: u32,
        _: &DecodePreferences,
    ) -> Result<Box<dyn VideoSession>, MediaError> {
        panic!("decoding {}", path.display());
    }
    fn open_audio(
        &self,
        path: &Path,
        _: u32,
        _: AudioFormat,
    ) -> Result<Box<dyn AudioSession>, MediaError> {
        panic!("decoding {}", path.display());
    }
    fn create_writer(
        &self,
        path: &Path,
        _: &WriterSpec,
        _: &EncodePreferences,
    ) -> Result<Box<dyn MediaWriter>, MediaError> {
        panic!("writing {}", path.display());
    }
}

/// A renderer nothing may reach.
#[derive(Debug)]
struct Unreached;

impl FrameRenderer for Unreached {
    fn device(&self) -> Option<Arc<dyn GpuDevice>> {
        None
    }
    fn begin_plan(&mut self, _: &FramePlan<'_>) -> Result<(), String> {
        panic!("rendering");
    }
    fn finish(&mut self, _: &mut Vec<u16>) -> Result<(), String> {
        panic!("rendering");
    }
    fn describe(&self) -> String {
        "none".into()
    }
}

/// A timeline under construction.
struct Edits {
    project: Project,
    seq: usize,
    resolver: ProbeResolver,
}

impl Edits {
    fn new() -> Edits {
        let mut project = Project::new();
        let seq = project.add_sequence("refused", RATE);
        Edits {
            project,
            seq,
            resolver: ProbeResolver::new(providers(), ProfileRegistry::with_builtins()),
        }
    }

    fn edit(&mut self, edit: Edit) -> fc_timeline::Created {
        self.project.apply(self.seq, edit).unwrap()
    }

    fn track(&mut self, kind: TrackKind) -> TrackId {
        self.edit(Edit::AddTrack { kind, index: None })
            .track
            .unwrap()
    }

    fn media(&mut self, path: &Path) -> MediaId {
        let m = self.project.add_media(path);
        self.resolver.insert(m, path);
        m
    }

    /// `frames` frames of `media` from frame `from` of its source, at frame `at`.
    fn place(&mut self, tracks: &[TrackId], media: MediaId, from: i64, at: i64, frames: i64) {
        self.edit(Edit::Overwrite {
            tracks: tracks.to_vec(),
            at: f(at),
            clip: NewClip::new(media, f(from), f(frames)),
        });
    }

    fn generator(&mut self, track: TrackId, generator: Generator, at: i64, frames: i64) {
        self.edit(Edit::PlaceGenerator {
            tracks: vec![track],
            placement: Placement::Overwrite(f(at)),
            generator,
            duration: f(frames),
        });
    }

    /// The clip on `track` at frame `at`.
    fn clip(&self, track: TrackId, at: i64) -> ClipId {
        let seq = self.project.sequence(self.seq).unwrap();
        let track = seq.tracks().find(|t| t.id() == track).unwrap();
        track.clip_at(f(at)).unwrap().id
    }

    fn operations(&mut self, track: TrackId, at: i64, operations: Vec<Operation>) {
        let clip = self.clip(track, at);
        self.edit(Edit::SetOperations { clip, operations });
    }

    fn lut(&mut self, track: TrackId, at: i64, lut: &Path) {
        let grade = GradeParams {
            lut: Some(lut.to_path_buf()),
            ..Default::default()
        };
        let params = serde_json::to_value(grade).unwrap();
        self.operations(track, at, vec![Operation::new(1, GRADE_KIND, 1, params)]);
    }

    fn finish(self) -> (Arc<Sequence>, ExportContext) {
        let mut providers = ProviderRegistry::new();
        providers.register(Arc::new(OnlyLooks {
            inner: FfmpegProvider::new(),
        }));
        let seq = Arc::new(self.project.sequence(self.seq).unwrap().clone());
        let ctx = ExportContext {
            providers,
            ..context(Arc::new(self.resolver))
        };
        (seq, ctx)
    }
}

fn job(seq: &Arc<Sequence>, out: &Path) -> ExportJob {
    let mut job = ExportJob::whole(seq.clone(), Preset::MasterProRes422Hq, out);
    job.format = Some(prores(64, 36, RATE, REC709_LIMITED));
    job
}

/// A small source with sound, `frames` frames long.
fn small(name: &'static str, frames: i64) -> Source {
    Source {
        size: (64, 36),
        ..Source::new(name, 0, RATE, frames)
    }
}

fn listing(dir: &Path) -> Vec<PathBuf> {
    let mut all: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    all.sort();
    all
}

#[test]
fn everything_wrong_with_a_film_is_reported_at_once() {
    let dir = scratch("refusals");
    let good = small("good.mov", 48).write(&dir);
    let short = small("short.mov", 24).write(&dir);
    let mute = Source {
        tone_hz: 0.0,
        ..small("mute.mov", 48)
    }
    .write(&dir);
    let hdr = Source {
        color: ColorTags {
            transfer: TransferCharacteristic::Pq,
            ..REC709_LIMITED
        },
        ..small("hdr.mov", 48)
    }
    .write(&dir);
    let flat = dir.join("flat.cube");
    std::fs::write(&flat, "LUT_1D_SIZE 2\n0 0 0\n1 1 1\n").unwrap();
    let broken = dir.join("broken.cube");
    std::fs::write(&broken, "LUT_3D_SIZE 2\n0 0 0\n").unwrap();
    let gone = dir.join("gone.cube");

    let mut e = Edits::new();
    let (v1, v2) = (e.track(TrackKind::Video), e.track(TrackKind::Video));
    let hidden = e.track(TrackKind::Video);
    let a1 = e.track(TrackKind::Audio);
    let (good, short) = (e.media(&good), e.media(&short));
    let (mute, hdr) = (e.media(&mute), e.media(&hdr));
    let offline = e.media(&dir.join("offline.mov"));
    // Sound alone is fine where it is heard.
    let music = dir.join("music.wav");
    wav(&music, 44_100, 8, 250.0);
    let (music, lost) = (e.media(&music), e.media(&dir.join("lost.wav")));
    let a2 = e.track(TrackKind::Audio);
    e.place(&[a2], music, 0, 0, 150);
    e.place(&[a2], lost, 0, 150, 10);
    e.place(&[v1], music, 0, 150, 10);
    let grade = |version, params| Operation::new(2, GRADE_KIND, version, params);

    // An effect from a plugin, beside a grade that is fine.
    e.place(&[v1, a1], good, 0, 0, 10);
    e.operations(
        v1,
        0,
        vec![
            Operation::new(1, "framecut.blur", 1, json!({})),
            grade(1, json!({ "exposure": 0.5, "from_later": 1 })),
        ],
    );
    // A missing original below a picture that lets it through.
    e.place(&[v1, a1], offline, 0, 10, 10);
    e.place(&[v2], good, 0, 10, 10);
    let over = e.clip(v2, 10);
    e.edit(Edit::SetOpacity {
        clip: over,
        opacity: Opacity::new(0.5),
    });
    // The incoming side of a dissolve needs a missing LUT, four frames before its cut.
    e.place(&[v1], good, 10, 20, 10);
    e.place(&[v1], good, 20, 30, 10);
    e.lut(v1, 30, &gone);
    let out = e.clip(v1, 20);
    e.edit(Edit::AddTransition {
        clip: out,
        transition: TransitionSpec::new(TransitionKind::Other("star_wipe".into()), f(8)),
        with_linked: false,
    });
    // Past the end of its source from its fifth frame on. (One picture more is rounding.)
    e.place(&[v1], short, 20, 40, 10);
    // Two LUTs that can't be used, the missing one again, a grade that can't be read, one from
    // a newer version, and two of them.
    e.place(&[v1], good, 0, 50, 10);
    e.lut(v1, 50, &flat);
    e.place(&[v1], good, 0, 60, 10);
    e.lut(v1, 60, &broken);
    e.place(&[v1], mute, 0, 70, 10);
    e.lut(v1, 70, &gone);
    for (at, operations) in [
        (80, vec![grade(1, json!({ "exposure": "bright" }))]),
        (90, vec![grade(2, json!({}))]),
        (
            100,
            vec![
                grade(1, json!({})),
                Operation::new(3, GRADE_KIND, 1, json!({})),
            ],
        ),
    ] {
        e.place(&[v1], good, 0, at, 10);
        e.operations(v1, at, operations);
    }
    // Colors nobody chose a profile for, sound that isn't there, sound that ends too early.
    e.place(&[v1], hdr, 0, 110, 10);
    e.place(&[a1], mute, 0, 110, 10);
    e.place(&[a1], short, 0, 120, 38);
    // More than 64 samples of a source for each one of the film are silent: at 44.1 kHz in a
    // film at 48 kHz that is from 70 times its speed on.
    for (speed, at) in [(69, 158), (70, 160)] {
        e.edit(Edit::Overwrite {
            tracks: vec![a1],
            at: f(at),
            clip: NewClip::new(music, Time::ZERO, f(1)).with_speed(speed.into()),
        });
    }
    // Titles and generators from newer versions.
    let spec = TitleSpec::new(Template::Unknown("credits_roll".into()), ["The end"]);
    let title = |version| Generator::title(version, spec.to_value());
    e.generator(v1, title(fc_titles::FORMAT_VERSION + 1), 120, 10);
    e.generator(v1, title(fc_titles::FORMAT_VERSION), 130, 10);
    e.generator(v1, Generator::new("particles", 1, json!({})), 140, 10);

    // None of this is seen: a hidden track, under an opaque clip, after the range.
    e.place(&[hidden], offline, 0, 0, 200);
    e.edit(Edit::SetTrackFlags {
        track: hidden,
        flags: TrackFlags {
            muted: true,
            ..Default::default()
        },
    });
    e.place(&[v2], good, 0, 40, 4);
    e.place(&[v1], offline, 0, 170, 10);

    let (seq, ctx) = e.finish();
    let out = dir.join("new folder").join("film.mov");
    let mut job = job(&seq, &out);
    job.range = f(0)..f(168);
    let before = listing(&dir);
    let check = preflight(&job, &ctx, &CancelToken::new()).unwrap();
    for p in &check.problems {
        eprintln!("{p}");
    }
    let found: Vec<_> = check
        .problems
        .iter()
        .map(|p| {
            let at = p.at.unwrap();
            let frame = RATE.frame_at(at, fc_core::Rounding::Nearest);
            assert_eq!(at, f(frame), "{p}");
            (p.kind, p.name.as_str(), frame, p.clips.len())
        })
        .collect();
    let lut = gone.display().to_string();
    use ProblemKind as K;
    let expected = [
        (K::Effect, "good.mov", 0, 1, "framecut.blur"),
        (K::Offline, "offline.mov", 10, 1, "relink"),
        (K::Transition, "good.mov", 26, 1, "star_wipe"),
        (K::Lut, "good.mov", 26, 2, &*lut),
        (K::Coverage, "short.mov", 45, 1, "end at 1.000 s"),
        (K::Lut, "good.mov", 50, 1, "one-dimensional"),
        (K::Lut, "good.mov", 60, 1, "damaged"),
        (K::Effect, "good.mov", 80, 1, "can't be read"),
        (K::Effect, "good.mov", 90, 1, "format 2"),
        (K::Effect, "good.mov", 100, 1, "more than one grade"),
        (K::Sound, "mute.mov", 110, 1, "no sound"),
        (K::Color, "hdr.mov", 110, 1, "PQ"),
        (K::Generator, "The title", 120, 1, "newer version"),
        (K::Sound, "short.mov", 120, 1, "original ends at 1.0"),
        (K::Generator, "The title", 130, 1, "credits_roll"),
        (K::Generator, "The color", 140, 1, "particles"),
        (K::Source, "music.wav", 150, 1, "no pictures"),
        (K::Offline, "lost.wav", 150, 1, "relink"),
        (K::Sound, "music.wav", 160, 1, "70 times its speed"),
    ];
    let named: Vec<_> = expected.iter().map(|e| (e.0, e.1, e.2, e.3)).collect();
    assert_eq!(found, named);
    for (p, e) in check.problems.iter().zip(&expected) {
        assert!(p.message.contains(e.4), "{p} says {}", e.4);
    }
    let text = check.problems[3].to_string();
    assert!(
        text.starts_with("good.mov and another clip at 1.083 s on the timeline: the LUT "),
        "{text}"
    );

    // The export refuses it with the same list, before it creates even the folder.
    let err = fc_export::export(&job, &ctx, &mut Unreached, None, &CancelToken::new());
    match err.unwrap_err() {
        ExportError::Problems(problems) => assert_eq!(problems, check.problems),
        e => panic!("{e}"),
    }
    assert_eq!(listing(&dir), before, "nothing created");
    let _ = std::fs::remove_dir_all(dir);
}

/// A copy that stopped halfway says it is as long as the whole file. What it still holds can be
/// exported; what it lacks is named, instead of a frozen picture and silence.
#[test]
fn a_half_copied_original_is_refused_where_it_ends() {
    let dir = scratch("half-copied");
    let whole = small("whole.mov", 48).write(&dir);
    let half = dir.join("half.mov");
    let bytes = std::fs::read(&whole).unwrap();
    std::fs::write(&half, &bytes[..bytes.len() * 3 / 5]).unwrap();
    let found = providers().probe(&half).unwrap();
    let last = found.cut_off().expect("it says where it ends");
    let frames = RATE.frame_at(last, fc_core::Rounding::Down);
    assert!((12..40).contains(&frames), "{frames} frames are left");

    let mut e = Edits::new();
    let v1 = e.track(TrackKind::Video);
    let a1 = e.track(TrackKind::Audio);
    let media = e.media(&half);
    e.place(&[v1, a1], media, 0, 0, frames);
    e.place(&[v1, a1], media, 0, 100, 48);
    let (seq, ctx) = e.finish();
    let mut job = job(&seq, &dir.join("film.mov"));
    job.range = f(0)..f(frames);
    let check = preflight(&job, &ctx, &CancelToken::new()).unwrap();
    assert_eq!(check.problems, [], "all of this is there");

    job.range = f(0)..f(148);
    let problems = preflight(&job, &ctx, &CancelToken::new()).unwrap().problems;
    let kinds: Vec<_> = problems.iter().map(|p| p.kind).collect();
    // By time: the sound is refused for the clip as a whole.
    assert_eq!(kinds, [ProblemKind::Sound, ProblemKind::Coverage]);
    assert_eq!(problems[0].at, Some(f(100)));
    let shown = RATE.frame_at(problems[1].at.unwrap(), fc_core::Rounding::Nearest);
    assert!((0..=2).contains(&(shown - 100 - frames)), "frame {shown}");
    for p in &problems {
        let text = p.to_string();
        assert!(text.starts_with("half.mov at "), "{text}");
        assert!(text.contains("is incomplete: the file ends at "), "{text}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// A copy that stopped before the first sound, which the clip was cut with.
#[test]
fn sound_that_was_not_copied_is_not_taken_for_a_silent_original() {
    let dir = scratch("lost-sound");
    let path = small("clip.mov", 48).write(&dir);
    let bytes = std::fs::read(&path).unwrap();
    let mut e = Edits::new();
    let v1 = e.track(TrackKind::Video);
    let a1 = e.track(TrackKind::Audio);
    let half = dir.join("half.mov");
    let media = e.media(&half);
    e.place(&[v1, a1], media, 0, 0, 1);
    let (seq, ctx) = e.finish();
    let found = (0..bytes.len()).step_by(16).find_map(|len| {
        std::fs::write(&half, &bytes[..len]).unwrap();
        let found = providers().probe(&half).ok()?;
        (found.streams.first()?.cut_off? >= f(1)).then_some(found)
    });
    let found = found.expect("the first picture is there");
    assert!(found.has_lost_sound() && found.audio().is_none());
    let job = job(&seq, &dir.join("film.mov"));
    let problems = preflight(&job, &ctx, &CancelToken::new()).unwrap().problems;
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].kind, ProblemKind::Sound);
    let text = problems[0].to_string();
    assert!(
        text.contains("is incomplete: its sound is missing"),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_output_is_checked_before_anything_is_written() {
    let dir = scratch("output");
    let good = small("good.mov", 24).write(&dir);
    let mut e = Edits::new();
    let v1 = e.track(TrackKind::Video);
    let media = e.media(&good);
    e.place(&[v1], media, 0, 0, 24);
    let music = dir.join("music.mov");
    wav(&music, 44_100, 1, 250.0);
    let media = e.media(&music);
    let a1 = e.track(TrackKind::Audio);
    e.place(&[a1], media, 0, 0, 24);
    let (seq, ctx) = e.finish();
    let kinds = |job: &ExportJob, ctx: &ExportContext| -> Vec<ProblemKind> {
        let check = preflight(job, ctx, &CancelToken::new()).unwrap();
        check.problems.iter().map(|p| p.kind).collect()
    };
    let refused = |job: &ExportJob, ctx: &ExportContext| {
        fc_export::export(job, ctx, &mut Unreached, None, &CancelToken::new()).unwrap_err()
    };
    let out = dir.join("film.mov");
    let fine = job(&seq, &out);
    let check = preflight(&fine, &ctx, &CancelToken::new()).unwrap();
    assert!(check.problems.is_empty(), "{:?}", check.problems);
    assert_eq!((check.frames, check.duration), (24, f(24)));
    assert_eq!(check.encoder.unwrap().name, "prores_ks");
    assert!(check.free_bytes.is_some());
    let unknown = ExportContext {
        files: ExportFiles {
            free_space: ExportFiles::PORTABLE.free_space,
            ..FILES
        },
        ..ctx.clone()
    };
    let check = preflight(&fine, &unknown, &CancelToken::new()).unwrap();
    assert_eq!(check.free_bytes, None);
    assert!(check.problems.is_empty(), "unknown stops nothing");

    // A small disk, by the size of a real master: 4K ProRes HQ runs at some 700 Mbit/s.
    let mut master = fine.clone();
    master.format = None;
    let full = ExportContext {
        files: ExportFiles {
            free_space: |folder| {
                assert!(folder.is_dir());
                Ok(80_000_000)
            },
            ..FILES
        },
        ..ctx.clone()
    };
    master.output = dir.join("not yet").join("there").join("film.mov");
    let check = preflight(&master, &full, &CancelToken::new()).unwrap();
    assert!(
        (85_000_000..100_000_000).contains(&check.estimated_bytes),
        "{}",
        check.estimated_bytes
    );
    assert_eq!(check.free_bytes, Some(80_000_000));
    let text = refused(&master, &full).to_string();
    assert!(
        text.contains("not enough space") && text.contains("80 MB is free"),
        "{text}"
    );
    assert_eq!(kinds(&master, &full), [ProblemKind::DiskSpace]);
    assert!(kinds(&fine, &full).is_empty(), "a small one fits");

    // Room enough, on a memory card whose files end just below 4 GiB.
    let card = ExportContext {
        files: ExportFiles {
            free_space: |_| Ok(u64::MAX),
            largest_file: |folder| {
                assert!(folder.is_dir());
                Ok(Some(u64::from(u32::MAX)))
            },
            ..FILES
        },
        ..ctx.clone()
    };
    assert!(kinds(&master, &card).is_empty(), "90 MB fit");
    let mut long = master.clone();
    long.range = Time::ZERO..Time::from_secs_int(60);
    let text = refused(&long, &card).to_string();
    assert!(
        text.contains("too large for the disk") && text.contains("at most 4.3 GB"),
        "{text}"
    );
    assert_eq!(kinds(&long, &card), [ProblemKind::FileSize]);

    // Each with its own error, whatever else is wrong.
    std::fs::write(&out, b"someone's").unwrap();
    assert_eq!(kinds(&fine, &ctx), [ProblemKind::OutputExists]);
    assert!(matches!(refused(&fine, &ctx), ExportError::OutputExists(p) if p == out));
    let mut over = fine.clone();
    over.overwrite = true;
    assert!(kinds(&over, &ctx).is_empty());
    over.output = good.clone();
    assert_eq!(kinds(&over, &ctx), [ProblemKind::OverwritesSource]);
    assert!(matches!(
        refused(&over, &ctx),
        ExportError::WouldOverwriteSource(_)
    ));
    let mut empty = fine.clone();
    empty.range = f(3)..f(3);
    assert_eq!(
        kinds(&empty, &ctx),
        [ProblemKind::EmptyRange, ProblemKind::OutputExists]
    );
    assert!(matches!(refused(&empty, &ctx), ExportError::EmptyRange));

    over.output = music.clone();
    assert_eq!(kinds(&over, &ctx), [ProblemKind::OverwritesSource]);

    // Somewhere no folder can be made, and where one is in the way.
    let mut inside = fine.clone();
    inside.output = out.join("film.mov");
    assert_eq!(kinds(&inside, &ctx), [ProblemKind::OutputFolder]);
    let text = refused(&inside, &ctx).to_string();
    assert!(text.contains("is a file, not a folder"), "{text}");
    let mut folder = over.clone();
    folder.output = dir.clone();
    assert_eq!(kinds(&folder, &ctx), [ProblemKind::OutputFolder]);

    // No encoder: named, with the reason.
    let mut without = ctx.clone();
    without.excluded_encoders = vec!["prores_ks".into()];
    assert_eq!(
        kinds(&fine, &without),
        [ProblemKind::OutputExists, ProblemKind::Encoder]
    );
    assert_eq!(std::fs::read(&out).unwrap(), b"someone's");

    // Cancelled before it started.
    let cancel = CancelToken::new();
    cancel.cancel();
    assert!(matches!(
        preflight(&fine, &ctx, &cancel),
        Err(ExportError::Cancelled)
    ));
    let _ = std::fs::remove_dir_all(dir);
}

/// Draws on the CPU, and spoils the LUT files once the first frame has started.
struct SpoilsLuts {
    cpu: CpuFrameRenderer,
    luts: Vec<PathBuf>,
    /// Whether each frame had its LUT.
    seen: Vec<bool>,
}

impl FrameRenderer for SpoilsLuts {
    fn device(&self) -> Option<Arc<dyn GpuDevice>> {
        None
    }
    fn begin_plan(&mut self, plan: &FramePlan<'_>) -> Result<(), String> {
        std::fs::write(&self.luts[0], "nothing").unwrap();
        let _ = std::fs::remove_file(&self.luts[1]);
        let Input::File { look, .. } = plan.slot.layers[0].a.input else {
            panic!("a file");
        };
        self.seen
            .push(plan.appearance(look).unwrap().grade.lut.is_some());
        self.cpu.begin_plan(plan)
    }
    fn finish(&mut self, out: &mut Vec<u16>) -> Result<(), String> {
        self.cpu.finish(out)
    }
    fn describe(&self) -> String {
        "spoiling".into()
    }
}

#[test]
fn a_film_with_nothing_wrong_in_what_shows_is_not_refused() {
    let dir = scratch("fine");
    // Its sound was recorded for one of its two seconds.
    let quiet = Source {
        sound_frames: 24,
        ..small("quiet.mov", 48)
    }
    .write(&dir);
    let mut e = Edits::new();
    let (v1, v2) = (e.track(TrackKind::Video), e.track(TrackKind::Video));
    let a1 = e.track(TrackKind::Audio);
    let quiet = e.media(&quiet);
    let offline = e.media(&dir.join("offline.mov"));
    e.place(&[v1, a1], quiet, 0, 0, 48);
    // A title nobody typed anything into, and a clip nobody can see.
    let blank = TitleSpec::new(Template::LowerThird, ["", ""]);
    let blank = Generator::title(fc_titles::FORMAT_VERSION, blank.to_value());
    e.generator(v2, blank.clone(), 0, 12);
    e.place(&[v2], offline, 0, 12, 12);
    let clip = e.clip(v2, 12);
    let opacity = Opacity::new(0.0);
    e.edit(Edit::SetOpacity { clip, opacity });
    // The blank title over nothing, up to the end of the film.
    e.generator(v2, blank, 48, 6);

    let (seq, ctx) = e.finish();
    let out = dir.join("film.mov");
    let job = job(&seq, &out);
    let found = preflight(&job, &ctx, &CancelToken::new()).unwrap();
    assert_eq!(found.problems, []);
    let ctx = ExportContext {
        providers: providers(),
        ..ctx
    };
    let mut cpu = CpuFrameRenderer::new(1);
    let report = fc_export::export(&job, &ctx, &mut cpu, None, &CancelToken::new()).unwrap();
    assert_eq!(report.frames, 54);

    let luma = |frame: &fc_media::VideoFrame, x: usize, y: usize| {
        let fc_media::FrameData::Cpu(planes) = &frame.data else {
            panic!("decoded in software");
        };
        let at = y * planes.stride(0) + 2 * x;
        let code = u16::from_le_bytes([planes.plane(0)[at], planes.plane(0)[at + 1]]);
        (f64::from(code) - 64.0) / 876.0
    };
    let film = pictures(&out);
    assert_eq!(film.len(), 54);
    for (n, picture) in film.iter().enumerate() {
        // Blocks of four pixels: white, black, two bits of file, eight of frame.
        let block = |b: usize| luma(picture, 4 * b + 2, 3) > 0.5;
        if n < 48 {
            assert!(block(0) && !block(1), "picture {n} shows the source");
            let shown = (4..BLOCKS).fold(0, |v, b| v << 1 | usize::from(block(b)));
            assert_eq!(shown, n);
        } else {
            assert!(
                (0..16).all(|b| luma(picture, 4 * b, 20) < 0.01),
                "{n} is black"
            );
        }
    }
    let heard = sound(&out);
    let level = |frame: i64| {
        let from = sample_at(f(frame)) as usize;
        amplitude(&heard[from..from + 4800], 500.0)
    };
    assert!((level(10) - 0.1).abs() < 0.01, "{}", level(10));
    assert!(level(30) < 0.002, "{}", level(30));
    let _ = std::fs::remove_dir_all(dir);
}

/// Draws on the CPU, and holds each frame's originals until it is read, as a GPU does.
struct Holding {
    cpu: CpuFrameRenderer,
    held: VecDeque<Vec<PictureState>>,
    /// The most originals a frame was drawn from.
    most: usize,
}

impl FrameRenderer for Holding {
    fn device(&self) -> Option<Arc<dyn GpuDevice>> {
        None
    }
    fn begin_plan(&mut self, plan: &FramePlan<'_>) -> Result<(), String> {
        let pictures = plan.slot.pictures.clone();
        self.most = self.most.max(pictures.len());
        self.held.push_back(pictures);
        self.cpu.begin_plan(plan)
    }
    fn finish(&mut self, out: &mut Vec<u16>) -> Result<(), String> {
        self.held.pop_front();
        self.cpu.finish(out)
    }
    fn depth(&self) -> usize {
        2
    }
    fn describe(&self) -> String {
        "holding".into()
    }
}

#[test]
fn a_stack_of_eight_exports_across_a_cut_and_nine_are_refused() {
    let dir = scratch("stack");
    // Two sizes, so no decoder of the first shot can go on with the second.
    let wide = small("wide.mov", 24).write(&dir);
    let narrow = Source {
        size: (48, 36),
        ..small("narrow.mov", 24)
    }
    .write(&dir);
    let mut e = Edits::new();
    let (wide, narrow) = (e.media(&wide), e.media(&narrow));
    let tracks: Vec<_> = (0..9).map(|_| e.track(TrackKind::Video)).collect();
    for (i, &track) in tracks.iter().enumerate() {
        let from = i as i64;
        e.place(&[track], wide, from, 0, 4);
        e.place(&[track], narrow, from, 4, 4);
        for at in [0, 4] {
            let clip = e.clip(track, at);
            let opacity = Opacity::new(0.5);
            e.edit(Edit::SetOpacity { clip, opacity });
        }
    }
    let top = tracks[8];
    let hide = |muted| Edit::SetTrackFlags {
        track: top,
        flags: TrackFlags {
            muted,
            ..Default::default()
        },
    };
    let out = dir.join("film.mov");
    let resolver = Arc::new(e.resolver);
    let (project, seq) = (&mut e.project, e.seq);
    let mut run = |renderer: &mut Holding| {
        let sequence = Arc::new(project.sequence(seq).unwrap().clone());
        let result = fc_export::export(
            &job(&sequence, &out),
            &context(resolver.clone()),
            renderer,
            None,
            &CancelToken::new(),
        );
        project.apply(seq, hide(true)).unwrap();
        result
    };
    let mut renderer = Holding {
        cpu: CpuFrameRenderer::new(1),
        held: VecDeque::new(),
        most: 0,
    };
    let problems = match run(&mut renderer).unwrap_err() {
        ExportError::Problems(problems) => problems,
        e => panic!("{e}"),
    };
    let [p] = &problems[..] else {
        panic!("{problems:?}");
    };
    assert_eq!(
        (p.kind, p.at, p.clips.len()),
        (ProblemKind::Stacked, Some(f(0)), 9)
    );
    assert!(p.message.contains("more than 8 videos"), "{p}");
    assert_eq!(renderer.most, 0);

    // The ninth hidden: every layer needs a new decoder at the cut, while the renderer still
    // draws from the old ones.
    assert_eq!(run(&mut renderer).unwrap().frames, 8);
    assert_eq!(renderer.most, 8);
    assert!(renderer.held.is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn luts_changed_during_an_export_change_nothing() {
    let dir = scratch("pinned");
    let good = small("good.mov", 24).write(&dir);
    let luts = vec![dir.join("one.cube"), dir.join("two.cube")];
    let identity = "LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";
    for lut in &luts {
        std::fs::write(lut, identity).unwrap();
    }
    let mut e = Edits::new();
    let v1 = e.track(TrackKind::Video);
    let media = e.media(&good);
    for (i, lut) in luts.iter().enumerate() {
        let at = 4 * i as i64;
        e.place(&[v1], media, at, at, 4);
        e.lut(v1, at, lut);
    }
    let (seq, ctx) = e.finish();
    let ctx = ExportContext {
        providers: providers(),
        ..ctx
    };
    let mut renderer = SpoilsLuts {
        cpu: CpuFrameRenderer::new(1),
        luts,
        seen: Vec::new(),
    };
    let out = dir.join("film.mov");
    let cancel = CancelToken::new();
    fc_export::export(&job(&seq, &out), &ctx, &mut renderer, None, &cancel).unwrap();
    assert_eq!(renderer.seen, [true; 8]);
    let _ = std::fs::remove_dir_all(dir);
}

/// Draws on the CPU; something else happens on the machine once the first frame has started.
struct Meanwhile<F> {
    cpu: CpuFrameRenderer,
    then: Option<F>,
}

impl<F: FnOnce()> FrameRenderer for Meanwhile<F> {
    fn device(&self) -> Option<Arc<dyn GpuDevice>> {
        None
    }
    fn begin_plan(&mut self, plan: &FramePlan<'_>) -> Result<(), String> {
        if let Some(then) = self.then.take() {
            then();
        }
        self.cpu.begin_plan(plan)
    }
    fn finish(&mut self, out: &mut Vec<u16>) -> Result<(), String> {
        self.cpu.finish(out)
    }
    fn describe(&self) -> String {
        "not alone".into()
    }
}

/// Something gave a source a new date while the export ran (a sync tool, a drive that keeps
/// local time): it is the same footage, and the film is done.
#[test]
fn a_source_with_a_new_date_is_still_the_source() {
    let dir = scratch("touched");
    let path = small("only.mov", 6).write(&dir);
    let mut e = Edits::new();
    let v1 = e.track(TrackKind::Video);
    let media = e.media(&path);
    e.place(&[v1], media, 0, 0, 6);
    let (seq, ctx) = e.finish();
    let ctx = ExportContext {
        providers: providers(),
        ..ctx
    };
    let before = std::fs::metadata(&path).unwrap().modified().unwrap();
    let mut renderer = Meanwhile {
        cpu: CpuFrameRenderer::new(1),
        then: Some(|| {
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            let hour = std::time::Duration::from_secs(3600);
            file.set_modified(before + hour).unwrap();
        }),
    };
    let out = dir.join("film.mov");
    let cancel = CancelToken::new();
    let r = fc_export::export(&job(&seq, &out), &ctx, &mut renderer, None, &cancel);
    assert_eq!(r.unwrap().output, out);
    assert_ne!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        before
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// The other file has the same shape, so it opens and decodes like the source.
#[test]
fn a_source_replaced_during_an_export_is_not_exported() {
    let dir = scratch("swapped");
    let first = small("first.mov", 8).write(&dir);
    let second = small("second.mov", 8).write(&dir);
    let mut e = Edits::new();
    let v1 = e.track(TrackKind::Video);
    let (a, b) = (e.media(&first), e.media(&second));
    e.place(&[v1], a, 0, 0, 8);
    e.place(&[v1], b, 0, 8, 8);
    let (seq, ctx) = e.finish();
    let ctx = ExportContext {
        providers: providers(),
        ..ctx
    };
    let mut renderer = Meanwhile {
        cpu: CpuFrameRenderer::new(1),
        then: Some(|| {
            std::fs::remove_file(&second).unwrap();
            let other = Source {
                id: 1,
                ..small("second.mov", 8)
            };
            other.write(&dir);
        }),
    };
    let out = dir.join("film.mov");
    let cancel = CancelToken::new();
    let result = fc_export::export(&job(&seq, &out), &ctx, &mut renderer, None, &cancel);
    match result.map(|r| r.output) {
        Err(ExportError::Decode { path, message }) => {
            assert_eq!(path, second);
            assert!(message.contains("second") && message.contains("replaced"));
        }
        other => panic!("{other:?}"),
    }
    assert!(!out.exists());
    let _ = std::fs::remove_dir_all(dir);
}

/// Cancels the export when it opens an original, as if the person did then.
#[derive(Debug)]
struct CancelsOnOpening {
    inner: FfmpegProvider,
    cancel: CancelToken,
    opened: AtomicUsize,
}

impl MediaProvider for CancelsOnOpening {
    pass_on!(about);
    fn open_video(
        &self,
        path: &Path,
        stream: u32,
        prefs: &DecodePreferences,
    ) -> Result<Box<dyn VideoSession>, MediaError> {
        self.opened.fetch_add(1, Ordering::Relaxed);
        self.cancel.cancel();
        self.inner.open_video(path, stream, prefs)
    }
    fn open_audio(
        &self,
        path: &Path,
        _: u32,
        _: AudioFormat,
    ) -> Result<Box<dyn AudioSession>, MediaError> {
        panic!("opening sound of {}", path.display());
    }
}

#[test]
fn a_cancel_while_originals_open_opens_no_more() {
    let dir = scratch("cancel-opening");
    let mut e = Edits::new();
    let v1 = e.track(TrackKind::Video);
    for (i, name) in ["a.mov", "b.mov", "c.mov"].into_iter().enumerate() {
        let media = e.media(&small(name, 12).write(&dir));
        e.place(&[v1], media, 0, i as i64 * 6, 6);
    }
    let (seq, ctx) = e.finish();
    let cancel = CancelToken::new();
    let provider = Arc::new(CancelsOnOpening {
        inner: FfmpegProvider::new(),
        cancel: cancel.clone(),
        opened: AtomicUsize::new(0),
    });
    let mut providers = ProviderRegistry::new();
    providers.register(provider.clone());
    let ctx = ExportContext { providers, ..ctx };
    let job = job(&seq, &dir.join("out.mov"));
    let result = fc_export::export(&job, &ctx, &mut Unreached, None, &cancel);
    assert!(matches!(result, Err(ExportError::Cancelled)), "{result:?}");
    assert_eq!(provider.opened.load(Ordering::Relaxed), 1);
    assert_eq!(listing(&dir).len(), 3, "nothing written");
    let _ = std::fs::remove_dir_all(dir);
}

/// Remembers the temporary files exports write.
#[derive(Debug)]
struct Remembers {
    inner: FfmpegProvider,
    paths: Arc<Mutex<Vec<PathBuf>>>,
}

impl MediaProvider for Remembers {
    pass_on!(about, decoding);
    fn create_writer(
        &self,
        path: &Path,
        spec: &WriterSpec,
        prefs: &EncodePreferences,
    ) -> Result<Box<dyn MediaWriter>, MediaError> {
        self.paths.lock().unwrap().push(path.to_path_buf());
        self.inner.create_writer(path, spec, prefs)
    }
}

#[test]
fn an_export_removes_what_crashed_ones_left() {
    let dir = scratch("leftovers");
    let good = small("good.mov", 24).write(&dir);
    let mut e = Edits::new();
    let v1 = e.track(TrackKind::Video);
    let media = e.media(&good);
    e.place(&[v1], media, 0, 0, 6);
    let (seq, ctx) = e.finish();
    let paths = Arc::new(Mutex::new(Vec::new()));
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(Remembers {
        inner: FfmpegProvider::new(),
        paths: paths.clone(),
    }));
    let ctx = ExportContext { providers, ..ctx };
    let export = |name: &str| {
        let job = job(&seq, &dir.join(name));
        fc_export::export(
            &job,
            &ctx,
            &mut CpuFrameRenderer::new(1),
            None,
            &CancelToken::new(),
        )
        .unwrap();
    };
    export("one.mov");
    export("two.mov");
    let [crashed, running] = &paths.lock().unwrap().clone()[..] else {
        panic!()
    };
    // As a crash leaves it: the file is there, nobody holds it. The other belongs to an export
    // still running in another program.
    std::fs::write(crashed, b"half a film").unwrap();
    let held = (ctx.files.create_held)(running).unwrap();
    export("three.mov");
    assert!(!crashed.exists());
    assert!(running.exists());
    drop(held);
    assert_eq!(sweep_leftovers(&dir, &ctx.files), [running.as_path()]);
    let names: Vec<_> = listing(&dir)
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["good.mov", "one.mov", "three.mov", "two.mov"]);
    let _ = std::fs::remove_dir_all(dir);
}
