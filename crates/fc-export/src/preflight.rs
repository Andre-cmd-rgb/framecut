//! The check before an export: everything that would stop it or make the film differ from the
//! timeline, found before any file, writer or decoder exists.
//!
//! It walks every frame and every sound of the range the way the export will: the same layers
//! with both sides of transitions and their handles, the same originals, the same titles. All
//! problems are reported at once, each with the clips, what is wrong and where on the timeline
//! it first matters, so they can be fixed in one go. Preview shows a clip as well as it can;
//! an export never substitutes anything.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fc_color::{CubeError, CubeLut};
use fc_core::{ClipId, MediaId, Rational, Time};
use fc_media::{
    EncoderInfo, MediaError, ProResProfile, RateControl, Rect, SourceDescription,
    StreamDescription, StreamKind, VideoCodec, WriterSpec,
};
use fc_playback::grade::{GRADE_KIND, GRADE_VERSION, GradeParams, LutCache};
use fc_playback::mixdown::too_fast_to_hear;
use fc_playback::plan::{Evaluator, Program, Resolve, Sources};
use fc_playback::{AudioSource, ResolvedSource, SourceResolver};
use fc_render::{PlaneSetup, place, source_params};
use fc_timeline::{
    AudioPart, Clip, ClipSource, Gain, Generator, LayerContent, LinkGroup, Opacity, Sequence,
    TransitionKind,
};
use fc_titles::{Template, TitleSpec};

use crate::coverage::Span;
use crate::files::{protected_at, protected_files};
use crate::{CancelToken, ExportContext, ExportError, ExportJob};

/// How far a clip may be heard past the start or end of its original before that counts as
/// missing sound: lengths in file headers are rounded.
fn sound_slack() -> Time {
    Time::from_seconds(Rational::new(1, 2))
}

/// Threads opening files at once.
const PROBES: usize = 4;

/// The most pictures of originals one frame may be drawn from. Each needs a decoder of its own
/// with some twenty decoded pictures, about half a gigabyte for a 10-bit 4K original, all of
/// them open at once: without a limit a tall stack of see-through layers takes a machine's
/// memory far into the film. Layers under an opaque one don't count.
pub(crate) const MAX_STACKED: usize = 8;

/// What a [`Problem`] is about, so a UI can offer the fitting fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ProblemKind {
    /// The range holds no frames.
    EmptyRange,
    /// A file is at the output and may not be replaced.
    OutputExists,
    /// The output is a file of the project.
    OverwritesSource,
    /// The output can't be created where it should go.
    OutputFolder,
    /// The file would not fit on the disk.
    DiskSpace,
    /// The file would be larger than the disk's file system allows.
    FileSize,
    /// This machine has no working encoder for the preset.
    Encoder,
    /// An original can't be found: relink it.
    Offline,
    /// An original can't be read, lacks a stream, or holds pictures that can't be drawn.
    Source,
    /// A clip or a transition shows time its original has no pictures for.
    Coverage,
    /// Colors would come out wrong: choose an input profile.
    Color,
    /// A LUT is missing or can't be used.
    Lut,
    /// An effect this version can't apply.
    Effect,
    /// A title or color this version can't draw.
    Generator,
    /// A transition this version can't draw.
    Transition,
    /// A clip's sound is missing.
    Sound,
    /// More originals show through each other at once than can be decoded.
    Stacked,
}

/// One thing that keeps a job from being exported. Displayed as one line for people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub kind: ProblemKind,
    /// The clips it affects, as the timeline reaches them; the sound linked to a picture counts
    /// with it. Empty when it is about the job.
    pub clips: Vec<ClipId>,
    /// The media of the first of them.
    pub media: Option<MediaId>,
    /// Timeline time where it first matters.
    pub at: Option<Time>,
    /// What people call the first clip: its file's name, for example.
    pub name: String,
    pub message: String,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(at) = self.at {
            write!(f, "{}", self.name)?;
            match self.clips.len() {
                0 | 1 => {}
                2 => f.write_str(" and another clip")?,
                n => write!(f, " and {} other clips", n - 1)?,
            }
            write!(f, " at {}: ", timeline_time(at))?;
        }
        f.write_str(&self.message)
    }
}

/// `t` for messages, such as `12.500 s on the timeline`.
pub(crate) fn timeline_time(t: Time) -> String {
    format!("{:.3} s on the timeline", t.as_secs_f64())
}

/// What [`preflight`] found.
#[derive(Debug)]
pub struct Preflight {
    /// What keeps the job from running, the job itself first, then along the timeline. Empty
    /// when it can.
    pub problems: Vec<Problem>,
    pub frames: u64,
    pub duration: Time,
    /// About how large the file will be.
    pub estimated_bytes: u64,
    /// Space left where it goes; `None` when unknown.
    pub free_bytes: Option<u64>,
    /// The encoder that will be used.
    pub encoder: Option<EncoderInfo>,
    pub(crate) ready: Ready,
}

