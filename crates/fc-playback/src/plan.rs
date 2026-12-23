//! Frame plans: what one output frame composites, shared by playback and export
//! (`docs/design/compositing.md`, "Frame plan" and "Scheduling pictures").
//!
//! The pieces, in the order a frame passes through them:
//!
//! - [`Program`] compiles an immutable sequence once per structural revision: runs (one
//!   continuous source mapping each, see [`RunId`]), per-clip look slots, parsed titles and
//!   solid colors. Parsed operations and titles carry over from the previous program.
//! - [`Evaluator`] fills a reusable [`Slot`] for one frame index, top layer first. Both sides
//!   of a running transition form one [`Layer`]; a side that contributes nothing is
//!   [`Input::Inactive`]; evaluation stops at the first layer that covers the frame. It does
//!   no I/O and, once its buffers have grown, no allocation.
//! - [`Sources`] resolves each media once (preview or original), interns the result as a
//!   [`SourceId`] and sets every request's wanted presentation time.
//! - [`CursorPool`] decodes the slot's requests ([`decode_slot`]): one decoder session per run,
//!   live runs reserved before idle sessions are switched or evicted, all sessions and held
//!   surfaces within one ledger ([`fc_power::CompositionLimits`]). Decoded frames move into
//!   pooled [`FrameLease`]s, shared while a picture repeats. Speculative opens run on an opener
//!   thread ([`open_run`]) and come back tagged with program, epoch and run, so stale replies
//!   are rejected.
//! - [`Horizon`] scans frames as they enter the prewarm window and names, in deadline order,
//!   each run's source time at its first nonzero contribution (handles included) and the
//!   titles that come into view.
//! - [`TitlePrep`] rasterizes titles at the target size on its own thread;
//!   [`TitleBindings`] is the immutable snapshot a plan reads. [`LookTable`] holds each look
//!   slot's [`Appearance`].
//! - [`bind`] makes the [`FramePlan`] a backend draws; [`FramePlan::groups_into`] gives
//!   `fc_render`'s groups, bottom first, for [`fc_render::passes`].
//!
//! Only owned values and IDs cross threads: a [`Slot`] is `Send`, the evaluator borrows its
//! program on one thread.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use fc_core::{ClipId, MediaId, Rational, Time, TrackId};
use fc_media::VideoSessionInfo;
use fc_render::{Finish, PixelRect};
use fc_timeline::TransitionId;

mod cursors;
mod evaluator;
mod history;
mod horizon;
mod looks;
mod program;
mod sources;
mod titles;

pub use cursors::{
    Accepted, CursorPool, FrameLease, FramePool, OpenJob, OpenReply, OpenTicket, PoolStats,
    RunCursor, RunError, RunKey, decode_slot, open_run, wanted_frames,
};
pub(crate) use cursors::{Around, SlotReport, decode_slot_with};
pub use evaluator::Evaluator;
pub use horizon::{Horizon, Prewarm, TitleNeed};
pub use looks::{Appearance, LookTable, LutId};
pub use program::{Program, Run, TitleAsset};
pub use sources::{Resolve, SourceEntry, Sources};
pub use titles::{TitleBindings, TitleHolder, TitleKey, TitlePrep, TitleView};

/// One compiled [`Program`]. Never reused within a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct ProgramId(pub u64);

impl ProgramId {
    pub(crate) fn next() -> ProgramId {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        ProgramId(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

impl fmt::Display for ProgramId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "program#{}", self.0)
    }
}

/// A continuous source-time mapping on one track: a clip with its handles, or split pieces of
/// one shot that continue each other at the same speed with no transition between them. The
/// ID of its first clip, so it stays the same across edits that keep that clip (a split keeps
/// the left piece's ID). Each run decodes with its own session: two parts of one file at 2 s
/// and 17 s are two runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RunId(pub u64);

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "run#{}", self.0)
    }
}

