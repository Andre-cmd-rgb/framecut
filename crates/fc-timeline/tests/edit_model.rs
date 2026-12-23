//! Random editing against a second, deliberately simple implementation of every edit and query,
//! written from their documentation: thousands of edits on linked picture and sound, at mixed
//! rates and off the frame grid, must give exactly what the simple one gives, or be refused
//! where it refuses. Undo, redo, previews, IDs, sync, locks and saving are checked on the way.
//!
//! See `common/fuzz.rs` for running more seeds or replaying one.

mod common;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::f64::consts::FRAC_PI_2;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

use common::{assert_invariants, fuzz, t};
use exact::Time;
use fc_core::{ClipId, FrameRate, MediaId, Rational, Rounding, TrackId};
use fc_timeline::{
    Alignment, Clip, ClipSource, Clipping, ClippingTrack, Created, Edge, Edit, EditError, Gain,
    Generator, LayerContent, MAX_TIME, MediaRef, NO_MEDIA, NewClip, Opacity, Operation, Placement,
    Project, Sequence, TrackFlags, TrackKind, TransitionKind, TransitionSpec,
};
use fuzz::Rng;

/// Times that never round: where the engine's operators give the nearest time that fits, the
/// model must know that it can't say ([`if_it_fits`]).
mod exact {
    use std::cmp::Ordering;
    use std::ops::{Add, AddAssign, Neg, Sub, SubAssign};

    use fc_core::{FrameRate, Rational, RationalError, Rounding};

    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
    pub struct Time(fc_core::Time);

    /// The message of the panic for a time that doesn't fit.
    pub const TOO_FINE: &str = "too fine for the model";

    fn fits(time: Result<fc_core::Time, RationalError>) -> Time {
        Time(time.unwrap_or_else(|_| panic!("{TOO_FINE}")))
    }

    impl Time {
        pub const ZERO: Time = Time(fc_core::Time::ZERO);

        pub fn seconds(self) -> Rational {
            self.0.seconds()
        }

        pub fn as_secs_f64(self) -> f64 {
            self.0.as_secs_f64()
        }

        pub fn scale(self, by: Rational) -> Time {
            fits(self.0.checked_scale(by))
        }

        pub fn of_frame(rate: FrameRate, frame: i64) -> Time {
            Time(rate.time_of_frame(frame))
        }

        pub fn frame(self, rate: FrameRate, rounding: Rounding) -> i64 {
            rate.frame_at(self.0, rounding)
        }
    }

    impl From<fc_core::Time> for Time {
        fn from(time: fc_core::Time) -> Time {
            Time(time)
        }
    }

    impl From<Time> for fc_core::Time {
        fn from(time: Time) -> fc_core::Time {
            time.0
        }
    }

    impl PartialEq<fc_core::Time> for Time {
        fn eq(&self, other: &fc_core::Time) -> bool {
            self.0 == *other
        }
    }

    impl PartialEq<Time> for fc_core::Time {
        fn eq(&self, other: &Time) -> bool {
            *self == other.0
        }
    }

    impl PartialOrd<fc_core::Time> for Time {
        fn partial_cmp(&self, other: &fc_core::Time) -> Option<Ordering> {
            self.0.partial_cmp(other)
        }
    }

    impl PartialOrd<Time> for fc_core::Time {
        fn partial_cmp(&self, other: &Time) -> Option<Ordering> {
            self.partial_cmp(&other.0)
        }
    }

    impl<T: Into<Time>> Add<T> for Time {
        type Output = Time;
        fn add(self, other: T) -> Time {
            fits(self.0.checked_add(other.into().0))
        }
    }

    impl<T: Into<Time>> Sub<T> for Time {
        type Output = Time;
        fn sub(self, other: T) -> Time {
            fits(self.0.checked_sub(other.into().0))
        }
    }

    impl<T: Into<Time>> AddAssign<T> for Time {
        fn add_assign(&mut self, other: T) {
            *self = *self + other;
        }
    }

    impl<T: Into<Time>> SubAssign<T> for Time {
        fn sub_assign(&mut self, other: T) {
            *self = *self - other;
        }
    }

    impl Neg for Time {
        type Output = Time;
        fn neg(self) -> Time {
            Time(-self.0)
        }
    }
}

// ---- The simple model ----

/// IDs from here on stand for ones the edit makes.
const FRESH: u64 = 1 << 40;

#[derive(Debug, Clone, PartialEq)]
struct C {
    id: u64,
    media: MediaId,
    generator: Option<Generator>,
    start: Time,
    len: Time,
    src: Time,
    speed: Rational,
    link: Option<u64>,
    ops: Vec<Operation>,
}

impl C {
    fn end(&self) -> Time {
        self.start + self.len
    }

    fn out(&self) -> Time {
        self.src + self.len.scale(self.speed)
    }

    /// Cuts everything before `at` off, keeping what shows after it.
    fn starting(mut self, at: Time) -> C {
        self.src += (at - self.start).scale(self.speed);
        self.len = self.end() - at;
        self.start = at;
        drop_fade(&mut self.ops, "fade_in");
        self
    }

    fn ending(mut self, at: Time) -> C {
        self.len = at - self.start;
        drop_fade(&mut self.ops, "fade_out");
        self
    }
}

/// A new edge has no fade.
fn drop_fade(ops: &mut [Operation], fade: &str) {
    for kind in [Opacity::KIND, Gain::KIND] {
        let op = ops.iter_mut().find(|o| o.kind == kind && o.version == 1);
        if let Some(params) = op.and_then(|o| o.params.as_object_mut()) {
            params.remove(fade);
        }
    }
}

/// A transition from one clip to the next.
#[derive(Debug, Clone, PartialEq)]
struct X {
    id: u64,
    from: u64,
    to: u64,
    spec: TransitionSpec,
}

impl X {
    /// Time before and after the cut.
    fn around(&self) -> (Time, Time) {
        let d = Time::from(self.spec.duration);
        match self.spec.alignment {
            Alignment::Center => (d.scale(Rational::new(1, 2)), d.scale(Rational::new(1, 2))),
            Alignment::StartAtCut => (Time::ZERO, d),
            Alignment::EndAtCut => (d, Time::ZERO),
        }
    }

    /// The span it covers and where a dip shows only its color: the frame start nearest its
    /// middle (the earlier of two), if the span has one.
    fn span(&self, cut: Time, rate: FrameRate) -> (Range<Time>, Time) {
        let (before, after) = self.around();
        let span = cut - before..cut + after;
        let middle = span.start + Time::from(self.spec.duration).scale(Rational::new(1, 2));
        let near = middle.frame(rate, Rounding::Down);
        let distance = |time: Time| (time - middle).seconds().abs();
        let turn = (near - 1..=near + 2)
            .map(|n| Time::of_frame(rate, n))
            .min_by_key(|&time| (distance(time), time))
            .filter(|time| span.contains(time))
            .unwrap_or(middle);
        (span, turn)
    }
}

#[derive(Debug, Clone, PartialEq)]
struct T {
    id: u64,
    kind: TrackKind,
    name: Option<String>,
    flags: TrackFlags,
    clips: Vec<C>,
    cuts: Vec<X>,
}

#[derive(Debug, Clone, PartialEq)]
struct Model {
    rate: FrameRate,
    /// Whether the user chose it.
    chosen: Option<bool>,
    tracks: Vec<T>,
    fresh: u64,
}

/// Why the model refuses an edit.
type Checked<A> = Result<A, &'static str>;

fn ensure(ok: bool, why: &'static str) -> Checked<()> {
    if ok { Ok(()) } else { Err(why) }
}

fn length_of(media: &[MediaRef], id: MediaId) -> Checked<Option<Time>> {
    let found = media.iter().find(|m| m.id() == id);
    found
        .map(|m| m.duration.map(Time::from))
        .ok_or("no such media")
}

fn check_generator(g: &Generator) -> Checked<()> {
    let color = g.kind != Generator::SOLID_COLOR || g.version != 1 || g.solid_rgb().is_some();
    ensure(!g.kind.is_empty() && color, "bad generator")
}

fn check_spec(spec: &TransitionSpec) -> Checked<()> {
    ensure(spec.duration > Time::ZERO, "empty transition")
}

impl From<&Clip> for C {
    fn from(c: &Clip) -> C {
        C {
            id: c.id.0,
            media: c.media,
            generator: c.generator.clone(),
            start: c.timeline_start.into(),
            len: c.duration.into(),
            src: c.source_in.into(),
            speed: c.speed,
            link: c.link.map(|g| g.0),
            ops: c.operations.to_vec(),
        }
    }
}

impl From<&Sequence> for Model {
    fn from(seq: &Sequence) -> Model {
        let tracks = seq.tracks().map(|track| T {
            id: track.id().0,
            kind: track.kind(),
            name: track.name().map(str::to_owned),
            flags: track.flags(),
            clips: track.clips().iter().map(C::from).collect(),
            cuts: track
                .transitions()
                .iter()
                .map(|tr| X {
                    id: tr.id.0,
                    from: tr.from.0,
                    to: tr.to.0,
                    spec: tr.spec(),
                })
                .collect(),
        });
        Model {
            rate: seq.frame_rate(),
            chosen: seq.frame_rate_chosen(),
            tracks: tracks.collect(),
            fresh: FRESH,
        }
    }
}

impl Model {
    fn new_id(&mut self) -> u64 {
        self.fresh += 1;
        self.fresh
    }

    fn track(&self, id: TrackId) -> Checked<usize> {
        let found = self.tracks.iter().position(|t| t.id == id.0);
        found.ok_or("no such track")
    }