/// What the check worked out that the export goes on with, so nothing is resolved or loaded
/// again and nothing can change in between.
#[derive(Debug)]
pub(crate) struct Ready {
    pub program: Arc<Program>,
    /// First timeline frame.
    pub first: i64,
    pub sources: Sources,
    /// Every LUT of the range, as it was when checked.
    pub luts: LutCache,
    /// Most sources decoding at once in any frame, and how many usually do.
    pub peak_runs: u16,
    pub usual_runs: u16,
    /// Media shown in the range, each with its first clip and when that shows.
    pub shown: Vec<(MediaId, ClipId, Time)>,
    /// Each sound stream heard in the range, with its first clip and when that sounds.
    pub heard: Vec<(AudioSource, ClipId, Time)>,
    /// Where the pictures of each start and end, where known.
    pub spans: HashMap<MediaId, Span>,
}

/// Collects problems, one per cause.
#[derive(Default)]
struct Found {
    problems: Vec<Problem>,
    /// Link groups each problem's clips belong to, by the same index.
    links: Vec<Vec<LinkGroup>>,
}

impl Found {
    fn job(&mut self, kind: ProblemKind, message: impl Into<String>) {
        self.links.push(Vec::new());
        self.problems.push(Problem {
            kind,
            clips: Vec::new(),
            media: None,
            at: None,
            name: String::new(),
            message: message.into(),
        });
    }

    /// Adds a problem of `clip`. The same one in another clip joins it: a missing file once
    /// for all its clips, a missing LUT once for every clip that uses it, a stack once for all
    /// its layers.
    fn clip(&mut self, kind: ProblemKind, clip: &Subject, at: Time, message: impl Into<String>) {
        let message = message.into();
        let known = self.problems.iter().position(|p| {
            p.kind == kind
                && p.message == message
                && (p.media == clip.media
                    || matches!(kind, ProblemKind::Lut | ProblemKind::Stacked))
        });
        let Some(i) = known else {
            self.links.push(clip.link.into_iter().collect());
            self.problems.push(Problem {
                kind,
                clips: vec![clip.id],
                media: clip.media,
                at: Some(at),
                name: clip.name.clone(),
                message,
            });
            return;
        };
        let (problem, links) = (&mut self.problems[i], &mut self.links[i]);
        problem.at = problem.at.map(|known| known.min(at));
        let linked = clip.link.is_some_and(|l| links.contains(&l));
        if !linked && !problem.clips.contains(&clip.id) {
            problem.clips.push(clip.id);
            links.extend(clip.link);
        }
    }

    /// What was found: the job's own problems, then the timeline's in order.
    fn sorted(mut self) -> Vec<Problem> {
        self.problems.sort_by_key(|p| p.at);
        self.problems
    }
}

/// A clip in messages.
struct Subject {
    id: ClipId,
    link: Option<LinkGroup>,
    media: Option<MediaId>,
    name: String,
}

impl Subject {
    fn new(clip: &Clip, resolver: &dyn SourceResolver) -> Subject {
        let media = clip.generator.is_none().then_some(clip.media);
        Subject {
            id: clip.id,
            link: clip.link,
            media,
            name: clip_name(clip, resolver),
        }
    }
}

/// What people call `clip`: its file's name, or what it draws.
pub(crate) fn clip_name(clip: &Clip, resolver: &dyn SourceResolver) -> String {
    match &clip.generator {
        Some(g) if g.is_title() => "The title".into(),
        Some(_) => "The color".into(),
        None => resolver
            .name(clip.media)
            .unwrap_or_else(|| clip.media.to_string()),
    }
}

/// Checks `job` without writing, encoding or decoding anything: every problem that would stop
/// it or make the file differ from the timeline. Reads LUTs and the headers of the originals
/// used, so run it off the UI thread. Fails only when cancelled.
///
/// [`crate::export`] does the same first and refuses the job if anything is wrong.
pub fn preflight(
    job: &ExportJob,
    ctx: &ExportContext,
    cancel: &CancelToken,
) -> Result<Preflight, ExportError> {
    let (first, frames) = job.frames();
    let spec = job.writer_spec();
    let mut found = Found::default();
    if frames == 0 {
        found.job(
            ProblemKind::EmptyRange,
            "nothing to export: the range holds no frames",
        );
    }
    check_output(job, ctx, &mut found);

    let probe = ctx
        .providers
        .probe_encoder(&spec.video, &ctx.encode_preferences());
    let encoder = probe.chosen().cloned();
    if encoder.is_none() {
        found.job(ProblemKind::Encoder, probe.unavailable_reason());
    }

    let estimated_bytes = estimated_bytes(&spec, job.duration());
    let folder = existing_folder(&job.output);
    let largest = folder
        .as_deref()
        .and_then(|dir| (ctx.files.largest_file)(dir).ok().flatten());
    let free_bytes = folder.and_then(|dir| (ctx.files.free_space)(&dir).ok());
    if let Some(free) = free_bytes
        && free < estimated_bytes
    {
        found.job(
            ProblemKind::DiskSpace,
            format!(
                "not enough space on the disk: the file needs about {}, {} is free",
                size(estimated_bytes),
                size(free)
            ),
        );
    }
    if let Some(largest) = largest
        && largest < estimated_bytes
    {
        found.job(
            ProblemKind::FileSize,
            format!(
                "too large for the disk: the file needs about {}, and files there can have at \
                 most {}. Export to a disk that isn't FAT32",
                size(estimated_bytes),
                size(largest)
            ),
        );
    }

    let ready = Timeline {
        job,
        ctx,
        cancel,
        found: &mut found,
        by_id: clips_by_id(&job.sequence),
        clips: HashMap::new(),
    }
    .check(first, frames as i64)?;
    Ok(Preflight {
        problems: found.sorted(),
        frames,
        duration: job.duration(),
        estimated_bytes,
        free_bytes,
        encoder,
        ready,
    })
}

