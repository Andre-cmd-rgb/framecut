//! The program: an immutable sequence compiled once per structural revision.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use fc_core::{ClipId, FrameRate, MediaId, Rational, Rounding, Time, TrackId};
use fc_timeline::{Clip, ClipSource, Generator, Sequence, Track, TrackKind};
use fc_titles::TitleSpec;

use super::{LookIx, ProgramId, RunId, Slot, TitleId};
use crate::grade::GradeParams;

/// Runs of one track, see [`RunId`].
#[derive(Debug, Clone, PartialEq)]
pub struct Run {
    pub id: RunId,
    pub track: TrackId,
    pub media: MediaId,
    pub speed: Rational,
}

/// A title appearance: the parsed spec and its cache key, computed once.
#[derive(Debug, Clone)]
pub struct TitleAsset {
    pub spec: Arc<TitleSpec>,
    /// [`TitleSpec::appearance_key`]: equal for titles that rasterize to the same image.
    pub appearance: Arc<str>,
}

/// What a clip draws, worked out once.
#[derive(Debug, Clone)]
pub(crate) enum ClipKind {
    File {
        run: u32,
        look: LookIx,
    },
    Title {
        title: TitleId,
        /// This clip's own spec and appearance (an interned [`TitleAsset`] may come from another
        /// clip that looks the same but fades differently).
        asset: TitleAsset,
        /// The spec whose fades apply: fades on an edge with a transition are off there, the
        /// transition fades instead.
        fades: Arc<TitleSpec>,
        /// Clip-local timing, extended by the handles a transition shows.
        start: Time,
        duration: Time,
    },
    Solid([f32; 3]),
    /// A generator this build doesn't draw, or a title it can't read.
    Nothing,
}

#[derive(Debug, Clone)]
pub(crate) struct LookAsset {
    pub grade: Option<GradeParams>,
    /// Interned revision of the parsed grade: the same across programs while the clip's
    /// operations stay the same.
    pub rev: u64,
}

pub(super) fn next_rev() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// An immutable sequence compiled for playback and export: runs, look slots, titles and
/// solids indexed by clip, built once per structural revision off the UI and present threads.
/// Share it in an `Arc`; each worker evaluates it with its own [`super::Evaluator`].
#[derive(Debug)]
pub struct Program {
    id: ProgramId,
    seq: Arc<Sequence>,
    rate: FrameRate,
    frames: i64,
    video_tracks: usize,
    clips: HashMap<ClipId, ClipKind>,
    /// Where each video clip sits: (index among video tracks, index in its track).
    positions: HashMap<ClipId, (usize, usize)>,
    runs: Vec<Run>,
    /// Also held by the title worker while it walks a whole-program request.
    pub(super) titles: Arc<Vec<TitleAsset>>,
    looks: Vec<LookAsset>,
    /// Clips the program can't draw as saved (a title from a newer version, say), for the
    /// status line. Preview leaves them out; export refuses them in its own preflight.
    problems: Vec<String>,
    /// The frames at which a clip or transition starts or ends, in order.
    edges: Vec<i64>,
}

impl Program {
    /// Compiles `seq`. Parsed grades and titles of clips unchanged since `previous` carry over.
    pub fn compile(seq: Arc<Sequence>, previous: Option<&Program>) -> Program {
        let rate = seq.frame_rate();
        let frames = seq.frames();
        let clips = seq.tracks_of(TrackKind::Video).map(|t| t.clips().len());
        let clips = clips.sum();
        let mut p = Program {
            id: ProgramId::next(),
            seq: Arc::clone(&seq),
            rate,
            frames,
            video_tracks: 0,
            clips: HashMap::with_capacity(clips),
            positions: HashMap::with_capacity(clips),
            runs: Vec::with_capacity(clips),
            titles: Arc::new(Vec::new()),
            looks: Vec::with_capacity(clips),
            problems: Vec::new(),
            edges: Vec::with_capacity(2 * clips),
        };
        let mut appearances: HashMap<Arc<str>, TitleId> = HashMap::new();
        for (ti, track) in seq.tracks_of(TrackKind::Video).enumerate() {
            p.video_tracks += 1;
            // The run the previous clip on this track belongs to, while it can continue.
            let mut open: Option<(u32, &Clip)> = None;
            for (ci, clip) in track.clips().iter().enumerate() {
                p.positions.insert(clip.id, (ti, ci));
                let kind = match clip.source() {
                    ClipSource::Media(media) => {
                        let run = match open {
                            Some((run, prev)) if continues(track, prev, clip) => run,
                            _ => {
                                p.runs.push(Run {
                                    id: RunId(clip.id.0),
                                    track: track.id(),
                                    media,
                                    speed: clip.speed,
                                });
                                (p.runs.len() - 1) as u32
                            }
                        };
                        open = Some((run, clip));
                        let look = p.look(clip, previous);
                        ClipKind::File { run, look }
                    }
                    ClipSource::Generator(g) => {
                        open = None;
                        p.generator(track, clip, g, previous, &mut appearances)
                    }
                };
                p.clips.insert(clip.id, kind);
                p.edge(clip.timeline_start);
                p.edge(clip.timeline_end());
            }
            for tr in track.transitions() {
                let Some(from) = p.clip(tr.from) else {
                    continue;
                };
                let span = tr.span(from.timeline_end());
                p.edge(span.start);
                p.edge(span.end);
            }
        }
        p.edges.sort_unstable();
        p.edges.dedup();
        p
    }

