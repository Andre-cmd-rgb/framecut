//! Sources that break while they are read: the export stops, says which clip and when, and
//! leaves no file. It never fills in a frozen picture or silence.

use std::path::Path;
use std::sync::Arc;

use fc_color::ProfileRegistry;
use fc_core::{FrameRate, Time};
use fc_export::{
    CancelToken, CpuFrameRenderer, ExportContext, ExportError, ExportJob, Preset, REC709_LIMITED,
};
use fc_ffmpeg::FfmpegProvider;
use fc_media::{
    AudioBlock, AudioFormat, AudioSession, DamagePolicy, DecodePreferences, EncodePreferences,
    MediaError, MediaProvider, MediaWriter, ProviderRegistry, VideoFrame, VideoSession,
    VideoSessionInfo, WriterSpec,
};
use fc_playback::ProbeResolver;
use fc_timeline::{Edit, NewClip, Project, Sequence, TrackKind};

use crate::pass_on;
use crate::synthetic::*;

const RATE: FrameRate = FrameRate::FPS_24;

fn f(n: i64) -> Time {
    RATE.time_of_frame(n)
}

/// How `bad.mov` breaks once its reader gets to picture 6.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Break {
    /// The pictures end, as if the file were shorter than it says.
    PicturesEnd,
    /// Two pictures are left out.
    PicturesMissing,
    /// Reading a picture fails.
    PictureFails,
    /// Reading its sound fails.
    SoundFails,
    /// This machine has no decoder for its pictures.
    NoPictureDecoder,
    /// This machine has no decoder for its sound.
    NoSoundDecoder,
}

const BROKEN: i64 = 6;

#[derive(Debug)]
struct Breaking {
    inner: FfmpegProvider,
    how: Break,
}

impl Breaking {
    fn breaks(&self, path: &Path) -> bool {
        path.file_name().is_some_and(|n| n == "bad.mov")
    }
}

/// Pictures of one file, breaking if told how. Never switches to another file, so each file
/// gets a session that knows.
#[derive(Debug)]
struct Pictures(Box<dyn VideoSession>, Option<Break>);

impl VideoSession for Pictures {
    fn info(&self) -> &VideoSessionInfo {
        self.0.info()
    }
    fn seek(&mut self, time: Time) -> Result<(), MediaError> {
        self.0.seek(time)
    }
    fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        let frame = self.0.next_frame()?;
        let Some(how) = self.1 else { return Ok(frame) };
        if frame.as_ref().is_none_or(|v| v.pts < f(BROKEN)) {
            return Ok(frame);
        }
        match how {
            Break::PicturesEnd => Ok(None),
            Break::PictureFails => Err(damaged()),
            Break::PicturesMissing if frame.is_some_and(|v| v.pts == f(BROKEN)) => {
                self.0.next_frame()?;
                self.0.next_frame()
            }
            _ => unreachable!("sound breaks elsewhere"),
        }
    }
}

#[derive(Debug)]
struct BreakingSound(Box<dyn AudioSession>);

impl AudioSession for BreakingSound {
    fn format(&self) -> AudioFormat {
        self.0.format()
    }
    fn seek(&mut self, time: Time) -> Result<(), MediaError> {
        self.0.seek(time)
    }
    fn next_block(&mut self) -> Result<Option<AudioBlock>, MediaError> {
        match self.0.next_block()? {
            Some(b) if b.start >= f(BROKEN) => Err(damaged()),
            b => Ok(b),
        }
    }
}

fn damaged() -> MediaError {
    MediaError::Provider {
        provider: "test",
        message: "bad data".into(),
    }
}