/// Checks that the output can be made where it should go, and replaces nothing it may not.
fn check_output(job: &ExportJob, ctx: &ExportContext, found: &mut Found) {
    let output = &job.output;
    // Publishing replaces the output when overwriting is allowed: it may not be any file of
    // the project (checked again right before publishing). The temporary file is always a
    // new file.
    if protected_at(output, &protected_files(job, ctx), &ctx.files).is_some() {
        found.job(
            ProblemKind::OverwritesSource,
            format!(
                "{} is a file of this project and can't be replaced",
                output.display()
            ),
        );
    } else if output.is_dir() {
        found.job(
            ProblemKind::OutputFolder,
            format!("{}: a folder is in the way", output.display()),
        );
    } else if output.exists() && !job.overwrite && !job.or_next_name {
        found.job(
            ProblemKind::OutputExists,
            format!("{} already exists", output.display()),
        );
    }
    if output.file_name().is_none() {
        found.job(ProblemKind::OutputFolder, "the output has no file name");
    } else if let Some(at) = nearest_existing(output)
        && !at.is_dir()
    {
        found.job(
            ProblemKind::OutputFolder,
            format!(
                "the folder can't be created: {} is a file, not a folder",
                at.display()
            ),
        );
    }
}

/// The nearest parent of `output` that exists.
fn nearest_existing(output: &Path) -> Option<PathBuf> {
    output.ancestors().skip(1).find_map(|p| {
        // A relative path ends in the current folder.
        let p = if p.as_os_str().is_empty() {
            Path::new(".")
        } else {
            p
        };
        p.exists().then(|| p.to_path_buf())
    })
}

/// The folder `output` goes to, or the nearest existing one above it (on the same volume).
fn existing_folder(output: &Path) -> Option<PathBuf> {
    nearest_existing(output).filter(|p| p.is_dir())
}

/// About how large a file of `duration` in `spec` gets: what its rates allow, plus a little for
/// the container.
pub fn estimated_bytes(spec: &WriterSpec, duration: Time) -> u64 {
    let v = &spec.video;
    let video_bps = match v.rate {
        RateControl::Vbr { average_bps, .. } => average_bps as f64,
        RateControl::CodecDefined => {
            // Bits per pixel of ProRes 422's published target rates: 707, 471, 328 and
            // 145 Mbit/s for 3840x2160 at 24 fps.
            let bits = match v.codec {
                VideoCodec::ProRes(ProResProfile::Hq) => 3.55,
                VideoCodec::ProRes(ProResProfile::Standard) => 2.37,
                VideoCodec::ProRes(ProResProfile::Lt) => 1.65,
                VideoCodec::ProRes(ProResProfile::Proxy) => 0.73,
                _ => 1.0,
            };
            bits * f64::from(v.width) * f64::from(v.height) * v.frame_rate.as_rational().to_f64()
        }
    };
    let audio_bps = spec.audio.as_ref().map_or(0.0, |a| a.bitrate as f64);
    let bytes = (video_bps + audio_bps) / 8.0 * duration.as_secs_f64();
    // The cast saturates, and a negative or absurd length gives no size.
    (bytes * 1.02) as u64
}

/// `bytes` for people: `1.4 GB`, `320 MB`.
fn size(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else {
        format!("{:.0} MB", (b / 1e6).ceil())
    }
}

/// Why something of an original can't be used.
type Refused = (ProblemKind, String);

/// What the range uses of one media, and where it is.
struct Used {
    media: MediaId,
    shown: bool,
    heard: bool,
    picture: Option<ResolvedSource>,
    sound: Option<AudioSource>,
    /// Why its colors would be wrong, if they would.
    color: Option<String>,
}

/// What checking one original gave: nothing for what isn't used or can't be.
#[derive(Default)]
struct Facts {
    picture: Option<Picture>,
    sound: Option<Sound>,
}