/// A resolved source: file, stream, proxy choice and time mapping, interned by [`Sources`].
/// Invalidating the sources (relink, a replaced resolver) hands out new IDs, so sessions and
/// pictures keyed by old ones are never matched again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceId(pub u32);

/// A per-clip look slot in a [`Program`]: the clip's grade, applied to the source it resolves
/// to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LookIx(pub u32);

/// A title appearance in a [`Program`]: title clips that look the same share one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TitleId(pub u32);

/// A request (and its picture) in a [`Slot`]: index into [`Slot::requests`] and
/// [`Slot::pictures`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PicIx(pub u16);

/// How a layer goes over what is below it. Only premultiplied over for now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Blend {
    #[default]
    Over,
}

/// One output frame: its layers top first, the pictures they need and, once sealed, those
/// pictures. Reused frame after frame: [`Evaluator::evaluate_into`] clears and refills it, so
/// a warm slot allocates nothing.
#[derive(Debug, Clone)]
pub struct Slot {
    pub program: ProgramId,
    /// The cancellation epoch it was evaluated in: a seek, rate change or program switch makes
    /// older slots stale.
    pub epoch: u64,
    /// Frame index on the program's frame grid.
    pub index: i64,
    /// Start of the frame on the timeline.
    pub time: Time,
    /// Contributing layers, top first. The last one covers what is below when its
    /// [`Layer::opaque`] is set; otherwise black shows through.
    pub layers: Vec<Layer>,
    /// Distinct pictures the layers need, at most one per source and presentation time.
    pub requests: Vec<Request>,
    /// What decoding gave each request, by the same index.
    pub pictures: Vec<PictureState>,
    /// The first decode or resolution problem, for the trace and the status line.
    pub error: Option<String>,
}

impl Slot {
    /// An empty slot with room for one layer and two pictures per video track.
    pub fn with_tracks(video_tracks: usize) -> Slot {
        let tracks = video_tracks.max(1);
        Slot {
            program: ProgramId::default(),
            epoch: 0,
            index: 0,
            time: Time::ZERO,
            layers: Vec::with_capacity(tracks),
            requests: Vec::with_capacity(2 * tracks),
            pictures: Vec::with_capacity(2 * tracks),
            error: None,
        }
    }

    pub(crate) fn reset(&mut self, program: ProgramId, epoch: u64, index: i64, time: Time) {
        self.program = program;
        self.epoch = epoch;
        self.index = index;
        self.time = time;
        self.layers.clear();
        self.requests.clear();
        // Drops the previous frame's leases: the pool takes their frames back.
        self.pictures.clear();
        self.error = None;
    }

    /// Nothing contributes: the preview shows its gap, export opaque black.
    pub fn is_empty(&self) -> bool {
        self.layers.is_empty()
    }

    /// Every request has its final state: decoded, offline or failed.
    pub fn is_sealed(&self) -> bool {
        self.pictures
            .iter()
            .all(|p| !matches!(p, PictureState::Pending))
    }