    /// The set of clips drawn changes at `time`: from the first frame at or after it.
    fn edge(&mut self, time: Time) {
        self.edges.push(self.rate.frame_at(time, Rounding::Up));
    }

    /// Whether frames `a` and `b` show the same clips.
    pub fn same_shots(&self, a: i64, b: i64) -> bool {
        let stretch = |index: i64| self.edges.partition_point(|&edge| edge <= index);
        a == b || stretch(a) == stretch(b)
    }

    /// Source time at the out point of a video clip.
    pub(crate) fn source_out(&self, clip: ClipId) -> Option<Time> {
        self.clip(clip).map(Clip::source_out)
    }

    fn look(&mut self, clip: &Clip, previous: Option<&Program>) -> LookIx {
        let kept = previous.and_then(|prev| {
            let ClipKind::File { look, .. } = prev.clips.get(&clip.id)? else {
                return None;
            };
            let old = prev.clip(clip.id)?;
            (old.operations == clip.operations).then(|| prev.looks[look.0 as usize].clone())
        });
        let asset = kept.unwrap_or_else(|| LookAsset {
            grade: GradeParams::from_operations(&clip.operations),
            rev: next_rev(),
        });
        self.looks.push(asset);
        LookIx((self.looks.len() - 1) as u32)
    }

    fn generator(
        &mut self,
        track: &Track,
        clip: &Clip,
        g: &Generator,
        previous: Option<&Program>,
        appearances: &mut HashMap<Arc<str>, TitleId>,
    ) -> ClipKind {
        if let Some([r, gr, b]) = g.solid_rgb() {
            return ClipKind::Solid([r as f32, gr as f32, b as f32]);
        }
        if !g.is_title() {
            return ClipKind::Nothing;
        }
        let asset = match self.title_asset(clip, g, previous) {
            Ok(asset) => asset,
            Err(e) => {
                self.problems
                    .push(format!("{}: the title can't be read: {e}", clip.id));
                return ClipKind::Nothing;
            }
        };
        let title = *appearances
            .entry(Arc::clone(&asset.appearance))
            .or_insert_with(|| {
                Arc::make_mut(&mut self.titles).push(asset.clone());
                TitleId((self.titles.len() - 1) as u32)
            });
        // Inside a transition the title shows in its handles, where its own clip-local time
        // would be outside the clip: timing extends by the handles, and the spec's fade on
        // that edge gives way to the transition's.
        let before = track.transition_to(clip.id).map(|tr| tr.around_cut().0);
        let after = track.transition_from(clip.id).map(|tr| tr.around_cut().1);
        let lead = before.unwrap_or(Time::ZERO);
        let tail = after.unwrap_or(Time::ZERO);
        let fades = if before.is_some() || after.is_some() {
            let mut spec = (*asset.spec).clone();
            if before.is_some() {
                spec.fade_in = Time::ZERO;
            }
            if after.is_some() {
                spec.fade_out = Time::ZERO;
            }
            Arc::new(spec)
        } else {
            Arc::clone(&asset.spec)
        };
        ClipKind::Title {
            title,
            asset,
            fades,
            start: clip.timeline_start - lead,
            duration: clip.duration + lead + tail,
        }
    }