    fn find(&self, id: u64) -> Checked<(usize, usize)> {
        let mut all = self.tracks.iter().enumerate();
        all.find_map(|(ti, t)| Some((ti, t.clips.iter().position(|c| c.id == id)?)))
            .ok_or("no such clip")
    }

    fn clip(&mut self, id: u64) -> &mut C {
        let (ti, ci) = self.find(id).unwrap();
        &mut self.tracks[ti].clips[ci]
    }

    /// `id` and, `linked`, the clips linked to it.
    fn members(&self, id: ClipId, linked: bool) -> Checked<Vec<u64>> {
        let (ti, ci) = self.find(id.0)?;
        let link = self.tracks[ti].clips[ci].link.filter(|_| linked);
        let all = self.tracks.iter().flat_map(|t| &t.clips);
        let partners = all.filter(|c| c.id != id.0 && link.is_some() && c.link == link);
        Ok([id.0].into_iter().chain(partners.map(|c| c.id)).collect())
    }

    /// The clip after `(ti, ci)`, if it starts where that ends.
    fn next(&self, ti: usize, ci: usize) -> Option<&C> {
        let clips = &self.tracks[ti].clips;
        clips.get(ci + 1).filter(|n| n.start == clips[ci].end())
    }

    /// The cut after `id`, then, `linked`, the cuts on other tracks between clips linked to its
    /// two sides, as the clips before each.
    fn cuts(&self, id: u64, linked: bool) -> Checked<Vec<u64>> {
        let (ti, ci) = self.find(id)?;
        let sides = |tj: usize, cj: usize| {
            Some((self.tracks[tj].clips[cj].link?, self.next(tj, cj)?.link?))
        };
        ensure(self.next(ti, ci).is_some(), "no cut")?;
        let mut cuts = vec![id];
        for (tj, track) in self.tracks.iter().enumerate() {
            for (cj, c) in track.clips.iter().enumerate() {
                if linked && tj != ti && sides(ti, ci).is_some() && sides(tj, cj) == sides(ti, ci) {
                    cuts.push(c.id);
                }
            }
        }
        Ok(cuts)
    }

    fn targets(&self, tracks: &[TrackId]) -> Checked<Vec<usize>> {
        ensure(!tracks.is_empty(), "no target")?;
        let distinct: HashSet<_> = tracks.iter().collect();
        ensure(distinct.len() == tracks.len(), "a track named twice")?;
        tracks.iter().map(|&id| self.track(id)).collect()
    }

    /// Tracks that move with `seed` when time from `from` on moves: those of clips linked to
    /// anything there, and so on.
    fn following(&self, seed: &[usize], from: Time) -> Vec<usize> {
        let mut set = seed.to_vec();
        set.sort_unstable();
        set.dedup();
        loop {
            let links: HashSet<u64> = set
                .iter()
                .flat_map(|&ti| &self.tracks[ti].clips)
                .filter(|c| c.end() > from)
                .filter_map(|c| c.link)
                .collect();
            let linked = |t: &T| {
                t.clips
                    .iter()
                    .any(|c| c.link.is_some_and(|g| links.contains(&g)))
            };
            let more =
                (0..self.tracks.len()).find(|ti| !set.contains(ti) && linked(&self.tracks[*ti]));
            match more {
                Some(ti) => set.push(ti),
                None => return set,
            }
        }
    }

    /// Cuts the clip under `at` in two, if one is there, and returns its link. The right piece
    /// takes the transition at its end.
    fn split(&mut self, ti: usize, at: Time) -> Option<Option<u64>> {
        let id = self.new_id();
        let track = &mut self.tracks[ti];
        let ci = track
            .clips
            .iter()
            .position(|c| c.start < at && at < c.end())?;
        let whole = track.clips[ci].clone();
        for x in track.cuts.iter_mut().filter(|x| x.from == whole.id) {
            x.from = id;
        }
        let link = whole.link;
        let mut right = whole.clone().starting(at);
        right.id = id;
        track.clips.splice(ci..=ci, [whole.ending(at), right]);
        Some(link)
    }

    /// Each side of a cut at `at` stays linked on its own.
    fn part(&mut self, links: &[Option<u64>], at: Time) {
        let links: HashSet<u64> = links.iter().copied().flatten().collect();
        for link in links {
            let right = self.new_id();
            for c in self.tracks.iter_mut().flat_map(|t| &mut t.clips) {
                if c.link == Some(link) && c.start >= at {
                    c.link = Some(right);
                }
            }
        }
    }

    /// Empties `a..b` on track `ti` and returns the links of clips cut in two.
    fn punch(&mut self, ti: usize, a: Time, b: Time) -> Vec<Option<u64>> {
        let spans = |c: &&C| c.start < a && c.end() > b;
        let links = self.tracks[ti].clips.iter().filter(spans).map(|c| c.link);
        let links: Vec<_> = links.collect();
        self.split(ti, a);
        let kept = self.tracks[ti].clips.drain(..).filter_map(|c| {
            if c.end() <= a || c.start >= b {
                Some(c)
            } else {
                (c.end() > b).then(|| c.starting(b))
            }
        });
        self.tracks[ti].clips = kept.collect();
        links
    }

    /// A clip ready to place: `new` or a generator lasting as long.
    fn placed(
        &self,
        new: &NewClip,
        generator: Option<&Generator>,
        targets: &[usize],
        media: &[MediaRef],
    ) -> Checked<C> {
        ensure(new.duration > Time::ZERO, "empty clip")?;
        ensure(new.speed.is_positive(), "bad speed")?;
        let c = C {
            id: 0,
            media: new.media,
            generator: generator.cloned(),
            start: Time::ZERO,
            len: new.duration.into(),
            src: new.source_in.into(),
            speed: new.speed,
            link: None,
            ops: Vec::new(),
        };
        match generator {
            Some(g) => {
                check_generator(g)?;
                let video = |&ti: &usize| self.tracks[ti].kind == TrackKind::Video;
                ensure(targets.iter().all(video), "a generator on a sound track")?;
            }
            None => {
                let known = length_of(media, c.media)?;
                let inside = c.src >= Time::ZERO && known.is_none_or(|d| c.out() <= d);
                ensure(inside, "outside the media")?;
            }
        }
        Ok(c)
    }

    /// Where a placement on `targets` starts.
    fn time_of(&self, placement: Placement, targets: &[usize]) -> Time {
        match placement {
            Placement::Append => targets
                .iter()
                .filter_map(|&ti| Some(self.tracks[ti].clips.last()?.end()))
                .max()
                .unwrap_or(Time::ZERO),
            Placement::Insert(at) | Placement::Overwrite(at) => at.into(),
        }
    }

    /// Pushes what is later than `at` on `targets`, and all that follows them, right by `len`.
    fn make_gap(&mut self, targets: &[usize], at: Time, len: Time) {
        let following = self.following(targets, at);
        let links: Vec<_> = following
            .iter()
            .filter_map(|&ti| self.split(ti, at))
            .collect();
        self.part(&links, at);
        for ti in following {
            for c in self.tracks[ti].clips.iter_mut().filter(|c| c.start >= at) {
                c.start += len;
            }
        }
    }

    fn put(&mut self, targets: &[usize], placement: Placement, clip: &C) -> Checked<()> {
        let at = self.time_of(placement, targets);
        ensure(at >= Time::ZERO, "before the start")?;
        let end = at + clip.len;
        match placement {
            Placement::Append => {}
            Placement::Insert(_) => self.make_gap(targets, at, clip.len),
            Placement::Overwrite(_) => {
                let mut links: Vec<Option<u64>> = Vec::new();
                for &ti in targets {
                    links.extend(self.punch(ti, at, end));
                }
                // A linked clip still playing in between holds both sides together.
                for c in self.tracks.iter().flat_map(|t| &t.clips) {
                    if c.start < end && c.end() > at {
                        links.retain(|link| *link != c.link);
                    }
                }
                self.part(&links, end);
            }
        }
        let link = (targets.len() > 1).then(|| self.new_id());
        for &ti in targets {
            let id = self.new_id();
            let clips = &mut self.tracks[ti].clips;
            clips.push(C {
                id,
                start: at,
                link,
                ..clip.clone()
            });
            clips.sort_by_key(|c| c.start);
        }
        Ok(())
    }

    /// Pastes `clipping`, one clip after another.
    fn paste(
        &mut self,
        clipping: &Clipping,
        tracks: &[Option<TrackId>],
        placement: Placement,
        media: &[MediaRef],
    ) -> Checked<()> {
        ensure(clipping.tracks().len() == tracks.len(), "tracks left over")?;
        for c in clipping.clips().map(C::from) {
            if c.generator.is_none() {
                let known = length_of(media, c.media)?;
                ensure(known.is_none_or(|d| c.out() <= d), "outside the media")?;
            }
        }
        let mut onto = Vec::new();
        for (from, to) in clipping.tracks().iter().zip(tracks) {
            onto.push(to.unwrap_or_else(|| {
                let at = self.add_track(from.kind(), None);
                TrackId(self.tracks[at].id)
            }));
        }
        let targets = self.targets(&onto)?;
        let kinds = clipping.tracks().iter().zip(&targets);
        let kept = |(from, ti): (&ClippingTrack, &usize)| from.kind() == self.tracks[*ti].kind;
        ensure({ kinds }.all(kept), "another kind of track")?;

        let at = self.time_of(placement, &targets);
        ensure(at >= Time::ZERO, "before the start")?;
        if let Placement::Insert(_) = placement {
            self.make_gap(&targets, at, clipping.duration().into());
        }
        // The clips that are cut in two: their link and the stretch taken out.
        let mut holes: Vec<(u64, Time, Time)> = Vec::new();
        let mut links: HashMap<u64, u64> = HashMap::new();
        for (from, &ti) in clipping.tracks().iter().zip(&targets) {
            let mut pasted: Vec<C> = from.clips().iter().map(C::from).collect();
            pasted.iter_mut().for_each(|c| c.start += at);
            if let Placement::Overwrite(_) = placement {
                let mut first = 0;
                for i in 0..pasted.len() {
                    // Clips that meet take out one stretch.
                    if pasted.get(i + 1).is_none_or(|n| n.start != pasted[i].end()) {
                        let (a, b) = (pasted[first].start, pasted[i].end());
                        let cut = self.punch(ti, a, b);
                        holes.extend(cut.into_iter().flatten().map(|link| (link, a, b)));
                        first = i + 1;
                    }
                }
            }
            let mut ids = HashMap::new();
            for c in &mut pasted {
                let id = self.new_id();
                ids.insert(std::mem::replace(&mut c.id, id), id);
                if let Some(link) = c.link {
                    let fresh = self.new_id();
                    c.link = Some(*links.entry(link).or_insert(fresh));
                }
            }
            for tr in from.transitions() {
                let id = self.new_id();
                self.tracks[ti].cuts.push(X {
                    id,
                    from: ids[&tr.from.0],
                    to: ids[&tr.to.0],
                    spec: tr.spec(),
                });
            }
            self.tracks[ti].clips.extend(pasted);
            self.tracks[ti].clips.sort_by_key(|c| c.start);
        }
        self.part_at_holes(holes);
        Ok(())
    }