struct Picture {
    source: ResolvedSource,
    setup: PlaneSetup,
    /// Where its pictures start and end, where known.
    span: Option<Span>,
    /// Where the file ends, if it was cut off before the last picture it says it has.
    cut_off: Option<Time>,
}

struct Sound {
    source: AudioSource,
    /// Where the file starts and ends, sound and picture, in media time, where known. Sound
    /// that starts later or ends earlier than the picture was recorded so, and is silent
    /// there in the preview too; time outside the file was never recorded.
    span: Option<(Time, Time)>,
    /// Whether the file was cut off before the end of the sound it says it has.
    cut_off: bool,
}

/// The walk over the range.
struct Timeline<'a> {
    job: &'a ExportJob,
    ctx: &'a ExportContext,
    cancel: &'a CancelToken,
    found: &'a mut Found,
    /// Every clip of the sequence, which only finds one by walking all of them.
    by_id: HashMap<ClipId, &'a Clip>,
    /// Clips met so far, for messages.
    clips: HashMap<ClipId, Subject>,
}

/// Whether `clip` can show at all: one set to be fully transparent never does, whatever is
/// wrong with it.
fn shows(clip: &Clip) -> bool {
    clip.opacity().value > 0.0
}

fn clips_by_id(seq: &Sequence) -> HashMap<ClipId, &Clip> {
    let clips = seq.tracks().flat_map(|t| t.clips());
    clips.map(|c| (c.id, c)).collect()
}

impl<'a> Timeline<'a> {
    fn check(mut self, first: i64, frames: i64) -> Result<Ready, ExportError> {
        let seq = Arc::clone(&self.job.sequence);
        let program = Arc::new(Program::compile(Arc::clone(&seq), None));
        let rate = seq.frame_rate();
        let range = first..first + frames;
        let mut ready = Ready {
            program: Arc::clone(&program),
            first,
            sources: Sources::new(Resolve::Original),
            luts: LutCache::default(),
            peak_runs: 0,
            usual_runs: 1,
            shown: Vec::new(),
            heard: Vec::new(),
            spans: HashMap::new(),
        };

        // What the range uses, in timeline order.
        let mut order: Vec<MediaId> = Vec::new();
        let mut met: Vec<(ClipId, Time)> = Vec::new();
        let mut known = HashSet::new();
        let mut transitions = HashSet::new();
        let mut eval = Evaluator::new(&program);
        let mut slot = program.slot();
        let mut layers = Vec::new();
        let (mut requests, mut busy, mut stacked) = (0usize, 0usize, false);
        for i in range.clone() {
            self.go_on(i)?;
            let t = rate.time_of_frame(i);
            // Everything the frame reaches, also what turns out to have no weight in it: a
            // hidden problem in a transition shows a frame later.
            seq.composite_into(t, &mut layers);
            for layer in &layers {
                if let LayerContent::Transition(tr) = &layer.content
                    && transitions.insert(tr.transition)
                    && let TransitionKind::Other(name) = tr.kind
                {
                    self.transition(tr.outgoing.clip, name, t);
                }
                for c in layer.clips() {
                    let Some(clip) = self.meet(c.clip) else {
                        continue;
                    };
                    if !known.insert(clip.id) || !shows(clip) {
                        continue;
                    }
                    met.push((clip.id, t));
                    if clip.generator.is_none() && !order.contains(&clip.media) {
                        order.push(clip.media);
                        ready.shown.push((clip.media, clip.id, t));
                    }
                }
            }
            eval.evaluate_into(i, 0, &mut slot);
            let runs: HashSet<_> = slot.requests.iter().map(|r| r.run).collect();
            ready.peak_runs = ready.peak_runs.max(runs.len() as u16);
            requests += runs.len();
            busy += usize::from(!runs.is_empty());
            // Once for each stretch of such frames, at its first.
            let before = std::mem::replace(&mut stacked, runs.len() > MAX_STACKED);
            if stacked && !before {
                let message = format!(
                    "more than {MAX_STACKED} videos show through each other at once; export some \
                     of them as one video first and use that instead"
                );
                for r in &slot.requests {
                    self.clip(ProblemKind::Stacked, r.clip, t, message.clone());
                }
            }
        }
        ready.usual_runs = ((requests + busy / 2) / busy.max(1)).clamp(1, 64) as u16;

        let span = rate.time_of_frame(range.start)..rate.time_of_frame(range.end);
        let audio = self.job.writer_spec().audio.map(|a| a.format);
        let parts = match audio {
            Some(_) => seq.audio_parts(span.clone()),
            None => Vec::new(),
        };
        for part in &parts {
            if !order.contains(&part.media) {
                order.push(part.media);
            }
        }

        let facts = self.originals(&order, &met, &parts, &mut ready)?;
        for (&media, f) in &facts {
            if let Some(span) = f.picture.as_ref().and_then(|p| p.span) {
                ready.spans.insert(media, span);
            }
        }

        let mut luts = HashMap::new();
        for &(id, at) in &met {
            let Some(clip) = self.meet(id) else {
                continue;
            };
            self.effects(clip, true, at);
            match &clip.generator {
                Some(g) => self.generator(clip, g, at),
                None => {
                    let picture = facts.get(&clip.media).and_then(|f| f.picture.as_ref());
                    self.look(clip, picture, at, &mut luts, &ready.luts);
                }
            }
        }

        // Every picture shown, handles included, against what its original holds.
        let mut uncovered = HashSet::new();
        for i in range {
            self.go_on(i)?;
            let t = rate.time_of_frame(i);
            seq.composite_into(t, &mut layers);
            for c in layers.iter().flat_map(|l| l.clips()) {
                let ClipSource::Media(media) = c.source else {
                    continue;
                };
                if !self.by_id.get(&c.clip).is_some_and(|c| shows(c)) {
                    continue;
                }
                let picture = facts.get(&media).and_then(|f| f.picture.as_ref());
                let Some((p, span)) = picture.and_then(|p| Some((p, p.span?))) else {
                    continue;
                };
                let wanted = p.source.start + c.source_time;
                if let Some(gap) = span.gap(wanted)
                    && uncovered.insert(c.clip)
                {
                    let message = match p.cut_off {
                        Some(end) => incomplete("a picture at", wanted, end),
                        None => format!(
                            "no picture for its source time {:.3} s: {gap}",
                            wanted.as_secs_f64()
                        ),
                    };
                    self.clip(ProblemKind::Coverage, c.clip, t, message);
                }
            }
        }

        let mut tracks = HashSet::new();
        let mut streams = HashSet::new();
        for part in &parts {
            let Some(clip) = self.meet(part.clip) else {
                continue;
            };
            self.effects(clip, false, part.timeline.start);
            if let Some(s) = facts.get(&part.media).and_then(|f| f.sound.as_ref())
                && let Some(format) = audio
            {
                self.sound(clip, s, part, format.sample_rate);
                let source = &s.source;
                if streams.insert((&source.path, source.stream)) {
                    let at = part.timeline.start;
                    ready.heard.push((source.clone(), part.clip, at));
                }
            }
            tracks.insert(part.track);
        }
        for track in seq.tracks().filter(|t| tracks.contains(&t.id())) {
            for tr in track.transitions() {
                if let TransitionKind::Other(name) = &tr.kind
                    && let Some(heard) = track.transition_span(tr)
                    && heard.start < span.end
                    && heard.end > span.start
                {
                    self.transition(tr.from, name, heard.start.max(span.start));
                }
            }
        }

        Ok(ready)
    }