impl MediaProvider for Breaking {
    pass_on!(about);
    fn open_video(
        &self,
        path: &Path,
        stream: u32,
        prefs: &DecodePreferences,
    ) -> Result<Box<dyn VideoSession>, MediaError> {
        assert_eq!(prefs.damage, DamagePolicy::Report);
        if self.breaks(path) && self.how == Break::NoPictureDecoder {
            return Err(MediaError::Unsupported("no decoder".into()));
        }
        let session = self.inner.open_video(path, stream, prefs)?;
        let breaks = self.breaks(path) && self.how != Break::SoundFails;
        Ok(Box::new(Pictures(session, breaks.then_some(self.how))))
    }
    fn open_audio(
        &self,
        path: &Path,
        _: u32,
        _: AudioFormat,
    ) -> Result<Box<dyn AudioSession>, MediaError> {
        panic!("sound of {} that may skip damage", path.display());
    }
    fn open_audio_with(
        &self,
        path: &Path,
        stream: u32,
        format: AudioFormat,
        damage: DamagePolicy,
    ) -> Result<Box<dyn AudioSession>, MediaError> {
        assert_eq!(damage, DamagePolicy::Report);
        if self.breaks(path) && self.how == Break::NoSoundDecoder {
            return Err(MediaError::Unsupported("no decoder".into()));
        }
        let session = self.inner.open_audio_with(path, stream, format, damage)?;
        if self.breaks(path) && self.how == Break::SoundFails {
            return Ok(Box::new(BreakingSound(session)));
        }
        Ok(session)
    }
    fn create_writer(
        &self,
        path: &Path,
        spec: &WriterSpec,
        prefs: &EncodePreferences,
    ) -> Result<Box<dyn MediaWriter>, MediaError> {
        let late = matches!(self.how, Break::NoPictureDecoder | Break::NoSoundDecoder);
        assert!(!late, "found out before writing");
        self.inner.create_writer(path, spec, prefs)
    }
}

/// `first` for a second, then the first second of `second`, each with its sound.
fn two_shots(dir: &Path, first: &str, second: &str) -> (Arc<Sequence>, ExportContext) {
    let mut project = Project::new();
    let seq = project.add_sequence("strict", RATE);
    let mut resolver = ProbeResolver::new(providers(), ProfileRegistry::with_builtins());
    let tracks: Vec<_> = [TrackKind::Video, TrackKind::Audio]
        .into_iter()
        .map(|kind| {
            let track = Edit::AddTrack { kind, index: None };
            project.apply(seq, track).unwrap().track.unwrap()
        })
        .collect();
    for (i, name) in [first, second].into_iter().enumerate() {
        let path = dir.join(name);
        let media = project.add_media(&path);
        resolver.insert(media, &path);
        let place = Edit::Overwrite {
            tracks: tracks.clone(),
            at: f(24 * i as i64),
            clip: NewClip::new(media, Time::ZERO, f(24)),
        };
        project.apply(seq, place).unwrap();
    }
    let seq = Arc::new(project.sequence(seq).unwrap().clone());
    (seq, context(Arc::new(resolver)))
}

fn export(dir: &Path, seq: Arc<Sequence>, ctx: &ExportContext) -> Result<u64, ExportError> {
    let mut job = ExportJob::whole(seq, Preset::MasterProRes422Hq, dir.join("film.mov"));
    job.format = Some(prores(64, 36, RATE, REC709_LIMITED));
    let mut renderer = CpuFrameRenderer::new(1);
    fc_export::export(&job, ctx, &mut renderer, None, &CancelToken::new()).map(|r| r.frames)
}