    /// Links that were cut in two stay on each side of the time all holes there have in common,
    /// unless a linked clip plays in it.
    fn part_at_holes(&mut self, holes: Vec<(u64, Time, Time)>) {
        let links: HashSet<u64> = holes.iter().map(|(link, ..)| *link).collect();
        for link in links {
            let mut own: Vec<_> = (holes.iter().filter(|h| h.0 == link))
                .map(|h| (h.1, h.2))
                .collect();
            own.sort();
            let mut shared: Vec<(Time, Time)> = Vec::new();
            for (a, b) in own {
                match shared.last().copied() {
                    Some((_, end)) if a <= end => {
                        shared.pop();
                        shared.push((a, b.min(end)));
                    }
                    _ => shared.push((a, b)),
                }
            }
            let linked = |c: &&C| c.link == Some(link);
            let clips = self.tracks.iter().flat_map(|t| &t.clips).filter(linked);
            let clips: Vec<C> = clips.cloned().collect();
            shared.retain(|(a, b)| !clips.iter().any(|c| c.start < *b && c.end() > *a));
            // By how many holes a clip comes after.
            let sides: Vec<u64> = shared.iter().map(|_| self.new_id()).collect();
            for c in self.tracks.iter_mut().flat_map(|t| &mut t.clips) {
                let after = shared.iter().filter(|(_, b)| c.start >= *b).count();
                if c.link == Some(link) && after > 0 {
                    c.link = Some(sides[after - 1]);
                }
            }
        }
    }

    fn add_track(&mut self, kind: TrackKind, index: Option<usize>) -> usize {
        let same: Vec<usize> = (0..self.tracks.len())
            .filter(|&i| self.tracks[i].kind == kind)
            .collect();
        let at = index
            .and_then(|i| same.get(i).copied())
            .or(same.last().map(|last| last + 1))
            .unwrap_or(self.tracks.len());
        let id = self.new_id();
        let track = T {
            id,
            kind,
            name: None,
            flags: TrackFlags::default(),
            clips: Vec::new(),
            cuts: Vec::new(),
        };
        self.tracks.insert(at, track);
        at
    }

    /// Moves an edge of `id`; with `ripple` its start stays.
    fn trim(
        &mut self,
        id: u64,
        edge: Edge,
        delta: Time,
        ripple: bool,
        media: &[MediaRef],
    ) -> Checked<()> {
        let c = self.clip(id);
        let old = c.clone();
        match edge {
            Edge::Out => c.len += delta,
            Edge::In => {
                c.len -= delta;
                c.src += delta.scale(c.speed);
                if !ripple {
                    c.start += delta;
                }
            }
        }
        grown_inside(&old, c, media)
    }