    /// Fails once cancelled, asked now and then.
    fn go_on(&self, i: i64) -> Result<(), ExportError> {
        if i % 256 == 0 && self.cancel.is_cancelled() {
            return Err(ExportError::Cancelled);
        }
        Ok(())
    }

    /// Clip `id` of the timeline, known by name from now on.
    fn meet(&mut self, id: ClipId) -> Option<&'a Clip> {
        let clip = *self.by_id.get(&id)?;
        let resolver = &*self.ctx.resolver;
        self.clips
            .entry(id)
            .or_insert_with(|| Subject::new(clip, resolver));
        Some(clip)
    }

    fn clip(&mut self, kind: ProblemKind, id: ClipId, at: Time, message: impl Into<String>) {
        if let Some(subject) = self.clips.get(&id) {
            self.found.clip(kind, subject, at, message);
        }
    }

    fn transition(&mut self, from: ClipId, name: &str, at: Time) {
        self.meet(from);
        let message = format!("this version can't draw its \"{name}\" transition");
        self.clip(ProblemKind::Transition, from, at, message);
    }

    /// Resolves every media of the range once and reads the files' headers, a few at a time.
    /// Reports what is offline, unreadable, lacks a stream or can't be drawn, at the first clip
    /// that needs it; the rest is returned.
    fn originals(
        &mut self,
        order: &[MediaId],
        met: &[(ClipId, Time)],
        parts: &[AudioPart],
        ready: &mut Ready,
    ) -> Result<HashMap<MediaId, Facts>, ExportError> {
        let resolver = &*self.ctx.resolver;
        let sources = &mut ready.sources;
        // The clips that show and that sound each media.
        type Uses = HashMap<MediaId, Vec<(ClipId, Time)>>;
        let (mut shows, mut sounds) = (Uses::new(), Uses::new());
        for &(id, at) in met {
            if let Some(clip) = self.by_id.get(&id).filter(|c| c.generator.is_none()) {
                shows.entry(clip.media).or_default().push((id, at));
            }
        }
        for p in parts {
            let at = p.timeline.start;
            sounds.entry(p.media).or_default().push((p.clip, at));
        }
        let used: Vec<Used> = order
            .iter()
            .map(|&media| Used {
                media,
                shown: shows.contains_key(&media),
                heard: sounds.contains_key(&media),
                picture: sources.resolve(media, resolver).map(|e| e.resolved.clone()),
                sound: resolver.audio(media, true),
                color: resolver.unsupported_color(media),
            })
            .collect();
        let results = in_parallel(&used, self.cancel, |u| read_facts(self.ctx, u));
        if self.cancel.is_cancelled() {
            return Err(ExportError::Cancelled);
        }
        let mut facts = HashMap::new();
        for (u, result) in used.iter().zip(results) {
            let Some((picture, sound)) = result else {
                continue;
            };
            let clips_of = |uses: &Uses| uses.get(&u.media).cloned().unwrap_or_default();
            let (shows, sounds) = (clips_of(&shows), clips_of(&sounds));
            let mut problem = |clips: &[(ClipId, Time)], (kind, message): Refused| {
                for &(id, at) in clips {
                    self.meet(id);
                    self.clip(kind, id, at, message.clone());
                }
            };
            if u.shown
                && let Some(why) = &u.color
            {
                let message = format!("its colors would be wrong: {why}. Choose an input profile");
                problem(&shows, (ProblemKind::Color, message));
            }
            let mut f = Facts::default();
            match picture {
                Some(Ok(p)) => f.picture = Some(p),
                // Not offline: a resolver may have no source for colors it can't set up.
                Some(Err(_)) if u.picture.is_none() && u.color.is_some() => {}
                Some(Err(refused)) => problem(&shows, refused),
                None => {}
            }
            match sound {
                Some(Ok(s)) => f.sound = Some(s),
                Some(Err(refused)) => problem(&sounds, refused),
                None => {}
            }
            facts.insert(u.media, f);
        }
        Ok(facts)
    }

    /// Every effect of `clip` is one this version applies, once, with valid settings.
    fn effects(&mut self, clip: &Clip, picture: bool, at: Time) {
        let mut kinds: Vec<&str> = Vec::new();
        for op in &clip.operations {
            let kind = op.kind.as_str();
            let (known, label) = match kind {
                GRADE_KIND if picture && clip.generator.is_none() => (true, "grade"),
                Opacity::KIND if picture => (true, "opacity"),
                Gain::KIND if !picture => (true, "volume"),
                GRADE_KIND => (false, "grade"),
                Opacity::KIND => (false, "opacity"),
                Gain::KIND => (false, "volume"),
                other => (false, other),
            };
            let supported = match kind {
                GRADE_KIND => GRADE_VERSION,
                Opacity::KIND => Opacity::VERSION,
                _ => Gain::VERSION,
            };
            let message = if !known {
                format!("this version can't apply its \"{label}\" effect")
            } else if op.version != supported {
                format!(
                    "its {label} was made by another version of Framecut (format {}, this one \
                     reads {supported})",
                    op.version
                )
            } else if kinds.contains(&kind) {
                format!("it has more than one {label}")
            } else {
                let valid = match kind {
                    GRADE_KIND => serde_json::from_value::<GradeParams>(op.params.clone()).is_ok(),
                    Opacity::KIND => Opacity::from_operation(op).is_some(),
                    _ => Gain::from_operation(op).is_some(),
                };
                kinds.push(kind);
                if valid {
                    continue;
                }
                format!("its {label} can't be read")
            };
            self.clip(ProblemKind::Effect, clip.id, at, message);
        }
    }

    /// A title or solid color this version draws as saved.
    fn generator(&mut self, clip: &Clip, g: &Generator, at: Time) {
        let message = if g.is_title() {
            if g.version > fc_titles::FORMAT_VERSION {
                "it was made by a newer version of Framecut".into()
            } else {
                match TitleSpec::from_value(g.params.clone()) {
                    // Drawn as a centered title in the preview.
                    Ok(TitleSpec {
                        template: Template::Unknown(name),
                        ..
                    }) => format!("this version can't draw its \"{name}\" style"),
                    Ok(_) => return,
                    Err(e) => format!("it can't be read: {e}"),
                }
            }
        } else if g.solid_rgb().is_some() {
            return;
        } else {
            format!("this version can't draw \"{}\"", g.kind)
        };
        self.clip(ProblemKind::Generator, clip.id, at, message);
    }

    /// The clip's LUT loads and its grade can be drawn with its original's colors. Loaded LUTs
    /// go to `pinned`; `read` remembers what reading each file gave.
    fn look(
        &mut self,
        clip: &Clip,
        picture: Option<&Picture>,
        at: Time,
        read: &mut HashMap<PathBuf, Option<String>>,
        pinned: &LutCache,
    ) {
        let grade = GradeParams::from_operations(&clip.operations);
        if let Some(g) = &grade
            && let Some(path) = &g.lut
            && g.lut_strength > 0.0
        {
            let problem = read
                .entry(path.clone())
                .or_insert_with(|| match load_lut(path) {
                    Ok(lut) => {
                        pinned.insert(path.clone(), Arc::new(lut));
                        None
                    }
                    Err(e) => Some(e),
                })
                .clone();
            let problem = problem.or_else(|| {
                g.lut_input().is_none().then(|| {
                    format!(
                        "this version can't apply a LUT to \"{}\" pictures",
                        g.lut_input
                    )
                })
            });
            if let Some(message) = problem {
                self.clip(ProblemKind::Lut, clip.id, at, message);
                return;
            }
        }
        if let Some(p) = picture {
            // The same parameters the renderer builds: a source curve or a grade it can't
            // draw fails here instead of in the middle of the film.
            let settings = grade.map(|g| pinned.settings(&g)).unwrap_or_default();
            let size = (16, 16);
            let whole = Rect {
                x: 0,
                y: 0,
                width: size.0,
                height: size.1,
            };
            let uv = place(whole, size, 0, (1, 1), size).uv;
            let chroma = p.setup.plane_size(1, size.0, size.1);
            let drawn = source_params(&p.setup, &p.source.color, &settings, uv, chroma);
            if let Err(e) = drawn {
                self.clip(ProblemKind::Color, clip.id, at, e.to_string());
            }
        }
    }

    /// The clip's original goes on for as long as the clip is heard, slow enough to be heard in a
    /// film at `rate` samples per second.
    fn sound(&mut self, clip: &Clip, sound: &Sound, part: &AudioPart, rate: u32) {
        let at = part.timeline.start;
        if too_fast_to_hear(&sound.source, part.speed, rate) {
            let message = format!(
                "at {:.0} times its speed its sound is too fast to be heard; delete the sound or \
                 mute its track",
                part.speed.to_f64()
            );
            self.clip(ProblemKind::Sound, clip.id, at, message);
            return;
        }
        let Some((start, end)) = sound.span else {
            return;
        };
        let slack = sound_slack();
        let from = sound.source.start + part.source.start;
        let to = sound.source.start + part.source.end;
        let message = if from + slack < start {
            format!("its original starts at {}", secs(start))
        } else if to > end + slack && sound.cut_off {
            incomplete("sound up to", to, end)
        } else if to > end + slack {
            format!(
                "the clip needs sound up to {}, but its original ends at {}",
                secs(to),
                secs(end)
            )
        } else {
            return;
        };
        self.clip(ProblemKind::Sound, clip.id, at, message);
    }
}