    /// The titles it shows, one per side showing one.
    pub fn titles(&self) -> impl Iterator<Item = TitleId> + '_ {
        self.layers
            .iter()
            .flat_map(Layer::sides)
            .filter_map(|side| match side.input {
                Input::Title(id) => Some(id),
                _ => None,
            })
    }

    /// Every picture it has is the one that shows at its wanted time. Only such a frame counts
    /// as shown: playback goes on from it, and it is kept over an edit.
    pub fn is_exact(&self) -> bool {
        !self
            .pictures
            .iter()
            .any(|p| matches!(p, PictureState::Near(_)))
    }

    /// Takes over every picture `held` has that this slot still misses: the same source at the
    /// same wanted time is the same picture, whatever the edit in between did to the layers.
    /// Pictures that were only near their time stay behind.
    /// Call it after [`Sources::resolve_slot`]. Returns whether the slot is sealed now.
    pub fn adopt(&mut self, held: &Slot) -> bool {
        for (request, picture) in self.requests.iter().zip(&mut self.pictures) {
            if !matches!(picture, PictureState::Pending) {
                continue;
            }
            let found = held.requests.iter().zip(&held.pictures).find(|(r, p)| {
                r.source.is_some()
                    && r.source == request.source
                    && r.wanted_pts == request.wanted_pts
                    && matches!(p, PictureState::Ready(_))
            });
            if let Some((_, held)) = found {
                *picture = held.clone();
            }
        }
        self.is_sealed()
    }

    /// Lets go of its pictures, so their decoder surfaces can be reused.
    pub(crate) fn release(&mut self) {
        self.pictures.clear();
        self.requests.clear();
        self.layers.clear();
        self.error = None;
    }

    /// The decoded picture for `ix`, if it has one.
    pub fn picture(&self, ix: PicIx) -> Option<&Picture> {
        match self.pictures.get(usize::from(ix.0)) {
            Some(PictureState::Ready(p) | PictureState::Near(p)) => Some(p),
            _ => None,
        }
    }

    /// Whether there is anything to draw, taking titles as rasterized: false for a gap and
    /// for files that are all offline or failed.
    pub(crate) fn has_picture(&self) -> bool {
        self.shows(|_| true)
    }

    /// Whether anything is drawn, given which titles have an image.
    fn shows(&self, title: impl Fn(TitleId) -> bool) -> bool {
        self.layers.iter().any(|layer| {
            layer.mix.dip_weight() > 0.0
                || layer.sides().any(|side| match side.input {
                    Input::File { picture, .. } => self.picture(picture).is_some(),
                    Input::Title(id) => title(id),
                    Input::Solid(_) => true,
                    Input::Inactive => false,
                })
        })
    }

    /// Seals the slot without the pictures it still misses.
    pub(crate) fn fail_pending(&mut self, error: &str) {
        let pending = |p: &&mut PictureState| matches!(p, PictureState::Pending);
        for picture in self.pictures.iter_mut().filter(pending) {
            *picture = PictureState::Failed(Arc::from(error));
        }
        self.note_error(|| error.to_string());
    }

    /// Records the first problem only.
    pub(crate) fn note_error(&mut self, error: impl FnOnce() -> String) {
        if self.error.is_none() {
            self.error = Some(error());
        }
    }
}

/// One video track's contribution: a clip, or both clips of a running transition.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layer {
    pub track: TrackId,
    pub blend: Blend,
    /// The layer hides everything below: the timeline says it is opaque, or after pruning
    /// every side of positive weight is a full-opacity file or solid, or a dip shows its
    /// color alone. Evaluation stops after it.
    pub opaque: bool,
    /// The clip, or a transition's outgoing clip.
    pub a: Side,
    /// A transition's incoming clip.
    pub b: Option<Side>,
    pub mix: Mix,
}

impl Layer {
    pub fn sides(&self) -> impl Iterator<Item = &Side> {
        std::iter::once(&self.a).chain(self.b.as_ref())
    }

    pub(crate) fn sides_mut(&mut self) -> impl Iterator<Item = &mut Side> {
        std::iter::once(&mut self.a).chain(self.b.as_mut())
    }
}

/// One clip as drawn in a layer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Side {
    pub clip: ClipId,
    /// Exact source time, handles included (the generator's clock for a generator).
    pub source_time: Time,
    /// Source seconds per timeline second.
    pub speed: Rational,
    /// Effective opacity in 0..1: the clip's opacity with its fades, times a title's own fade.
    pub opacity: f32,
    pub input: Input,
}

/// What fills a side.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Input {
    /// A decoded file. `picture` indexes the slot's requests and pictures; `look` the look
    /// table.
    File {
        media: MediaId,
        run: RunId,
        /// Media time to show ([`SourceEntry::media_time`]). Equal to the source time until
        /// [`Sources::resolve_slot`] runs.
        wanted_pts: Time,
        picture: PicIx,
        look: LookIx,
    },
    /// A title, drawn from the [`TitleBindings`].
    Title(TitleId),
    /// An opaque color in the display-encoded Rec.709 signal.
    Solid([f32; 3]),
    /// Contributes nothing: zero weight or opacity, a generator this build doesn't draw, or a
    /// title it can't read.
    Inactive,
}