    /// `edit` done simply: the sequence it should leave, or why it is refused.
    fn after(&self, edit: &Edit, media: &[MediaRef]) -> Checked<Model> {
        let mut m = self.clone();
        // Clips a ripple changes on purpose; all others keep their partners.
        let mut named: Option<Vec<u64>> = None;
        match edit {
            Edit::Append { tracks, clip } => {
                let targets = m.targets(tracks)?;
                let clip = m.placed(clip, None, &targets, media)?;
                m.put(&targets, Placement::Append, &clip)?;
            }
            Edit::Insert { tracks, at, clip } => {
                let targets = m.targets(tracks)?;
                let clip = m.placed(clip, None, &targets, media)?;
                m.put(&targets, Placement::Insert(*at), &clip)?;
            }
            Edit::Overwrite { tracks, at, clip } => {
                let targets = m.targets(tracks)?;
                let clip = m.placed(clip, None, &targets, media)?;
                m.put(&targets, Placement::Overwrite(*at), &clip)?;
            }
            Edit::PlaceGenerator {
                tracks,
                placement,
                generator,
                duration,
            } => {
                let targets = m.targets(tracks)?;
                let clip = NewClip::new(NO_MEDIA, Time::ZERO.into(), *duration);
                let clip = m.placed(&clip, Some(generator), &targets, media)?;
                m.put(&targets, *placement, &clip)?;
            }
            Edit::PlaceGeneratorOnNewTrack {
                index,
                placement,
                generator,
                duration,
            } => {
                let targets = [m.add_track(TrackKind::Video, *index)];
                let clip = NewClip::new(NO_MEDIA, Time::ZERO.into(), *duration);
                let clip = m.placed(&clip, Some(generator), &targets, media)?;
                m.put(&targets, *placement, &clip)?;
            }
            Edit::Paste {
                clipping,
                tracks,
                placement,
            } => m.paste(clipping, tracks, *placement, media)?,
            Edit::Split {
                clip,
                at,
                with_linked,
            } => {
                let members = m.members(*clip, *with_linked)?;
                let inside = |c: &C| c.start < *at && *at < c.end();
                ensure(inside(m.clip(clip.0)), "not inside the clip")?;
                let mut links = Vec::new();
                for id in members {
                    // Another piece on the track may be the one under `at`: split names one.
                    if inside(m.clip(id)) {
                        let (ti, _) = m.find(id)?;
                        links.extend(m.split(ti, (*at).into()));
                    }
                }
                if *with_linked {
                    m.part(&links, (*at).into());
                }
            }
            Edit::Trim {
                clip,
                edge,
                delta,
                with_linked,
            } => {
                for id in m.members(*clip, *with_linked)? {
                    m.trim(id, *edge, (*delta).into(), false, media)?;
                }
            }
            Edit::RippleTrim {
                clip,
                edge,
                delta,
                with_linked,
            } => {
                let members = m.members(*clip, *with_linked)?;
                if *delta != Time::ZERO {
                    m.ripple_trim(&members, *edge, (*delta).into(), *with_linked, media)?;
                    named = Some(members);
                }
            }
            Edit::Slip {
                clip,
                delta,
                with_linked,
            } => {
                for id in m.members(*clip, *with_linked)? {
                    let c = m.clip(id);
                    let old = c.clone();
                    c.src += Time::from(*delta).scale(c.speed);
                    grown_inside(&old, c, media)?;
                }
            }
            Edit::Slide {
                clip,
                delta,
                with_linked,
            } => {
                let members = m.members(*clip, *with_linked)?;
                for (track, old) in m.tracks.iter_mut().zip(&self.tracks) {
                    let slides =
                        |i: usize| old.clips.get(i).is_some_and(|c| members.contains(&c.id));
                    for (i, c) in track.clips.iter_mut().enumerate() {
                        let was = &old.clips[i];
                        if slides(i) {
                            c.start += *delta;
                            continue;
                        }
                        // The clips around it give or take what it leaves.
                        if i > 0 && slides(i - 1) && old.clips[i - 1].end() == was.start {
                            c.start += *delta;
                            c.src += Time::from(*delta).scale(c.speed);
                            c.len -= *delta;
                        }
                        if slides(i + 1) && old.clips[i + 1].start == was.end() {
                            c.len += *delta;
                        }
                        grown_inside(was, c, media)?;
                    }
                }
            }
            Edit::Roll {
                clip,
                delta,
                with_linked,
            } => {
                for id in m.cuts(clip.0, *with_linked)? {
                    let (ti, ci) = m.find(id)?;
                    let next = m.tracks[ti].clips[ci + 1].id;
                    m.trim(id, Edge::Out, (*delta).into(), false, media)?;
                    m.trim(next, Edge::In, (*delta).into(), false, media)?;
                }
            }
            Edit::Delete { clips, with_linked } => {
                ensure(!clips.is_empty(), "no target")?;
                let mut doomed = Vec::new();
                for &id in clips {
                    doomed.extend(m.members(id, *with_linked)?);
                }
                for track in &mut m.tracks {
                    track.clips.retain(|c| !doomed.contains(&c.id));
                }
            }
            Edit::RippleDelete { clip, with_linked } => {
                m.ripple_delete(*clip, *with_linked)?;
                named = Some(Vec::new());
            }
            Edit::Move {
                clip,
                to,
                track,
                with_linked,
            } => {
                ensure(*to >= Time::ZERO, "before the start")?;
                let members = m.members(*clip, *with_linked)?;
                let (home, _) = m.find(clip.0)?;
                let dest = track.map_or(Ok(home), |id| m.track(id))?;
                ensure(m.tracks[dest].kind == m.tracks[home].kind, "wrong kind")?;
                let delta = Time::from(*to) - m.clip(clip.0).start;
                for id in members {
                    let (ti, ci) = m.find(id)?;
                    let mut c = m.tracks[ti].clips.remove(ci);
                    c.start += delta;
                    m.tracks[if id == clip.0 { dest } else { ti }].clips.push(c);
                }
                for track in &mut m.tracks {
                    track.clips.sort_by_key(|c| c.start);
                }
            }
            Edit::SetSpeed {
                clip,
                speed,
                ripple,
                with_linked,
            } => {
                ensure(speed.is_positive(), "bad speed")?;
                let members = m.members(*clip, *with_linked)?;
                let first = m.clip(clip.0).clone();
                let old_end = first.end();
                let rate = m.rate;
                for &id in &members {
                    let c = m.clip(id);
                    if c.speed == *speed {
                        continue;
                    }
                    // Where a moment of the clip plays now, counted from the named clip's start.
                    let now = |time: Time| {
                        let played = (time - first.start).scale(c.speed);
                        first.start + played.scale(speed.recip().unwrap())
                    };
                    let (start, end) = (now(c.start), now(c.end()));
                    ensure(end <= MAX_TIME && start >= -MAX_TIME, "off the timeline")?;
                    let frame = |time: Time, to| Time::of_frame(rate, time.frame(rate, to));
                    if c.start != first.start {
                        // From the first whole frame on, what plays then.
                        c.start = frame(start, Rounding::Up);
                        c.src += (c.start - start).scale(*speed);
                    }
                    c.len = frame(end, Rounding::Down) - c.start;
                    c.speed = *speed;
                }
                if *ripple {
                    let change = m.clip(clip.0).end() - old_end;
                    let seed: Vec<usize> =
                        members.iter().map(|&id| m.find(id).unwrap().0).collect();
                    for ti in m.following(&seed, old_end) {
                        for c in &mut m.tracks[ti].clips {
                            if c.start >= old_end && !members.contains(&c.id) {
                                c.start += change;
                            }
                        }
                    }
                    named = Some(members);
                }
            }
            Edit::SetFrameRate { rate } | Edit::ChooseFrameRate { rate } => {
                let choice = matches!(edit, Edit::ChooseFrameRate { .. });
                let r = rate.as_rational();
                ensure(r.num().max(r.den()) < 1 << 31, "bad rate")?;
                if choice || m.rate != *rate {
                    m.chosen = Some(choice);
                }
                if m.rate == *rate {
                    return Ok(m);
                }
                let mut sounds: Vec<(usize, usize, C)> = Vec::new();
                for (ti, t) in m.tracks.iter_mut().enumerate() {
                    if t.clips.is_empty() {
                        continue;
                    }
                    let shots =
                        t.kind == TrackKind::Video && t.clips.iter().any(|c| c.generator.is_none());
                    ensure(!shots && t.cuts.is_empty(), "clips at the old rate")?;
                    ensure(!t.flags.locked, "locked")?;
                    let mut last = 0;
                    for (ci, c) in t.clips.iter_mut().enumerate() {
                        if c.generator.is_none() {
                            sounds.push((ti, ci, c.clone()));
                        }
                        let start = c.start.frame(*rate, Rounding::Nearest).max(last);
                        last = c.end().frame(*rate, Rounding::Nearest).max(start + 1);
                        c.start = Time::of_frame(*rate, start);
                        c.len = Time::of_frame(*rate, last) - c.start;
                    }
                }
                // Each file is heard when it was. If one of its clips now starts before the file
                // does, the whole file is earlier, in all clips where it lies in the same place.
                let begins = |c: &C| c.start - c.src.scale(c.speed.recip().unwrap());
                let frame = Time::of_frame(*rate, 1);
                let mut heard = Vec::new();
                for (ti, ci, old) in &sounds {
                    let together = sounds.iter().filter(|(_, _, o)| {
                        o.media == old.media && o.speed == old.speed && begins(o) == begins(old)
                    });
                    let begin = together
                        .map(|(ti, ci, _)| m.tracks[*ti].clips[*ci].start)
                        .fold(begins(old), |at, start| at.min(start));
                    heard.push((*ti, *ci, begin, old.out()));
                }
                for (ti, ci, begin, old_out) in heard {
                    let c = &mut m.tracks[ti].clips[ci];
                    c.src = (c.start - begin).scale(c.speed);
                    // Only as much as the file has, if it was not past its end before.
                    let length = length_of(media, c.media)?;
                    let past = c.out() > old_out && length.is_some_and(|l| c.out() > l);
                    if past && c.len > frame {
                        c.len -= frame;
                    }
                }
                m.rate = *rate;
            }
            Edit::AddTrack { kind, index } => {
                m.add_track(*kind, *index);
            }
            Edit::RemoveTrack { track } => {
                let ti = m.track(*track)?;
                m.tracks.remove(ti);
            }
            Edit::SetTrackFlags { track, flags } => {
                let ti = m.track(*track)?;
                m.tracks[ti].flags = *flags;
            }
            Edit::RenameTrack { track, name } => {
                let ti = m.track(*track)?;
                m.tracks[ti].name = name.clone().filter(|n| !n.is_empty());
            }
            Edit::Link { clips } => {
                let distinct: HashSet<_> = clips.iter().collect();
                let link = m.new_id();
                for id in clips {
                    m.find(id.0)?;
                    m.clip(id.0).link = Some(link);
                }
                ensure(distinct.len() > 1, "a link needs two")?;
            }
            Edit::Unlink { clips } => {
                ensure(!clips.is_empty(), "no target")?;
                for id in clips {
                    m.find(id.0)?;
                    m.clip(id.0).link = None;
                }
            }
            Edit::SetOperations { clip, operations } => {
                m.find(clip.0)?;
                let ids: HashSet<u64> = operations.iter().map(|o| o.id).collect();
                ensure(ids.len() == operations.len(), "an operation twice")?;
                let read = |kind| operations.iter().find(|o| o.kind == kind && o.version == 1);
                // The only bad ones the generator makes.
                let bad = [read(Opacity::KIND), read(Gain::KIND)]
                    .into_iter()
                    .flatten();
                for op in bad {
                    let text = op.params.to_string();
                    ensure(!text.contains("1.5") && !text.contains("loud"), "bad level")?;
                }
                m.clip(clip.0).ops = operations.clone();
            }
            Edit::AddTransition {
                clip,
                transition,
                with_linked,
            } => {
                check_spec(transition)?;
                let taken =
                    |m: &Model, id| m.tracks.iter().flat_map(|t| &t.cuts).any(|x| x.from == id);
                for id in m.cuts(clip.0, *with_linked)? {
                    if id != clip.0 && taken(&m, id) {
                        continue;
                    }
                    ensure(!taken(&m, id), "already one there")?;
                    let (ti, ci) = m.find(id)?;
                    let x = X {
                        id: m.new_id(),
                        from: id,
                        to: m.tracks[ti].clips[ci + 1].id,
                        spec: transition.clone(),
                    };
                    m.tracks[ti].cuts.push(x);
                }
            }
            Edit::SetTransition {
                transition,
                spec,
                with_linked,
            } => {
                check_spec(spec)?;
                let group = m.transitions(transition.0, *with_linked)?;
                for x in m.tracks.iter_mut().flat_map(|t| &mut t.cuts) {
                    if group.contains(&x.id) {
                        x.spec = spec.clone();
                    }
                }
            }
            Edit::RemoveTransition {
                transition,
                with_linked,
            } => {
                let group = m.transitions(transition.0, *with_linked)?;
                for track in &mut m.tracks {
                    track.cuts.retain(|x| !group.contains(&x.id));
                }
            }
            Edit::SetGenerator { clip, generator } => {
                m.find(clip.0)?;
                ensure(m.clip(clip.0).generator.is_some(), "not a generator")?;
                check_generator(generator)?;
                m.clip(clip.0).generator = Some(generator.clone());
            }
            Edit::SetOpacity { clip, opacity: o } => {
                m.levels(*clip, TrackKind::Video, o.fade_in.into(), o.fade_out.into())?;
                ensure((0.0..=1.0).contains(&o.value), "bad opacity")?;
                let c = m.clip(clip.0);
                if Opacity::from_operations(&c.ops) != *o {
                    c.ops = vec![changed_level()];
                }
            }
            Edit::SetGain { clip, gain: g } => {
                m.levels(*clip, TrackKind::Audio, g.fade_in.into(), g.fade_out.into())?;
                ensure(g.db <= Gain::MAX_DB, "bad gain")?;
                let c = m.clip(clip.0);
                if Gain::from_operations(&c.ops) != *g {
                    c.ops = vec![changed_level()];
                }
            }
            other => panic!("the model does not know {other:?}"),
        }
        m.settle(self, media, named.as_deref())?;
        Ok(m)
    }

    fn levels(&self, clip: ClipId, kind: TrackKind, a: Time, b: Time) -> Checked<()> {
        let (ti, ci) = self.find(clip.0)?;
        ensure(self.tracks[ti].kind == kind, "wrong kind")?;
        let fades = a >= Time::ZERO && b >= Time::ZERO;
        ensure(fades && a + b <= self.tracks[ti].clips[ci].len, "bad fades")
    }

    /// Transition `id` and, `linked`, those between clips linked to its two.
    fn transitions(&self, id: u64, linked: bool) -> Checked<Vec<u64>> {
        let all = || self.tracks.iter().flat_map(|t| &t.cuts);
        let named = all().find(|x| x.id == id).ok_or("no such transition")?;
        if !linked {
            return Ok(vec![id]);
        }
        let mut cuts = self.cuts(named.from, true)?;
        cuts.push(named.from);
        Ok(all()
            .filter(|x| cuts.contains(&x.from))
            .map(|x| x.id)
            .collect())
    }