    /// The title asset for `clip`: the previous program's when the generator is unchanged,
    /// otherwise parsed now.
    fn title_asset(
        &self,
        clip: &Clip,
        g: &Generator,
        previous: Option<&Program>,
    ) -> Result<TitleAsset, String> {
        if let Some(prev) = previous
            && let Some(ClipKind::Title { asset, .. }) = prev.clips.get(&clip.id)
            && prev
                .clip(clip.id)
                .and_then(|old| old.generator.as_ref())
                .is_some_and(|old| old == g)
        {
            return Ok(asset.clone());
        }
        if g.version > fc_titles::FORMAT_VERSION {
            return Err(format!(
                "format {} is newer than this build's {}",
                g.version,
                fc_titles::FORMAT_VERSION
            ));
        }
        let spec = TitleSpec::from_value(g.params.clone()).map_err(|e| e.to_string())?;
        let appearance = Arc::from(spec.appearance_key());
        Ok(TitleAsset {
            spec: Arc::new(spec),
            appearance,
        })
    }

    pub fn id(&self) -> ProgramId {
        self.id
    }

    /// The sequence it was compiled from.
    pub fn sequence(&self) -> &Sequence {
        &self.seq
    }

    pub fn sequence_arc(&self) -> &Arc<Sequence> {
        &self.seq
    }

    pub fn frame_rate(&self) -> FrameRate {
        self.rate
    }

    /// Frames from the start to the end of the last clip: valid indices are `0..frames()`.
    pub fn frames(&self) -> i64 {
        self.frames
    }

    /// Video tracks, hidden ones included.
    pub fn video_tracks(&self) -> usize {
        self.video_tracks
    }

    /// A slot sized for this program: one layer and two pictures per video track.
    pub fn slot(&self) -> Slot {
        Slot::with_tracks(self.video_tracks)
    }

    pub fn runs(&self) -> &[Run] {
        &self.runs
    }

    pub fn run(&self, id: RunId) -> Option<&Run> {
        self.runs.iter().find(|r| r.id == id)
    }

    /// The run a file clip decodes with.
    pub fn run_of(&self, clip: ClipId) -> Option<RunId> {
        match self.clips.get(&clip)? {
            ClipKind::File { run, .. } => Some(self.runs[*run as usize].id),
            _ => None,
        }
    }

    /// The look slot of a file clip.
    pub fn look_of(&self, clip: ClipId) -> Option<LookIx> {
        match self.clips.get(&clip)? {
            ClipKind::File { look, .. } => Some(*look),
            _ => None,
        }
    }

    pub fn titles(&self) -> &[TitleAsset] {
        &self.titles
    }

    pub fn title(&self, id: TitleId) -> Option<&TitleAsset> {
        self.titles.get(id.0 as usize)
    }

    /// Number of look slots: one per file clip.
    pub fn looks(&self) -> usize {
        self.looks.len()
    }

    /// The parsed grade of a look slot and its revision.
    pub fn grade(&self, look: LookIx) -> Option<(Option<&GradeParams>, u64)> {
        self.looks
            .get(look.0 as usize)
            .map(|l| (l.grade.as_ref(), l.rev))
    }

    /// The grades of every look slot that has one.
    pub(crate) fn grades(&self) -> impl Iterator<Item = &GradeParams> {
        self.looks.iter().filter_map(|l| l.grade.as_ref())
    }

    /// Clips the program leaves out because it can't read them.
    pub fn problems(&self) -> &[String] {
        &self.problems
    }

    pub(crate) fn clip_kind(&self, clip: ClipId) -> Option<&ClipKind> {
        self.clips.get(&clip)
    }

    pub(crate) fn run_at(&self, ix: u32) -> &Run {
        &self.runs[ix as usize]
    }

    /// A video clip, found by its position.
    fn clip(&self, id: ClipId) -> Option<&Clip> {
        let &(ti, ci) = self.positions.get(&id)?;
        self.seq
            .tracks_of(TrackKind::Video)
            .nth(ti)?
            .clips()
            .get(ci)
            .filter(|c| c.id == id)
    }
}

/// Whether `clip` continues `prev`'s source mapping: the same media and speed, back to back
/// on the timeline and in the source, with no transition between them (which would need both
/// at once).
fn continues(track: &Track, prev: &Clip, clip: &Clip) -> bool {
    prev.media == clip.media
        && prev.speed == clip.speed
        && prev.timeline_end() == clip.timeline_start
        && prev.source_out() == clip.source_in
        && track.transition_from(prev.id).is_none()
}