impl Input {
    pub fn is_active(&self) -> bool {
        !matches!(self, Input::Inactive)
    }
}

/// How a layer's sides combine.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mix {
    /// One clip: `L = A`.
    Single,
    /// A running transition, copied from the timeline: `weights` from
    /// `TransitionLayer::weights` (outgoing, incoming), and for a dip the rest of the weight
    /// goes to `dip_rgb`.
    Join {
        id: TransitionId,
        progress: Rational,
        turn: Rational,
        weights: [f32; 2],
        dip_rgb: Option<[f32; 3]>,
    },
}

impl Mix {
    /// Weights of side A and side B.
    pub fn weights(&self) -> [f32; 2] {
        match self {
            Mix::Single => [1.0, 0.0],
            Mix::Join { weights, .. } => *weights,
        }
    }

    /// The dip color's weight: what the two sides leave.
    pub fn dip_weight(&self) -> f32 {
        match self {
            Mix::Join {
                weights: [a, b],
                dip_rgb: Some(_),
                ..
            } => (1.0 - a - b).clamp(0.0, 1.0),
            _ => 0.0,
        }
    }
}

/// A picture a slot needs from a run.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Request {
    /// The run whose cursor decodes it. When two runs ask for the same picture, the incoming
    /// side's run, which continues after the transition.
    pub run: RunId,
    /// For errors: the clip asking.
    pub clip: ClipId,
    pub media: MediaId,
    pub source_time: Time,
    /// Set by [`Sources::resolve_slot`]; `None` until then and for offline media.
    pub source: Option<SourceId>,
    /// Media time wanted, once resolved ([`SourceEntry::media_time`]).
    pub wanted_pts: Time,
}

/// What decoding gave a request.
#[derive(Debug, Clone)]
pub enum PictureState {
    Pending,
    Ready(Picture),
    /// Another picture of the source, near the time wanted: a stand-in while the playhead is
    /// dragged faster than the source decodes. Drawn like the right one, and never taken for it.
    Near(Picture),
    /// The media resolves to no file.
    Offline,
    /// The run failed twice this epoch, or no session fit the ledger.
    Failed(Arc<str>),
}

/// Identity of a decoded picture: equal keys show equal pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PictureKey {
    pub source: SourceId,
    pub pts: Time,
    /// Tells apart frames with the same presentation time (broken streams).
    pub serial: u32,
}

/// A decoded picture held by a slot.
#[derive(Debug, Clone)]
pub struct Picture {
    pub key: PictureKey,
    /// Presentation time of the frame shown: the last at or before the wanted time.
    pub actual_pts: Time,
    pub frame: FrameLease,
    /// Clockwise display rotation of the source.
    pub rotation: u16,
    /// Sample aspect ratio, width:height.
    pub pixel_aspect: (u32, u32),
    /// How it was decoded, and why not on the GPU if it wasn't.
    pub decoded: Arc<VideoSessionInfo>,
}

/// What a frame is drawn into.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Target {
    /// Physical size in pixels. Titles are rasterized at this size and files fitted into it.
    pub width: u32,
    pub height: u32,
    /// Output encoding and dither depth.
    pub finish: Finish,
    /// Fills the canvas around a fitted file: black for export and offscreen, the viewer's
    /// background (through [`fc_render::matte_for`]) for preview.
    pub matte: [f32; 3],
    /// Bumped when the device changes: uploaded titles and imported views are per device.
    pub device: u64,
    /// Bumped when the surface is recreated (resize, quality step).
    pub surface: u64,
}