    fn ripple_trim(
        &mut self,
        members: &[u64],
        edge: Edge,
        delta: Time,
        linked: bool,
        media: &[MediaRef],
    ) -> Checked<()> {
        let end = self.clip(members[0]).end();
        // The first clip that moves on each track.
        let mut first: HashMap<usize, usize> = HashMap::new();
        for &id in members {
            let (ti, ci) = self.find(id)?;
            ensure(first.insert(ti, ci + 1).is_none(), "two trims on a track")?;
        }
        let trimmed: HashSet<usize> = first.keys().copied().collect();
        loop {
            let mut moving = HashSet::new();
            for (&ti, &from) in &first {
                moving.extend(self.tracks[ti].clips[from..].iter().filter_map(|c| c.link));
            }
            let mut changed = false;
            for (ti, track) in self.tracks.iter().enumerate() {
                for (ci, c) in track.clips.iter().enumerate() {
                    if !c.link.is_some_and(|g| moving.contains(&g)) {
                        continue;
                    }
                    if trimmed.contains(&ti) {
                        ensure(!linked || ci >= first[&ti], "a partner stays")?;
                        continue;
                    }
                    let after = track.clips.iter().filter(|c| c.start < end).count();
                    let from = if linked { after.min(ci) } else { after };
                    let entry = first.entry(ti).or_insert(track.clips.len() + 1);
                    if from < *entry {
                        (*entry, changed) = (from, true);
                    }
                }
            }
            if !changed {
                break;
            }
        }
        for &id in members {
            self.trim(id, edge, delta, true, media)?;
        }
        let shift = if edge == Edge::Out { delta } else { -delta };
        for (ti, from) in first {
            for c in self.tracks[ti].clips.iter_mut().skip(from) {
                c.start += shift;
            }
        }
        Ok(())
    }

    fn ripple_delete(&mut self, clip: ClipId, linked: bool) -> Checked<()> {
        let members = self.members(clip, linked)?;
        let named = self.clip(clip.0).clone();
        // Where the material that closes up begins on each track.
        let mut from: HashMap<usize, Time> = HashMap::new();
        for id in members {
            let (ti, ci) = self.find(id)?;
            let gone = self.tracks[ti].clips.remove(ci);
            let start = from.entry(ti).or_insert(gone.start);
            *start = gone.start.min(*start);
        }
        let seed: Vec<usize> = from.keys().copied().collect();
        for ti in self.following(&seed, named.start) {
            from.entry(ti).or_insert(named.end());
        }
        // With linked selection, clips linked to what moves close up too, wherever they start.
        let mut settled = !linked;
        while !settled {
            let mut moving = HashSet::new();
            for (&ti, &at) in &from {
                let clips = self.tracks[ti].clips.iter().filter(|c| c.start >= at);
                moving.extend(clips.filter_map(|c| c.link));
            }
            let before = from.clone();
            for (ti, track) in self.tracks.iter().enumerate() {
                for c in &track.clips {
                    if !seed.contains(&ti) && c.link.is_some_and(|g| moving.contains(&g)) {
                        let at = from.entry(ti).or_insert(named.end());
                        *at = c.start.min(*at);
                    }
                }
            }
            settled = from == before;
        }
        for (ti, at) in from {
            for c in self.tracks[ti].clips.iter_mut().filter(|c| c.start >= at) {
                c.start -= named.len;
            }
        }
        Ok(())
    }

    /// What holds after every edit: drops transitions whose clips no longer meet and links of
    /// one, and refuses what a timeline cannot hold or the edit may not change.
    fn settle(&mut self, old: &Model, media: &[MediaRef], rippled: Option<&[u64]>) -> Checked<()> {
        let mut links: HashMap<u64, usize> = HashMap::new();
        for link in self
            .tracks
            .iter()
            .flat_map(|t| &t.clips)
            .filter_map(|c| c.link)
        {
            *links.entry(link).or_default() += 1;
        }
        for c in self.tracks.iter_mut().flat_map(|t| &mut t.clips) {
            c.link = c.link.filter(|g| links[g] > 1);
        }
        for track in &mut self.tracks {
            for c in &track.clips {
                ensure(c.len > Time::ZERO, "empty clip")?;
                ensure(
                    c.start >= Time::ZERO && c.end() <= MAX_TIME,
                    "off the timeline",
                )?;
                ensure(
                    c.generator.is_some() || c.src >= Time::ZERO,
                    "before the media",
                )?;
                ensure(
                    c.out() <= MAX_TIME && c.src >= -MAX_TIME,
                    "source out of range",
                )?;
            }
            for pair in track.clips.windows(2) {
                ensure(pair[0].end() <= pair[1].start, "overlap")?;
            }
            let clips = &track.clips;
            let place = |x: &X| clips.iter().position(|c| c.id == x.from);
            track.cuts.retain(|x| {
                place(x).is_some_and(|i| {
                    let next = clips.get(i + 1);
                    next.is_some_and(|n| n.id == x.to && n.start == clips[i].end())
                })
            });
            track.cuts.sort_by_key(place);
            for (i, c) in clips.iter().enumerate() {
                let into = track.cuts.iter().find(|x| x.to == c.id);
                let out_of = track.cuts.iter().find(|x| x.from == c.id);
                let head = into.map_or(Time::ZERO, |x| x.around().1);
                let tail = out_of.map_or(Time::ZERO, |x| x.around().0);
                ensure(head + tail <= c.len, "a transition does not fit")?;
                if let Some(x) = into.filter(|_| c.generator.is_none()) {
                    let first = c.src - x.around().0.scale(c.speed);
                    ensure(first >= Time::ZERO, "no head to dissolve from")?;
                }
                // No media changes length here, so whatever plays past the end is new.
                if let Some(x) = out_of.filter(|_| c.generator.is_none()) {
                    let last = clips[i].out() + x.around().1.scale(c.speed);
                    let known = length_of(media, c.media)?;
                    ensure(known.is_none_or(|d| last <= d), "no tail to dissolve to")?;
                }
            }
        }
        for before in old.tracks.iter().filter(|t| t.flags.locked) {
            let unlinked = |t: &T| -> Vec<C> {
                let clips = t.clips.iter().cloned();
                clips.map(|c| C { link: None, ..c }).collect()
            };
            let now = self.tracks.iter().find(|t| t.id == before.id);
            let kept =
                now.is_some_and(|t| unlinked(t) == unlinked(before) && t.cuts == before.cuts);
            ensure(kept, "locked")?;
        }
        if let Some(named) = rippled {
            let mut shifts: HashMap<u64, Time> = HashMap::new();
            for c in self.tracks.iter().flat_map(|t| &t.clips) {
                let (Some(link), Ok((ti, ci))) = (c.link, old.find(c.id)) else {
                    continue;
                };
                if !named.contains(&c.id) {
                    let shift = c.start - old.tracks[ti].clips[ci].start;
                    let first = *shifts.entry(link).or_insert(shift);
                    ensure(first == shift, "linked clips part")?;
                }
            }
        }
        Ok(())
    }

    /// A readable listing, for failures.
    fn show(&self) -> String {
        let mut text = String::new();
        for t in &self.tracks {
            text += &format!("    {:?} track {} {:?}\n", t.kind, t.id, t.flags);
            for c in &t.clips {
                let (start, end, src) = (c.start.seconds(), c.end().seconds(), c.src.seconds());
                text += &format!(
                    "      {} {start}..{end} from {src} x{} link {:?}\n",
                    c.id, c.speed, c.link
                );
            }
            for x in &t.cuts {
                text += &format!("      {x:?}\n");
            }
        }
        text
    }

    /// Every ID in use: tracks, clips, transitions and links.
    fn ids(&self) -> HashSet<u64> {
        let mut ids = HashSet::new();
        for t in &self.tracks {
            ids.insert(t.id);
            ids.extend(t.cuts.iter().map(|x| x.id));
            ids.extend(t.clips.iter().flat_map(|c| [Some(c.id), c.link]).flatten());
        }
        ids
    }
}

/// Stands for the operations of a clip whose level changed: how they hold it is up to this
/// build, so [`check_edit`] checks the level and takes them as they are.
fn changed_level() -> Operation {
    Operation::new(FRESH, "changed level", 1, serde_json::Value::Null)
}

/// Where a clip grew, it stays inside its media.
fn grown_inside(old: &C, new: &C, media: &[MediaRef]) -> Checked<()> {
    if new.generator.is_some() {
        return Ok(());
    }
    let known = length_of(media, new.media)?;
    let late = new.out() > old.out() && known.is_some_and(|d| new.out() > d);
    ensure(new.src >= Time::ZERO && !late, "outside the media")
}