fn secs(t: Time) -> String {
    format!("{:.3} s", t.as_secs_f64())
}

/// Why a file that was cut off at `end` can't give the `what` the clip needs.
fn incomplete(what: &str, needed: Time, end: Time) -> String {
    format!(
        "the clip needs {what} {}, but its original is incomplete: the file ends at {}. Copy it \
         from the camera or disk again",
        secs(needed),
        secs(end)
    )
}

type Read<T> = Option<Result<T, Refused>>;

/// Reads the headers of one original, and says of what the range uses of it, picture and
/// sound, what it is or why it can't be used.
fn read_facts(ctx: &ExportContext, used: &Used) -> (Read<Picture>, Read<Sound>) {
    let describe = |path: &Path| {
        if !path.exists() {
            return Err(offline());
        }
        ctx.providers.probe(path).map_err(unreadable)
    };
    let (picture, sound) = (used.picture.as_ref(), used.sound.as_ref());
    let first = picture.map(|p| describe(&p.path));
    let second = match (picture, sound) {
        (Some(p), Some(s)) if p.path == s.path => first.clone(),
        _ => sound.map(|s| describe(&s.path)),
    };
    // A resolver has no source for files without a picture, or without sound, nor for colors
    // it can't set up. Those are there all the same.
    let there = matches!(first, Some(Ok(_))) || matches!(second, Some(Ok(_)));
    let lacks = |refused: Refused| match there || used.color.is_some() {
        true => refused,
        false => offline(),
    };
    let cut_off = |d: &SourceDescription| d.audio().is_none() && d.has_lost_sound();
    let sound_lost = matches!(&first, Some(Ok(d)) if cut_off(d));
    let shown = used.shown.then(|| match picture.zip(first.clone()) {
        Some((source, desc)) => read_picture(ctx, source, &desc?),
        None => Err(lacks(no_pictures())),
    });
    let heard = used.heard.then(|| match sound.zip(second) {
        Some((source, desc)) => read_sound(source, &desc?),
        None if sound_lost => Err(lost_sound()),
        None => Err(lacks(no_sound())),
    });
    (shown, heard)
}