fn small(name: &'static str) -> Source {
    Source {
        size: (64, 36),
        ..Source::new(name, 0, RATE, 24)
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_source_that_breaks_on_the_way_stops_the_export() {
    let dir = scratch("strict");
    small("good.mov").write(&dir);
    small("bad.mov").write(&dir);
    let (seq, ctx) = two_shots(&dir, "good.mov", "bad.mov");
    for (how, at, why) in [
        // The last picture may stand for one more, never for two.
        (Break::PicturesEnd, 24 + 7, "pictures end at 0.250 s"),
        (
            Break::PicturesMissing,
            24 + 6,
            "between 0.250 s and 0.333 s are missing",
        ),
        (Break::PictureFails, 24 + 6, "can't be read at"),
        (Break::SoundFails, 24 + 6, "sound"),
        // Before anything is written, however late in the film it is.
        (Break::NoPictureDecoder, 24, "can't be opened: "),
        (Break::NoSoundDecoder, 24, "can't be opened: "),
    ] {
        let mut providers = ProviderRegistry::new();
        providers.register(Arc::new(Breaking {
            inner: FfmpegProvider::new(),
            how,
        }));
        let ctx = ExportContext {
            providers,
            ..ctx.clone()
        };
        let result = export(&dir, seq.clone(), &ctx);
        let err = result.expect_err(&format!("{how:?}"));
        assert!(matches!(err, ExportError::Decode { .. }), "{how:?}: {err}");
        let text = err.to_string();
        eprintln!("{how:?}: {text}");
        let exact = format!("{:.3} s on the timeline", f(at).as_secs_f64());
        // Sound is read a block ahead.
        let early = format!("{:.3} s on the timeline", f(at - 1).as_secs_f64());
        let timed = text.contains(&exact) || how == Break::SoundFails && text.contains(&early);
        assert!(
            text.contains("bad.mov") && !text.contains("good.mov") && timed && text.contains(why),
            "{how:?}: {text} should be at {exact}"
        );
        assert_eq!(names(&dir), ["bad.mov", "good.mov"], "{how:?}");
    }
    assert_eq!(export(&dir, seq, &ctx).unwrap(), 48, "it was the break");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn damage_after_the_last_picture_a_clip_shows_does_not_stop_the_export() {
    let dir = scratch("past");
    small("bad.mov").write(&dir);
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(Breaking {
        inner: FfmpegProvider::new(),
        how: Break::PictureFails,
    }));
    // Six pictures, up to the damage; then one more, which is damaged.
    for (frames, fine) in [(BROKEN, true), (BROKEN + 1, false)] {
        let mut project = Project::new();
        let seq = project.add_sequence("strict", RATE);
        let track = Edit::AddTrack {
            kind: TrackKind::Video,
            index: None,
        };
        let track = project.apply(seq, track).unwrap().track.unwrap();
        let path = dir.join("bad.mov");
        let media = project.add_media(&path);
        let mut resolver = ProbeResolver::new(self::providers(), ProfileRegistry::with_builtins());
        resolver.insert(media, &path);
        let place = Edit::Overwrite {
            tracks: vec![track],
            at: Time::ZERO,
            clip: NewClip::new(media, Time::ZERO, f(frames)),
        };
        project.apply(seq, place).unwrap();
        let seq = Arc::new(project.sequence(seq).unwrap().clone());
        let ctx = ExportContext {
            providers: providers.clone(),
            ..context(Arc::new(resolver))
        };
        let result = export(&dir, seq, &ctx);
        assert_eq!(result.is_ok(), fine, "{frames} pictures: {result:?}");
        if fine {
            let film = dir.join("film.mov");
            assert_eq!(pictures(&film).len(), frames as usize);
            std::fs::remove_file(film).unwrap();
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_file_cut_short_stops_the_export() {
    let dir = scratch("cut");
    small("good.mov").write(&dir);
    let bad = small("bad.mov").write(&dir);
    // Its index is at the front and still lists every picture and sound.
    let whole = std::fs::read(&bad).unwrap();
    std::fs::write(&bad, &whole[..whole.len() * 6 / 10]).unwrap();
    let (seq, ctx) = two_shots(&dir, "good.mov", "bad.mov");
    let text = export(&dir, seq, &ctx).unwrap_err().to_string();
    eprintln!("{text}");
    assert!(
        text.contains("bad.mov") && text.contains("on the timeline"),
        "{text}"
    );
    assert_eq!(names(&dir), ["bad.mov", "good.mov"]);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn damage_inside_a_file_stops_the_export() {
    let dir = scratch("damage");
    small("good.mov").write(&dir);
    let bad = small("bad.mov").write(&dir);
    let whole = std::fs::read(&bad).unwrap();
    let (seq, ctx) = two_shots(&dir, "good.mov", "bad.mov");
    // Wherever it is, in a picture or in the sound: a few hundred bytes of nothing.
    for tenth in 3..9 {
        let mut data = whole.clone();
        let from = data.len() * tenth / 10;
        data[from..from + 700].fill(0);
        std::fs::write(&bad, &data).unwrap();
        let text = export(&dir, seq.clone(), &ctx).unwrap_err().to_string();
        eprintln!("{text}");
        assert!(
            text.contains("bad.mov") && text.contains("on the timeline"),
            "{tenth}: {text}"
        );
        assert_eq!(names(&dir), ["bad.mov", "good.mov"]);
    }
    std::fs::write(&bad, &whole).unwrap();
    assert_eq!(export(&dir, seq, &ctx).unwrap(), 48);
    let _ = std::fs::remove_dir_all(dir);
}