/// `got` is what the model `expected`, with new IDs of its own choice for the new clips, links
/// and transitions.
fn assert_same(expected: &Model, got: &Model, old: &HashSet<u64>) {
    let mut names: HashMap<u64, u64> = HashMap::new();
    let mut taken = HashSet::new();
    let mut same_id = |e: u64, g: u64, what: &str| {
        if e < FRESH {
            assert_eq!(e, g, "{what} changed its ID");
        } else {
            assert!(!old.contains(&g), "{what} {g} reuses an ID");
            if *names.entry(e).or_insert_with(|| {
                assert!(taken.insert(g), "{what} {g} was given out twice");
                g
            }) != g
            {
                panic!("{what} {g} is not the one expected");
            }
        }
    };
    let shape = |m: &Model| -> Vec<(usize, usize)> {
        let tracks = m.tracks.iter();
        tracks.map(|t| (t.clips.len(), t.cuts.len())).collect()
    };
    let context = || format!("\n  expected\n{}  got\n{}", expected.show(), got.show());
    assert_eq!(shape(expected), shape(got), "{}", context());
    assert_eq!((expected.rate, expected.chosen), (got.rate, got.chosen));
    for (e, g) in expected.tracks.iter().zip(&got.tracks) {
        same_id(e.id, g.id, "track");
        assert_eq!((e.kind, &e.name, e.flags), (g.kind, &g.name, g.flags));
        for (e, g) in e.clips.iter().zip(&g.clips) {
            let plain = |c: &C| C {
                id: 0,
                link: None,
                ..c.clone()
            };
            assert_eq!(plain(e), plain(g), "{}", context());
            same_id(e.id, g.id, "clip");
            assert_eq!(e.link.is_some(), g.link.is_some(), "link{}", context());
            if let (Some(e), Some(g)) = (e.link, g.link) {
                same_id(e, g, "link");
            }
        }
        for (e, g) in e.cuts.iter().zip(&g.cuts) {
            assert_eq!(e.spec, g.spec, "{}", context());
            same_id(e.id, g.id, "transition");
            same_id(e.from, g.from, "outgoing clip");
            same_id(e.to, g.to, "incoming clip");
        }
    }
}

// ---- Checks after each step ----

/// How far a clip's picture or sound lies from where its media would put it, unless that is
/// too fine a fraction to say.
fn offset(c: &C) -> Option<Time> {
    if_it_fits(|| c.start - c.src.scale(c.speed.recip().unwrap()))
}

/// Clips linked before and after an edit still line up as they did, unless it named one of
/// them alone or put something in between them. Titles and colors play no file they could be
/// out of step with: at another frame rate each moves to its own nearest frame.
fn assert_in_sync(edit: &Edit, old: &Model, new: &Model) {
    let new_rate = matches!(
        edit,
        Edit::SetFrameRate { .. } | Edit::ChooseFrameRate { .. }
    );
    let inserted = match edit {
        Edit::Insert { at, .. }
        | Edit::PlaceGenerator {
            placement: Placement::Insert(at),
            ..
        }
        | Edit::Paste {
            placement: Placement::Insert(at),
            ..
        } => Some(*at),
        _ => None,
    };
    let apart = |a: &C, b: &C| inserted.is_some_and(|at| a.end() <= at && b.start >= at);
    let alone: Vec<u64> = match edit {
        Edit::Trim {
            clip, with_linked, ..
        }
        | Edit::RippleTrim {
            clip, with_linked, ..
        }
        | Edit::Slip {
            clip, with_linked, ..
        }
        | Edit::Slide {
            clip, with_linked, ..
        }
        | Edit::Move {
            clip, with_linked, ..
        }
        | Edit::SetSpeed {
            clip, with_linked, ..
        } if !with_linked => {
            vec![clip.0]
        }
        _ => Vec::new(),
    };
    let mut groups: HashMap<(u64, u64), Vec<(&C, &C)>> = HashMap::new();
    for now in new.tracks.iter().flat_map(|t| &t.clips) {
        let Ok((ti, ci)) = old.find(now.id) else {
            continue;
        };
        let was = &old.tracks[ti].clips[ci];
        if let (Some(before), Some(after)) = (was.link, now.link)
            && !alone.contains(&now.id)
            && !(new_rate && now.generator.is_some())
        {
            let group = groups.entry((before, after)).or_default();
            for (was_a, a) in group.iter() {
                if was_a.media == was.media
                    && was_a.speed == was.speed
                    && a.speed == now.speed
                    && offset(was_a) == offset(was)
                    && !apart(was_a, was)
                    && !apart(was, was_a)
                {
                    let ids = (a.id, now.id);
                    let (first, second) = (offset(a), offset(now));
                    let same = first == second || first.is_none() || second.is_none();
                    assert!(
                        same,
                        "linked clips {ids:?} lost sync: {first:?}, {second:?}"
                    );
                }
            }
            group.push((was, now));
        }
    }
}

/// Times worth asking about: at and beside every edge and transition, and anywhere.
fn moments(rng: &mut Rng, m: &Model, count: usize) -> Vec<Time> {
    let mut edges = vec![Time::ZERO];
    for track in &m.tracks {
        edges.extend(track.clips.iter().flat_map(|c| [c.start, c.end()]));
        for x in &track.cuts {
            let (ti, ci) = m.find(x.from).unwrap();
            let (span, turn) = x.span(m.tracks[ti].clips[ci].end(), m.rate);
            edges.extend([span.start, turn, span.end]);
        }
    }
    let near = [t(0, 1), t(0, 1), t(1, 48000), t(-1, 48000), t(1, 7)];
    let times = (0..count).map(|_| match rng.chance(75) {
        true => rng.pick(&edges).unwrap() + rng.one_of(near),
        false => t(rng.below(40 * 48000) as i64, 48000).into(),
    });
    times.collect()
}

fn active(m: &Model, kind: TrackKind) -> impl DoubleEndedIterator<Item = &T> {
    let solo = m.tracks.iter().any(|t| t.kind == kind && t.flags.solo);
    let tracks = m.tracks.iter().filter(move |t| t.kind == kind);
    tracks.filter(move |t| !t.flags.muted && (!solo || t.flags.solo))
}

/// How far `time` is through `ramp`, 0 to 1.
fn through(ramp: &Range<Time>, time: Time) -> f64 {
    if time >= ramp.end {
        return 1.0;
    }
    let part = (time - ramp.start).as_secs_f64() / (ramp.end - ramp.start).as_secs_f64();
    part.max(0.0)
}

fn opacity(track: &T, c: &C, time: Time) -> f64 {
    let o = Opacity::from_operations(&c.ops);
    let mut value = o.value;
    let (fade_in, fade_out) = (Time::from(o.fade_in), Time::from(o.fade_out));
    if fade_in > Time::ZERO && !track.cuts.iter().any(|x| x.to == c.id) {
        value *= through(&(c.start..c.start + fade_in.min(c.len)), time);
    }
    if fade_out > Time::ZERO && !track.cuts.iter().any(|x| x.from == c.id) {
        value *= 1.0 - through(&(c.end() - fade_out.min(c.len)..c.end()), time);
    }
    value
}

/// The picture at `time` is, track by track from the top, the clip there or the transition
/// running there, down to the first layer that hides the rest.
fn check_picture(seq: &Sequence, m: &Model, time: Time) {
    let composite = seq.composite_at(time.into());
    let mut layers = composite.layers.iter();
    let mut covered = false;
    for track in active(m, TrackKind::Video).rev() {
        let Some(i) = track
            .clips
            .iter()
            .position(|c| c.start <= time && time < c.end())
        else {
            continue;
        };
        if covered {
            break;
        }
        let running = track.cuts.iter().find_map(|x| {
            let from = track.clips.iter().position(|c| c.id == x.from).unwrap();
            let (span, turn) = x.span(track.clips[from].end(), m.rate);
            span.contains(&time).then_some((x, from, span, turn))
        });
        let shown = match &running {
            Some((_, from, ..)) => &track.clips[*from..from + 2],
            None => &track.clips[i..=i],
        };
        let layer = layers
            .next()
            .unwrap_or_else(|| panic!("no layer of {}", track.id));
        assert_eq!(layer.track.0, track.id);
        assert_eq!(layer.clips().count(), shown.len(), "{layer:?}");
        let mut hides = true;
        for (got, c) in layer.clips().zip(shown) {
            let value = opacity(track, c, time);
            assert_eq!((got.clip.0, got.speed), (c.id, c.speed));
            assert_eq!(got.source_time, c.src + (time - c.start).scale(c.speed));
            assert!(
                (f64::from(got.opacity) - value).abs() < 1e-6,
                "{got:?} {value}"
            );
            hides &= got.opacity >= 1.0
                && match (&c.generator, got.source) {
                    (None, ClipSource::Media(media)) => media == c.media,
                    (Some(g), ClipSource::Generator(got)) => got == g && g.is_opaque(),
                    _ => panic!("{got:?} shows another source"),
                };
        }
        assert_eq!(layer.opaque, hides, "{layer:?}");
        match (&layer.content, running) {
            (LayerContent::Clip(_), None) => {}
            (LayerContent::Transition(got), Some((x, _, span, turn))) => {
                let length = x.spec.duration.seconds();
                let at = |time: Time| (time - span.start).seconds() / length;
                assert_eq!((got.transition.0, got.kind), (x.id, &x.spec.kind));
                assert_eq!(got.progress, at(time));
                let dip = matches!(
                    x.spec.kind,
                    TransitionKind::DipToBlack | TransitionKind::DipToWhite
                );
                assert_eq!(got.turn, if dip { at(turn) } else { Rational::new(1, 2) });
                let (a, b) = got.weights();
                assert!((0.0..=1.0).contains(&a) && (0.0..=1.0).contains(&b));
                assert!(dip || (a + b - 1.0).abs() < 1e-6);
                assert!(
                    !dip || time != turn || (a, b) == (0.0, 0.0),
                    "{a} {b} at the turn"
                );
            }
            _ => panic!("{layer:?} at {time:?}"),
        }
        covered = layer.opaque;
    }
    assert_eq!(layers.next(), None, "a layer nothing accounts for");
    assert_eq!(composite.is_covered(), covered);
}