fn offline() -> Refused {
    let message = "the original can't be found; relink it";
    (ProblemKind::Offline, message.into())
}

fn unreadable(e: MediaError) -> Refused {
    let message = format!("the original can't be read: {e}");
    (ProblemKind::Source, message)
}

fn no_pictures() -> Refused {
    let message = "its original has no pictures";
    (ProblemKind::Source, message.into())
}

/// The file was cut off before any of its sound.
fn lost_sound() -> Refused {
    let message = "its original is incomplete: its sound is missing. Copy it from the camera or \
                   disk again, or delete the clip or mute its track";
    (ProblemKind::Sound, message.into())
}

fn no_sound() -> Refused {
    let message = "its original has no sound; delete the clip or mute its track";
    (ProblemKind::Sound, message.into())
}

/// Where a stream starts and ends, if the file says how long it is.
fn span(s: &StreamDescription) -> Option<(Time, Time)> {
    let start = s.start.unwrap_or(Time::ZERO);
    s.duration.map(|d| (start, start + d))
}

fn read_picture(
    ctx: &ExportContext,
    source: &ResolvedSource,
    desc: &SourceDescription,
) -> Result<Picture, Refused> {
    let stream = desc.streams.iter().find(|s| s.index == source.stream);
    let Some((s, StreamKind::Video(video))) = stream.map(|s| (s, &s.kind)) else {
        return Err(no_pictures());
    };
    let Some(setup) = PlaneSetup::for_layout(&video.pixel) else {
        let message = format!("this version can't draw {} pictures", video.pixel.format);
        return Err((ProblemKind::Source, message));
    };
    let nominal = video
        .average_rate
        .or(video.nominal_rate)
        .map(|r| r.frame_duration());
    let declared = span(s).filter(|_| s.cut_off.is_none());
    let whole = |first, last, len| Span {
        first,
        last,
        len,
        declared: declared.map(|(_, end)| end),
    };
    let span = match ctx.providers.stream_times(&source.path, source.stream) {
        // What is left of the file was found in its index: near the end it says it has, there is
        // nothing to read.
        _ if s.cut_off.is_some() => s.cut_off.zip(nominal).map(|(end, len)| {
            let start = s.start.unwrap_or(Time::ZERO);
            whole(start, end - len, len)
        }),
        Ok(t) => t
            .last_length(nominal)
            .map(|len| whole(t.first, t.last, len)),
        // Not every provider reads packet times: what the file says it holds.
        Err(MediaError::Unsupported(_)) => match (declared, nominal) {
            (Some((start, end)), Some(len)) if end - len >= start => {
                Some(whole(start, end - len, len))
            }
            _ => None,
        },
        Err(e) => return Err(unreadable(e)),
    };
    Ok(Picture {
        source: source.clone(),
        setup,
        span,
        cut_off: s.cut_off,
    })
}