/// A sealed slot with everything needed to draw it. Binding only indexes prepared data.
#[derive(Debug, Clone, Copy)]
pub struct FramePlan<'a> {
    pub slot: &'a Slot,
    pub looks: &'a LookTable,
    pub titles: &'a TitleBindings,
    pub target: Target,
}

/// The plan for `slot` with the newest compatible looks and titles. Call it right before
/// submission.
pub fn bind<'a>(
    slot: &'a Slot,
    looks: &'a LookTable,
    titles: &'a TitleBindings,
    target: Target,
) -> FramePlan<'a> {
    FramePlan {
        slot,
        looks,
        titles,
        target,
    }
}

impl FramePlan<'_> {
    /// The look of a file side.
    pub fn appearance(&self, look: LookIx) -> Option<&Appearance> {
        if self.looks.program() != self.slot.program {
            return None;
        }
        self.looks.get(look)
    }

    fn title(&self, id: TitleId) -> Option<TitleView<'_>> {
        if self.titles.program() != self.slot.program
            || self.titles.size() != (self.target.width, self.target.height)
        {
            return None;
        }
        self.titles.get(id)
    }

    /// The decoded picture of a file side.
    pub fn picture(&self, side: &Side) -> Option<&Picture> {
        match side.input {
            Input::File { picture, .. } => self.slot.picture(picture),
            _ => None,
        }
    }

    /// Whether nothing is drawn: a gap, or only files without a picture (offline, failed) and
    /// titles without an image. The preview shows its background.
    pub fn is_gap(&self) -> bool {
        !self.slot.shows(|id| self.title(id).is_some())
    }

    /// The topmost picture of a file drawn, for the status line.
    pub fn top_picture(&self) -> Option<&Picture> {
        let sides = self.slot.layers.iter().flat_map(Layer::sides);
        sides.filter_map(|side| self.picture(side)).next()
    }

    /// `fc_render`'s groups for this frame, bottom first: files fitted into the target with
    /// [`fc_render::place`], titles as their crops, solids and dips as colors. A file without
    /// a picture (offline, failed) and a title not rasterized yet contribute nothing.
    /// `out` is cleared first; it allocates nothing once it has room for every layer.
    pub fn groups_into(&self, out: &mut Vec<fc_render::Group>) {
        out.clear();
        for layer in self.slot.layers.iter().rev() {
            let a = self.render_side(&layer.a);
            let b = layer
                .b
                .as_ref()
                .map_or(fc_render::Side::NOTHING, |s| self.render_side(s));
            out.push(match layer.mix {
                Mix::Single => fc_render::Group::single(a),
                Mix::Join {
                    weights,
                    dip_rgb: None,
                    ..
                } => fc_render::Group::dissolve(a, b, weights),
                Mix::Join {
                    weights,
                    dip_rgb: Some(rgb),
                    ..
                } => fc_render::Group::dip(a, b, weights, rgb),
            });
        }
    }

    fn render_side(&self, side: &Side) -> fc_render::Side {
        let input = match side.input {
            Input::File { picture, .. } => match self.slot.picture(picture) {
                Some(p) => {
                    let f = p.frame.frame();
                    let placed = fc_render::place(
                        f.visible,
                        (f.width, f.height),
                        p.rotation,
                        p.pixel_aspect,
                        (self.target.width, self.target.height),
                    );
                    fc_render::Input::File { fit: placed.fit }
                }
                None => fc_render::Input::Nothing,
            },
            Input::Title(id) => match self.title(id) {
                Some(view) => fc_render::Input::Title { crop: view.crop },
                None => fc_render::Input::Nothing,
            },
            Input::Solid(rgb) => fc_render::Input::Solid(rgb),
            Input::Inactive => fc_render::Input::Nothing,
        };
        fc_render::Side::new(input, side.opacity)
    }

    /// Whether this plan draws the same pixels as `other`, so presenting it again can be
    /// skipped (a 24 fps picture held at 60 fps, a paused redraw with nothing changed).
    /// Compares the target, and per layer the active inputs (picture keys, look revisions,
    /// title images and placement, solid and dip colors), effective opacities, weights and
    /// blend, floats by canonical bits. Timeline index, requested times and diagnostic IDs
    /// don't matter.
    pub fn same_composition(&self, other: &FramePlan<'_>) -> bool {
        let same_target = {
            let (a, b) = (self.target, other.target);
            a.width == b.width
                && a.height == b.height
                && a.finish == b.finish
                && a.device == b.device
                && a.surface == b.surface
                && floats_eq(&a.matte, &b.matte)
        };
        same_target
            && self.slot.layers.len() == other.slot.layers.len()
            && self
                .slot
                .layers
                .iter()
                .zip(&other.slot.layers)
                .all(|(x, y)| self.same_layer(x, other, y))
    }

    fn same_layer(&self, x: &Layer, other: &FramePlan<'_>, y: &Layer) -> bool {
        let mix = match (x.mix, y.mix) {
            (Mix::Single, Mix::Single) => true,
            (
                Mix::Join {
                    weights: wx,
                    dip_rgb: dx,
                    ..
                },
                Mix::Join {
                    weights: wy,
                    dip_rgb: dy,
                    ..
                },
            ) => {
                floats_eq(&wx, &wy)
                    && match (dx, dy) {
                        (None, None) => true,
                        (Some(a), Some(b)) => floats_eq(&a, &b),
                        _ => false,
                    }
            }
            _ => false,
        };
        let sides = match (&x.b, &y.b) {
            (None, None) => self.same_side(&x.a, other, &y.a),
            (Some(xb), Some(yb)) => {
                self.same_side(&x.a, other, &y.a) && self.same_side(xb, other, yb)
            }
            _ => false,
        };
        mix && sides && x.blend == y.blend
    }

    fn same_side(&self, x: &Side, other: &FramePlan<'_>, y: &Side) -> bool {
        match (x.input, y.input) {
            (Input::Inactive, Input::Inactive) => true,
            (Input::File { look: lx, .. }, Input::File { look: ly, .. }) => {
                let pictures = match (self.picture(x), other.picture(y)) {
                    (Some(a), Some(b)) => {
                        let (fa, fb) = (a.frame.frame(), b.frame.frame());
                        a.key == b.key
                            && a.rotation == b.rotation
                            && a.pixel_aspect == b.pixel_aspect
                            && (fa.width, fa.height, fa.visible)
                                == (fb.width, fb.height, fb.visible)
                    }
                    (None, None) => true,
                    _ => false,
                };
                let looks = match (self.appearance(lx), other.appearance(ly)) {
                    (Some(a), Some(b)) => a.same_look(b),
                    (None, None) => true,
                    _ => false,
                };
                pictures && looks && canon(x.opacity) == canon(y.opacity)
            }
            (Input::Title(tx), Input::Title(ty)) => {
                let images = match (self.title(tx), other.title(ty)) {
                    (Some(a), Some(b)) => a.crop == b.crop && Arc::ptr_eq(a.image, b.image),
                    (None, None) => true,
                    _ => false,
                };
                images && canon(x.opacity) == canon(y.opacity)
            }
            (Input::Solid(a), Input::Solid(b)) => {
                floats_eq(&a, &b) && canon(x.opacity) == canon(y.opacity)
            }
            _ => false,
        }
    }
}

/// Canonical bits of a float for equality: every NaN and both zeros compare equal.
fn canon(v: f32) -> u32 {
    if v.is_nan() || v == 0.0 {
        0
    } else {
        v.to_bits()
    }
}

fn floats_eq(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| canon(*x) == canon(*y))
}

/// A title's crop on the canvas, for [`fc_render::Input::Title`].
pub(crate) fn crop_of(image: &fc_titles::TitleImage) -> PixelRect {
    PixelRect {
        x: i32::try_from(image.x).unwrap_or(i32::MAX),
        y: i32::try_from(image.y).unwrap_or(i32::MAX),
        width: image.width,
        height: image.height,
    }
}