/// What track `track` sounds like at `time`: the clips heard, where in their source, how loud.
fn heard(track: &T, rate: FrameRate, time: Time) -> Vec<(u64, Time, f64)> {
    let mut out = Vec::new();
    for c in &track.clips {
        let g = Gain::from_operations(&c.ops);
        let mut span = c.start..c.end();
        let mut rise = c.start..c.start + Time::from(g.fade_in).min(c.len);
        let mut fall = c.end() - Time::from(g.fade_out).min(c.len)..c.end();
        for x in &track.cuts {
            let dip = x.spec.kind.is_dip();
            if x.to == c.id {
                let (s, turn) = x.span(c.start, rate);
                rise = if dip { turn } else { s.start }..s.end;
                span.start = rise.start;
            }
            if x.from == c.id {
                let (s, turn) = x.span(c.end(), rate);
                fall = s.start..if dip { turn } else { s.end };
                span.end = fall.end;
            }
        }
        if span.contains(&time) {
            let mut gain = 10_f64.powf(g.db / 20.0);
            gain *= (through(&rise, time) * FRAC_PI_2).sin();
            // A fall of no length never starts inside the clip.
            gain *= ((1.0 - through(&fall, time)) * FRAC_PI_2).sin();
            out.push((c.id, c.src + (time - c.start).scale(c.speed), gain));
        }
    }
    out
}

/// The sound in `range` is what each audible track sounds like at every moment of it, and
/// asking for it in two pieces gives the same.
fn check_sound(seq: &Sequence, m: &Model, range: Range<Time>, at: &[Time]) {
    let plain = |r: &Range<Time>| r.start.into()..r.end.into();
    let all = seq.audio_parts(fc_core::Time::ZERO..seq.duration());
    assert_eq!(seq.has_sound(), !all.is_empty());
    let mut parts = Vec::new();
    seq.audio_parts_into(plain(&range), &mut parts);
    for p in &parts {
        assert!(range.start <= p.timeline.start && p.timeline.end <= range.end);
        assert!(p.timeline.start < p.timeline.end, "{p:?}");
        let length = (Time::from(p.timeline.end) - p.timeline.start).scale(p.speed);
        assert_eq!(Time::from(p.source.end) - p.source.start, length, "{p:?}");
    }
    let inside = at.iter().filter(|&time| range.contains(time));
    for &time in inside
        .chain([&range.start])
        .filter(|_| range.start < range.end)
    {
        let mut got = parts.iter().filter(|p| p.timeline.contains(&time));
        for track in active(m, TrackKind::Audio) {
            for (clip, source, gain) in heard(track, m.rate, time) {
                let p = got
                    .next()
                    .unwrap_or_else(|| panic!("{clip} is silent at {time:?}"));
                assert_eq!((p.track.0, p.clip.0), (track.id, clip), "at {time:?}");
                let from = (time - p.timeline.start).scale(p.speed);
                assert_eq!(from + p.source.start, source);
                let level = f64::from(p.envelope.gain_at(time.into()));
                assert!((level - gain).abs() < 1e-5, "{level} for {gain}: {p:?}");
            }
        }
        assert_eq!(got.next(), None, "nothing should sound at {time:?}");
    }
    if let Some(&middle) = at.iter().find(|&time| range.contains(time)) {
        let mut halves = seq.audio_parts(plain(&(range.start..middle)));
        halves.extend(seq.audio_parts(plain(&(middle..range.end))));
        let sum = |parts: &[fc_timeline::AudioPart]| {
            let mut total: HashMap<ClipId, Time> = HashMap::new();
            for p in parts {
                *total.entry(p.clip).or_default() += Time::from(p.timeline.end) - p.timeline.start;
            }
            total
        };
        assert_eq!(sum(&halves), sum(&parts), "cut at {middle:?}");
    }
    // Every transition a cut and every level full: the plain clips.
    let mut clips = seq.audible(plain(&range)).into_iter();
    for track in active(m, TrackKind::Audio) {
        for c in &track.clips {
            let (start, end) = (c.start.max(range.start), c.end().min(range.end));
            if start < end {
                let got = clips.next().expect("an audible clip");
                assert_eq!((got.clip.0, got.timeline), (c.id, plain(&(start..end))));
                assert_eq!(got.source.start, c.src + (start - c.start).scale(c.speed));
            }
        }
    }
    assert_eq!(clips.next(), None);
}

/// `frames` and `frame_range` count the frames that start in a range, one by one.
fn check_frames(seq: &Sequence, m: &Model, a: Time, b: Time) {
    let rate = m.rate;
    let clips = m.tracks.iter().flat_map(|t| &t.clips);
    let end = clips.map(C::end).max().unwrap_or(Time::ZERO);
    assert_eq!(seq.duration(), end);
    let frames = seq.frames();
    assert!(
        frames == 0 || rate.time_of_frame(frames - 1) < end,
        "{frames}"
    );
    assert!(rate.time_of_frame(frames) >= end, "{frames} for {end:?}");
    let (a, b) = (a.min(b), a.max(b).min(a.min(b) + t(3, 1)));
    let range = seq.frame_range(a.into()..b.into());
    let first = a.frame(rate, Rounding::Down) - 2;
    let around = first..first + 400;
    let counted = around.filter(|&n| (a..b).contains(&Time::of_frame(rate, n)));
    let counted: Vec<i64> = counted.collect();
    assert_eq!(range.clone().collect::<Vec<_>>(), counted, "{a:?}..{b:?}");
    let empty = seq.frame_range(b.into()..a.into());
    assert!(empty.is_empty() || a == b, "{empty:?}");
}

/// What `reference` works out, or `None` if it meets times too fine to add up in 64 bits
/// ([`exact`]). Whatever is tested must answer without panicking, so call it outside.
fn if_it_fits<R>(reference: impl FnOnce() -> R) -> Option<R> {
    match catch_unwind(AssertUnwindSafe(reference)) {
        Ok(result) => Some(result),
        Err(panic) => match panic.downcast_ref::<String>() {
            Some(text) if text == exact::TOO_FINE => None,
            _ => resume_unwind(panic),
        },
    }
}

fn check_queries(rng: &mut Rng, seq: &Sequence, m: &Model) {
    let Some(times) = if_it_fits(|| moments(rng, m, 6)) else {
        return;
    };
    let (a, b) = (times[0].min(times[1]), times[0].max(times[1]));
    let (a, b) = (fc_core::Time::from(a), fc_core::Time::from(b));
    for &time in &times {
        seq.composite_at(time.into());
        seq.at(time.into());
    }
    seq.audio_parts(a..b);
    seq.audible(a..b);
    seq.frame_range(a..b);
    if_it_fits(|| compare_queries(seq, m, &times));
}

fn compare_queries(seq: &Sequence, m: &Model, times: &[Time]) {
    for &time in times {
        check_picture(seq, m, time);
        let moment = seq.at(time.into());
        for (kind, layers) in [
            (TrackKind::Video, &moment.video),
            (TrackKind::Audio, &moment.audio),
        ] {
            let there = |t: &T| {
                let c = t.clips.iter().find(|c| c.start <= time && time < c.end())?;
                let source = c.src + (time - c.start).scale(c.speed);
                c.generator.is_none().then_some((t.id, c.id, source))
            };
            let mut expected: Vec<_> = active(m, kind).filter_map(there).collect();
            if kind == TrackKind::Video {
                expected.reverse();
            }
            let got = layers
                .iter()
                .map(|l| (l.track.0, l.clip.0, l.source_time.into()));
            assert_eq!(got.collect::<Vec<_>>(), expected, "at {time:?}");
        }
    }
    let (a, b) = (times[0].min(times[1]), times[0].max(times[1]));
    check_sound(seq, m, a..b, times);
    check_sound(seq, m, a..a + t(1024, 48000), times);
    check_frames(seq, m, times[2], times[3]);
}

// ---- The run ----

/// How often each kind of edit was applied and refused.
type Seen = BTreeMap<String, (u32, u32)>;

/// What an edit should do.
enum Expected {
    Model(Checked<Model>),
    /// Of a batch: exactly what its edits do in turn.
    InTurn(Result<(Sequence, Created), EditError>),
    /// The model can't say; the edit may well be refused with [`EditError::Overflow`].
    Unknown,
}