fn read_sound(source: &AudioSource, desc: &SourceDescription) -> Result<Sound, Refused> {
    let stream = desc.streams.iter().find(|s| s.index == source.stream);
    match stream {
        Some(s) if matches!(s.kind, StreamKind::Audio(_)) => Ok(Sound {
            source: source.clone(),
            cut_off: s.cut_off.is_some(),
            span: span(s).map(|sound| {
                if let Some(end) = s.cut_off {
                    return (sound.0, end);
                }
                let played = |s: &&StreamDescription| {
                    matches!(s.kind, StreamKind::Audio(_) | StreamKind::Video(_))
                };
                let spans = desc.streams.iter().filter(played).filter_map(span);
                spans.fold(sound, |(a, b), (c, d)| (a.min(c), b.max(d)))
            }),
        }),
        _ => Err(no_sound()),
    }
}

/// Loads a LUT the renderer can use, or says why not.
fn load_lut(path: &Path) -> Result<fc_color::Lut3d, String> {
    let name = path.display();
    match CubeLut::load(path) {
        Ok(CubeLut::ThreeD(lut)) => Ok(lut),
        Ok(CubeLut::OneD(_)) => Err(format!(
            "the LUT {name} is one-dimensional; only 3D LUTs can be used"
        )),
        Err(CubeError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            Err(format!("the LUT {name} can't be found"))
        }
        Err(CubeError::Io { source, .. }) => Err(format!("the LUT {name} can't be read: {source}")),
        Err(e) => Err(format!("the LUT {name} is damaged: {e}")),
    }
}

/// `f` of every item, on up to [`PROBES`] threads, in order. Items not reached before a cancel
/// have no answer.
pub(crate) fn in_parallel<T: Sync, R: Send>(
    items: &[T],
    cancel: &CancelToken,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<Option<R>> {
    let mut out: Vec<Option<R>> = items.iter().map(|_| None).collect();
    let work = std::sync::Mutex::new(items.iter().zip(out.iter_mut()));
    std::thread::scope(|s| {
        for _ in 0..PROBES.min(items.len()) {
            s.spawn(|| {
                while !cancel.is_cancelled() {
                    let next = work.lock().unwrap_or_else(|e| e.into_inner()).next();
                    let Some((item, answer)) = next else { return };
                    *answer = Some(f(item));
                }
            });
        }
    });
    out
}