/// Applies `edit` and checks its result, its preview and its refusal against the model.
fn check_edit(p: &mut Project, index: usize, edit: &Edit) -> Result<Created, EditError> {
    let before = p.sequences().to_vec();
    let (revision, undo) = (p.revision(), p.undo_label());
    let old = Model::from(&before[index]);
    let expected = match edit {
        // Applied one by one, each checked, or refused as the first refused.
        Edit::Batch { edits } => {
            let mut one_by_one = p.clone();
            let mut all = Created::default();
            let mut refused = None;
            for edit in edits {
                match check_edit(&mut one_by_one, index, edit) {
                    Ok(created) => {
                        all.clips.extend(created.clips);
                        all.track = created.track.or(all.track);
                        all.transitions.extend(created.transitions);
                        all.removed_transitions.extend(created.removed_transitions);
                    }
                    Err(e) => {
                        refused = Some(e);
                        break;
                    }
                }
            }
            Expected::InTurn(match refused {
                Some(e) => Err(e),
                None => Ok((one_by_one.sequences()[index].clone(), all)),
            })
        }
        _ => match if_it_fits(|| old.after(edit, p.media())) {
            Some(expected) => Expected::Model(expected),
            None => Expected::Unknown,
        },
    };

    let preview = p.preview(index, edit);
    let result = p.apply(index, edit.clone());
    match &result {
        Ok(created) => assert_eq!(preview, Ok((p.sequences()[index].clone(), created.clone()))),
        Err(e) => assert_eq!(preview, Err(e.clone())),
    }
    let after = p.sequences();
    if result.is_err() || after == before {
        assert_eq!(after, before, "a refused edit changed something");
        assert_eq!((p.revision(), p.undo_label()), (revision, undo));
    } else {
        assert_eq!(p.revision(), revision + 1);
        assert_eq!(p.redo_label(), None);
    }
    assert_eq!(after[1 - index], before[1 - index]);
    assert_invariants(&after[index]);

    let got = Model::from(&after[index]);
    match (expected, &result) {
        (Expected::InTurn(expected), result) => {
            let result = result.clone().map(|c| (after[index].clone(), c));
            assert_eq!(result, expected, "a batch is not its edits in turn");
        }
        (Expected::Unknown, _) | (_, Err(EditError::Overflow)) => {}
        (Expected::Model(Err(_)), Err(_)) => {}
        (Expected::Model(Err(why)), Ok(_)) => panic!(
            "applied, though it should be refused: {why}\n  before\n{}  after\n{}",
            old.show(),
            got.show()
        ),
        (Expected::Model(Ok(expected)), Err(e)) => panic!(
            "refused, though nothing is wrong: {e}\n  before\n{}  expected\n{}",
            old.show(),
            expected.show()
        ),
        (Expected::Model(Ok(mut expected)), Ok(created)) => {
            let level = match edit {
                Edit::SetOpacity { clip, opacity } => {
                    assert_eq!(after[index].clip(*clip).unwrap().opacity(), *opacity);
                    Some(*clip)
                }
                Edit::SetGain { clip, gain } => {
                    assert_eq!(after[index].clip(*clip).unwrap().gain(), *gain);
                    Some(*clip)
                }
                _ => None,
            };
            if let Some(clip) = level {
                // Which operation holds the level is this build's own business.
                let ops = |s: &Sequence| s.clip(clip).unwrap().operations.to_vec();
                let others = |mut ops: Vec<Operation>| {
                    let levels = [Opacity::KIND, Gain::KIND];
                    ops.retain(|o| o.version != 1 || !levels.contains(&&*o.kind));
                    ops
                };
                assert_eq!(others(ops(&before[index])), others(ops(&after[index])));
                expected.clip(clip.0).ops = ops(&after[index]);
            }
            assert_same(&expected, &got, &old.ids());
            assert_in_sync(edit, &old, &got);
            check_created(created, &old, &got);
        }
    }
    result
}

/// `created` lists what the edit made and which transitions it removed.
fn check_created(created: &Created, old: &Model, new: &Model) {
    let transitions = |m: &Model| -> HashSet<u64> {
        let cuts = m.tracks.iter().flat_map(|t| &t.cuts);
        cuts.map(|x| x.id).collect()
    };
    let clips = |m: &Model| -> HashSet<u64> {
        let clips = m.tracks.iter().flat_map(|t| &t.clips);
        clips.map(|c| c.id).collect()
    };
    let (was, now) = (transitions(old), transitions(new));
    let listed = |ids: &[fc_timeline::TransitionId]| {
        let set: HashSet<u64> = ids.iter().map(|id| id.0).collect();
        assert_eq!(set.len(), ids.len(), "one listed twice: {ids:?}");
        set
    };
    assert_eq!(listed(&created.transitions), &now - &was);
    assert_eq!(listed(&created.removed_transitions), &was - &now);
    let made = &clips(new) - &clips(old);
    assert!(created.clips.iter().all(|id| made.contains(&id.0)));
    assert_eq!(created.clips.is_empty(), made.is_empty());
}

/// A name for the kind of `edit`.
fn kind(edit: &Edit) -> String {
    let text = format!("{edit:?}");
    text.split(' ').next().unwrap_or_default().to_owned()
}

/// Points sources at other files or takes some out, sometimes ones that aren't there or that
/// clips use, and says whether that made an undo step.
fn change_media(rng: &mut Rng, p: &mut Project, log: &mut Vec<String>) -> bool {
    let mut listed: Vec<MediaId> = p.media().iter().map(|m| m.id()).collect();
    listed.push(MediaId(999));
    let ids: Vec<MediaId> = (0..rng.below(4))
        .map(|_| rng.pick(&listed).unwrap())
        .collect();
    let distinct: HashSet<MediaId> = ids.iter().copied().collect();
    let known = ids.iter().all(|&id| p.media_ref(id).is_some());
    let mut expected = p.media().to_vec();
    if rng.chance(70) {
        let new = |id: &MediaId| {
            let mut m = p.media_ref(*id).or(p.media().first())?.clone();
            m.path = format!("moved/{}", rng.below(3)).into();
            Some(m)
        };
        let new: Vec<MediaRef> = ids.iter().filter_map(new).collect();
        log.push(format!("update media {new:?}"));
        let distinct: HashSet<MediaId> = new.iter().map(|m| m.id()).collect();
        for m in &new {
            *expected.iter_mut().find(|e| e.id() == m.id()).unwrap() = m.clone();
        }
        let changed = expected != p.media();
        match p.update_media("Relink", new.clone()) {
            Ok(done) => {
                assert_eq!((distinct.len(), changed), (new.len(), done));
                assert_eq!(p.media(), expected);
                done
            }
            Err(e) => {
                assert!(distinct.len() < new.len(), "{e}");
                false
            }
        }
    } else {
        log.push(format!("remove media {ids:?}"));
        let clips = p.sequences().iter().flat_map(|s| s.tracks());
        let used = clips
            .flat_map(|t| t.clips())
            .any(|c| ids.contains(&c.media));
        expected.retain(|m| !distinct.contains(&m.id()));
        match p.remove_media("Remove", &ids) {
            Ok(done) => {
                assert!(known && !used && done != ids.is_empty(), "{ids:?}");
                assert_eq!(p.media(), expected);
                done
            }
            Err(e) => {
                assert!(!known || used, "{e}");
                false
            }
        }
    }
}

/// Sequences and media, everything undo brings back.
type State = (Vec<Sequence>, Vec<MediaRef>);

/// Runs `steps` and counts in `seen` how often each kind of edit was applied and refused.
fn run(seed: u64, steps: &[u64], log: &mut Vec<String>, seen: &RefCell<Seen>) {
    let mut p = fuzz::project(&mut Rng::new(seed));
    p.set_undo_limit(usize::MAX);
    let ids = |p: &Project| -> HashSet<u64> {
        let all = p.sequences().iter();
        all.flat_map(|s| Model::from(s).ids()).collect()
    };
    let mut ever = ids(&p);
    ever.extend(p.media().iter().map(|m| m.id().0));
    // The states undo and redo must bring back, exactly.
    let state = |p: &Project| -> State { (p.sequences().to_vec(), p.media().to_vec()) };
    let (mut past, mut future): (Vec<State>, Vec<State>) = (vec![], vec![]);
    for &step in steps {
        let mut rng = Rng::new(step);
        let now = state(&p);
        let index = usize::from(rng.chance(15));
        match rng.below(100) {
            0..=5 => {
                log.push("undo".into());
                if let Some(before) = past.pop() {
                    assert!(p.undo());
                    assert_eq!(state(&p), before);
                    future.push(now);
                }
            }
            6..=10 => {
                log.push("redo".into());
                assert_eq!(p.redo(), !future.is_empty());
                if let Some(after) = future.pop() {
                    assert_eq!(state(&p), after);
                    past.push(now);
                }
            }
            11 | 12 => {
                log.push("save and load".into());
                let json = p.to_json().unwrap();
                let loaded = Project::from_json(&json).unwrap();
                assert_eq!(loaded.dropped_transitions(), []);
                assert_eq!((loaded.id(), loaded.media()), (p.id(), p.media()));
                assert_eq!(loaded.sequences(), p.sequences());
                assert_eq!(loaded.to_json().unwrap(), json);
            }
            13 | 14 => {
                if change_media(&mut rng, &mut p, log) {
                    past.push(now);
                    future.clear();
                } else {
                    assert_eq!(state(&p), now);
                }
            }
            _ => {
                let edit = fuzz::edit(&mut rng, &p, &now.0[index]);
                log.push(format!("{index}: {edit:?}"));
                let applied = check_edit(&mut p, index, &edit).is_ok();
                let mut seen = seen.borrow_mut();
                let counts = seen.entry(kind(&edit)).or_default();
                if applied {
                    counts.0 += 1;
                } else {
                    counts.1 += 1;
                }
                if applied && p.sequences() != now.0 {
                    past.push(now);
                    future.clear();
                    let old = past.last().unwrap();
                    let old: HashSet<u64> =
                        old.0.iter().flat_map(|s| Model::from(s).ids()).collect();
                    for id in &ids(&p) - &old {
                        assert!(ever.insert(id), "ID {id} was used before");
                    }
                }
            }
        }
        let seq = &p.sequences()[index];
        check_queries(&mut rng, seq, &Model::from(seq));
    }
    let last = state(&p);
    for before in past.iter().rev() {
        assert!(p.undo());
        assert_eq!(state(&p), *before);
    }
    for after in past.iter().skip(1).chain([&last]).take(past.len()) {
        assert!(p.redo());
        assert_eq!(state(&p), *after);
    }
}

#[test]
fn random_edits_match_a_simple_model() {
    let seen = RefCell::default();
    let seeds = fuzz::seeds(24);
    for &seed in &seeds {
        fuzz::check_steps(seed, 250, |seed, steps, log| run(seed, steps, log, &seen));
    }
    // The runs mean something only if they try everything: each kind of edit was applied and,
    // where it can be, refused.
    let seen = seen.into_inner();
    if seeds.len() > 1 {
        assert_eq!(seen.len(), 32, "{seen:?}");
        for (kind, (applied, refused)) in &seen {
            assert!(*applied > 0, "{kind} was never applied: {seen:?}");
            let always = ["AddTrack", "RenameTrack", "SetTrackFlags"].contains(&&**kind);
            assert!(*refused > 0 || always, "{kind} was never refused: {seen:?}");
        }
    }
}
