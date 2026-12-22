//! Opacity, gain and fades: which clips a level control acts on, what it shows for several of
//! them, and the edits it makes. The rows are drawn in `ui/level_rows.rs`.
//!
//! A title's fades are part of its description (`fc-titles`), so the same fade shows in the
//! Title tab, in the Cut tab and on the clip; every other clip keeps its fades with its opacity
//! or its gain.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use fc_core::{ClipId, FrameRate, Rational, Rounding, Time, TrackId};
use fc_timeline::{Clip, Edge, Edit, Gain, Opacity, Sequence, Track, TrackKind};
use gpui::{Bounds, Context, Pixels, Window};

use crate::timecode::{copy_time, nominal_fps};
use crate::titles::{self, editable_title, title_generator};
use crate::ui::fades::FadeHandles;
use crate::ui::value_field::{ValueSpec, parse_number};
use crate::workspace::{ViewerMode, Workspace, one_step};

/// The slider's range; a typed gain may go lower (the sound is all but gone by −48 dB).
pub const GAIN_SLIDER_MIN: f64 = -48.0;
const GAIN_MIN: f64 = -96.0;

/// One level control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LevelField {
    /// Percent.
    Opacity,
    /// Frames; of the picture.
    VideoFadeIn,
    VideoFadeOut,
    /// Decibels.
    Gain,
    /// Frames; of the sound.
    AudioFadeIn,
    AudioFadeOut,
}

impl LevelField {
    pub const VIDEO: [LevelField; 3] = [
        LevelField::Opacity,
        LevelField::VideoFadeIn,
        LevelField::VideoFadeOut,
    ];

    pub fn kind(self) -> TrackKind {
        match self {
            LevelField::Opacity | LevelField::VideoFadeIn | LevelField::VideoFadeOut => {
                TrackKind::Video
            }
            LevelField::Gain | LevelField::AudioFadeIn | LevelField::AudioFadeOut => {
                TrackKind::Audio
            }
        }
    }

    /// The edge a fade is at; `None` for opacity and gain.
    pub fn edge(self) -> Option<Edge> {
        match self {
            LevelField::VideoFadeIn | LevelField::AudioFadeIn => Some(Edge::In),
            LevelField::VideoFadeOut | LevelField::AudioFadeOut => Some(Edge::Out),
            LevelField::Opacity | LevelField::Gain => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LevelField::Opacity => "Opacity",
            LevelField::Gain => "Gain",
            LevelField::VideoFadeIn | LevelField::AudioFadeIn => "Fade in",
            LevelField::VideoFadeOut | LevelField::AudioFadeOut => "Fade out",
        }
    }

    /// Where `value` sits on the slider, 0 to 1.
    pub fn fraction(self, value: f64) -> f64 {
        let (min, max) = self.slider_range();
        ((value - min) / (max - min)).clamp(0.0, 1.0)
    }

    /// The value at `fraction` of the slider, on the field's step.
    pub fn at_fraction(self, fraction: f64) -> f64 {
        let (min, max) = self.slider_range();
        let step = self.step();
        let value = min + fraction.clamp(0.0, 1.0) * (max - min);
        ((value / step).round() * step * 1e6).round() / 1e6
    }

    fn slider_range(self) -> (f64, f64) {
        match self {
            LevelField::Gain => (GAIN_SLIDER_MIN, Gain::MAX_DB),
            // Fades have no slider; percent otherwise.
            _ => (0.0, 100.0),
        }
    }

    fn step(self) -> f64 {
        match self {
            LevelField::Gain => 0.1,
            _ => 1.0,
        }
    }

    /// `60%`, `+3.0 dB`, `0:12`.
    pub fn text(self, value: f64, rate: FrameRate) -> String {
        match self {
            LevelField::Opacity => format!("{}%", decimals(value, 0, 1)),
            LevelField::Gain => gain_text(value),
            _ => copy_time(frames_to_time(value, rate), rate),
        }
    }

    /// Reads a typed value back.
    pub fn parse(self, text: &str, rate: FrameRate) -> Option<f64> {
        match self {
            LevelField::Opacity | LevelField::Gain => parse_number(text),
            _ => parse_frames(text, rate),
        }
    }
}

/// `value` with `least` decimals, more (up to `most`) only when it has them.
fn decimals(value: f64, least: usize, most: usize) -> String {
    let mut text = format!("{value:.most$}");
    let keep = text.find('.').map_or(
        text.len(),
        |dot| {
            if least == 0 { dot } else { dot + 1 + least }
        },
    );
    while text.len() > keep && (text.ends_with('0') || text.ends_with('.')) {
        text.pop();
    }
    text
}

/// `+3.0 dB`, `0.0 dB`, `−6.25 dB`.
pub fn gain_text(db: f64) -> String {
    let text = decimals(db.abs(), 1, 2);
    let zero = text.chars().all(|c| matches!(c, '0' | '.'));
    let sign = match db {
        _ if zero => "",
        d if d > 0.0 => "+",
        _ => "\u{2212}",
    };
    format!("{sign}{text} dB")
}

/// What a clip on the timeline says about its level: its opacity below 100 %, its gain when
/// it has one.
pub fn badge(clip: &Clip, kind: TrackKind) -> Option<String> {
    let (field, value) = match kind {
        TrackKind::Video => (LevelField::Opacity, percent(clip.opacity().value)),
        TrackKind::Audio => (LevelField::Gain, clip.gain().db),
    };
    let text = match field {
        LevelField::Gain => gain_text(value),
        _ => format!("{}%", decimals(value, 0, 0)),
    };
    let usual = match field {
        LevelField::Gain => gain_text(0.0),
        _ => "100%".into(),
    };
    (text != usual).then_some(text)
}

/// Reads a duration: `1:12` (seconds and frames), `12` or `12f` (frames), `0.5s` (seconds).
pub fn parse_frames(text: &str, rate: FrameRate) -> Option<f64> {
    let t = text.trim().to_lowercase();
    let digits = |s: &str| -> Option<i64> {
        (!s.is_empty() && s.len() <= 9 && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse().ok())
            .flatten()
    };
    if let Some((seconds, frames)) = t.split_once([':', ';']) {
        let seconds = if seconds.is_empty() {
            0
        } else {
            digits(seconds)?
        };
        return Some((seconds * nominal_fps(rate) + digits(frames)?) as f64);
    }
    if let Some(seconds) = t.strip_suffix('s') {
        let seconds = parse_number(seconds).filter(|s| (0.0..=1e6).contains(s))?;
        return Some((seconds * rate.as_f64()).round());
    }
    let frames = t.strip_suffix('f').unwrap_or(&t);
    digits(frames.trim()).map(|f| f as f64)
}

fn frames_to_time(frames: f64, rate: FrameRate) -> Time {
    // Frame counts here are bounded by a clip's length, far inside an i64.
    rate.time_of_frame(frames.round() as i64)
}

fn time_to_frames(time: Time, rate: FrameRate) -> f64 {
    (time.seconds() * rate.as_rational()).to_f64()
}

/// The clips of `selected` a field acts on. Sound fields also reach the sound linked to a
/// selected picture, so selecting a shot is enough to set its level.
pub fn targets(seq: &Sequence, selected: &[ClipId], kind: TrackKind) -> Vec<ClipId> {
    let on_kind = |id: ClipId| seq.track_of(id).is_some_and(|t| t.kind() == kind);
    let mut out: Vec<ClipId> = Vec::new();
    for &id in selected {
        if on_kind(id) {
            if !out.contains(&id) {
                out.push(id);
            }
        } else if kind == TrackKind::Audio {
            for partner in seq.linked(id) {
                if on_kind(partner) && !out.contains(&partner) {
                    out.push(partner);
                }
            }
        }
    }
    out
}

/// A clip's fades as they are played: neither is longer than the clip. Trims shorten the clip
/// and leave its fades, so the two may overlap; both play then, as they show here. `None` for a
/// title this build can't read.
pub fn fades(clip: &Clip, kind: TrackKind) -> Option<(Time, Time)> {
    let (fade_in, fade_out) = match (kind, &clip.generator) {
        (TrackKind::Audio, _) => {
            let g = clip.gain();
            (g.fade_in, g.fade_out)
        }
        (TrackKind::Video, Some(g)) if g.is_title() => {
            let spec = editable_title(clip)?;
            (spec.fade_in, spec.fade_out)
        }
        (TrackKind::Video, _) => {
            let o = clip.opacity();
            (o.fade_in, o.fade_out)
        }
    };
    let fit = |fade: Time| fade.max(Time::ZERO).min(clip.duration);
    Some((fit(fade_in), fit(fade_out)))
}

/// How long the fade at `edge` can get in a clip of `duration` with these fades: up to the
/// other one. Where a trim made them overlap, the other gives way, so up to the whole clip.
fn longest_fade((fade_in, fade_out): (Time, Time), edge: Edge, duration: Time) -> Time {
    if fade_in > duration - fade_out {
        return duration;
    }
    match edge {
        Edge::In => duration - fade_out,
        Edge::Out => duration - fade_in,
    }
}

/// `fades` of a clip of `duration` with the one at `edge` made `length` long, as far as it can
/// get. The two fit the clip, as the model asks of fades it saves.
pub fn with_fade(fades: (Time, Time), edge: Edge, length: Time, duration: Time) -> (Time, Time) {
    let length = length
        .max(Time::ZERO)
        .min(longest_fade(fades, edge, duration));
    match edge {
        Edge::In => (length, fades.1.min(duration - length)),
        Edge::Out => (fades.0.min(duration - length), length),
    }
}

/// The fades a new clip of this sort has: titles fade, everything else cuts.
fn default_fades(clip: &Clip) -> (Time, Time) {
    if clip.generator.as_ref().is_some_and(|g| g.is_title()) {
        let new = titles::new_title(Default::default(), &Default::default());
        let half = Time::from_seconds(clip.duration.seconds() * Rational::new(1, 2));
        (new.fade_in.min(half), new.fade_out.min(half))
    } else {
        (Time::ZERO, Time::ZERO)
    }
}

/// The edit that gives `clip` these fades, keeping its opacity or gain. `None` when nothing
/// changes or its title can't be read.
pub fn set_fades(clip: &Clip, kind: TrackKind, fade_in: Time, fade_out: Time) -> Option<Edit> {
    match (kind, &clip.generator) {
        (TrackKind::Audio, _) => gain_edit(
            clip,
            Gain {
                fade_in,
                fade_out,
                ..clip.gain()
            },
        ),
        (TrackKind::Video, Some(g)) if g.is_title() => {
            let mut spec = editable_title(clip)?;
            if (spec.fade_in, spec.fade_out) == (fade_in, fade_out) {
                return None;
            }
            (spec.fade_in, spec.fade_out) = (fade_in, fade_out);
            Some(Edit::SetGenerator {
                clip: clip.id,
                generator: title_generator(&spec),
            })
        }
        (TrackKind::Video, _) => opacity_edit(
            clip,
            Opacity {
                fade_in,
                fade_out,
                ..clip.opacity()
            },
        ),
    }
}

fn gain_edit(clip: &Clip, gain: Gain) -> Option<Edit> {
    (gain != clip.gain()).then_some(Edit::SetGain {
        clip: clip.id,
        gain,
    })
}

fn opacity_edit(clip: &Clip, opacity: Opacity) -> Option<Edit> {
    (opacity != clip.opacity()).then_some(Edit::SetOpacity {
        clip: clip.id,
        opacity,
    })
}

/// `clip` with another opacity. Its own fades (unused on titles) are shortened to fit, which
/// the model asks of every level it saves.
fn with_opacity(clip: &Clip, value: f64) -> Option<Edit> {
    let o = clip.opacity();
    if o.value == value {
        return None;
    }
    let fade_in = o.fade_in.min(clip.duration);
    let fade_out = o.fade_out.min(clip.duration - fade_in);
    opacity_edit(clip, Opacity::new(value).with_fades(fade_in, fade_out))
}

fn with_gain(clip: &Clip, db: f64) -> Option<Edit> {
    if clip.gain().db == db {
        return None;
    }
    let (fade_in, fade_out) = fades(clip, TrackKind::Audio)?;
    let fade_out = fade_out.min(clip.duration - fade_in);
    gain_edit(clip, Gain::new(db).with_fades(fade_in, fade_out))
}

/// Why a level can't be changed now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocked {
    /// A transition at the edge does the fading.
    Transition,
    Locked(TrackId),
    /// The title was made by a newer Framecut, or is damaged.
    Title,
}

/// A level control as the inspector shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Level {
    pub spec: ValueSpec,
    /// The first clip's value.
    pub value: f64,
    /// The clips have different values.
    pub mixed: bool,
    /// Something to reset.
    pub changed: bool,
    pub blocked: Option<Blocked>,
}

impl Level {
    /// Whether the row has a value to show at all.
    pub fn has_value(&self) -> bool {
        !matches!(self.blocked, Some(Blocked::Transition | Blocked::Title))
    }
}

fn transition_at(track: &Track, clip: ClipId, edge: Edge) -> bool {
    match edge {
        Edge::In => track.transition_to(clip).is_some(),
        Edge::Out => track.transition_from(clip).is_some(),
    }
}

/// The clips of `targets` that `field` changes: not those whose edge has a transition, unless
/// all have one.
fn acting<'a>(
    seq: &'a Sequence,
    targets: &[ClipId],
    field: LevelField,
) -> Vec<(&'a Track, &'a Clip)> {
    targets
        .iter()
        .filter_map(|&id| Some((seq.track_of(id)?, seq.clip(id)?)))
        .filter(|(t, c)| !field.edge().is_some_and(|e| transition_at(t, c.id, e)))
        .collect()
}

/// `field` over `targets`, or `None` when there is no such clip.
pub fn level(seq: &Sequence, targets: &[ClipId], field: LevelField) -> Option<Level> {
    seq.clip(*targets.first()?)?;
    let rate = seq.frame_rate();
    let spec = |default: f64, min: f64, max: f64, fine: f64| ValueSpec {
        default,
        min,
        max,
        step: field.step(),
        fine,
    };
    let blocked_with = |why: Blocked| {
        Some(Level {
            spec: spec(0.0, 0.0, 0.0, 1.0),
            value: 0.0,
            mixed: false,
            changed: false,
            blocked: Some(why),
        })
    };
    let clips = acting(seq, targets, field);
    if clips.is_empty() {
        return blocked_with(Blocked::Transition);
    }
    let locked = targets
        .iter()
        .filter_map(|id| seq.track_of(*id))
        .find(|t| t.flags().locked)
        .map(|t| Blocked::Locked(t.id()));

    // Every clip's value, its neutral, and the most it can have.
    let mut values: Vec<(f64, f64, f64)> = Vec::with_capacity(clips.len());
    for (_, c) in &clips {
        values.push(match field.edge() {
            None if field == LevelField::Opacity => (percent(c.opacity().value), 100.0, 100.0),
            None => (c.gain().db, 0.0, Gain::MAX_DB),
            Some(edge) => {
                let Some(fades) = fades(c, field.kind()) else {
                    return blocked_with(Blocked::Title);
                };
                let default = default_fades(c);
                let (this, default) = match edge {
                    Edge::In => (fades.0, default.0),
                    Edge::Out => (fades.1, default.1),
                };
                let frames = |t| time_to_frames(t, rate);
                let most = rate.frame_at(longest_fade(fades, edge, c.duration), Rounding::Down);
                (frames(this), frames(default), most as f64)
            }
        });
    }
    let (value, default, _) = values[0];
    let max = values.iter().map(|v| v.2).fold(0.0, f64::max);
    let min = if field == LevelField::Gain {
        GAIN_MIN
    } else {
        0.0
    };
    // A tenth of a frame means nothing.
    let fine = if field.edge().is_some() { 1.0 } else { 0.1 };
    Some(Level {
        spec: spec(default, min, max, field.step() * fine),
        value,
        mixed: values.iter().any(|v| (v.0 - value).abs() > 1e-9),
        changed: values.iter().any(|v| (v.0 - v.1).abs() > 1e-9),
        blocked: locked,
    })
}

/// An opacity in percent, without the noise of 0.29 × 100.
fn percent(value: f64) -> f64 {
    (value * 100.0 * 1e6).round() / 1e6
}

/// Gives every clip of `targets` the same `value`, as one undo step. A fade is as long as
/// asked or as the clip allows next to its other fade. `None` when nothing changes.
pub fn set_level(
    seq: &Sequence,
    targets: &[ClipId],
    field: LevelField,
    value: f64,
) -> Option<Edit> {
    let rate = seq.frame_rate();
    let edits = acting(seq, targets, field)
        .into_iter()
        .filter_map(|(_, c)| match field.edge() {
            None if field == LevelField::Opacity => {
                with_opacity(c, (value / 100.0).clamp(0.0, 1.0))
            }
            None => with_gain(c, value.clamp(GAIN_MIN, Gain::MAX_DB)),
            Some(edge) => {
                let wanted = frames_to_time(value.max(0.0), rate);
                let now = fades(c, field.kind())?;
                let (fade_in, fade_out) = with_fade(now, edge, wanted, c.duration);
                set_fades(c, field.kind(), fade_in, fade_out)
            }
        })
        .collect();
    one_step(edits)
}

/// Puts `fields` of `targets` back to what a new clip has, as one undo step.
pub fn reset_levels(seq: &Sequence, targets: &[ClipId], fields: &[LevelField]) -> Option<Edit> {
    let clips = targets.iter().filter_map(|id| seq.clip(*id));
    let edits = clips
        .flat_map(|c| {
            let mut edits = Vec::new();
            // Opacity and its fades are one operation: written together.
            let mut opacity = c.opacity();
            let mut gain = c.gain();
            let (default_in, default_out) = default_fades(c);
            let is_title = c.generator.as_ref().is_some_and(|g| g.is_title());
            let mut title = fades(c, TrackKind::Video).unwrap_or_default();
            for field in fields {
                match field {
                    LevelField::Opacity => opacity.value = 1.0,
                    LevelField::Gain => gain.db = 0.0,
                    LevelField::VideoFadeIn if is_title => title.0 = default_in,
                    LevelField::VideoFadeOut if is_title => title.1 = default_out,
                    LevelField::VideoFadeIn => opacity.fade_in = Time::ZERO,
                    LevelField::VideoFadeOut => opacity.fade_out = Time::ZERO,
                    LevelField::AudioFadeIn => gain.fade_in = Time::ZERO,
                    LevelField::AudioFadeOut => gain.fade_out = Time::ZERO,
                }
            }
            let kind = fields.first().map_or(TrackKind::Video, |f| f.kind());
            if kind == TrackKind::Audio {
                gain.fade_in = gain.fade_in.min(c.duration);
                gain.fade_out = gain.fade_out.min(c.duration - gain.fade_in);
                edits.extend(gain_edit(c, gain));
                return edits;
            }
            opacity.fade_in = opacity.fade_in.min(c.duration);
            opacity.fade_out = opacity.fade_out.min(c.duration - opacity.fade_in);
            edits.extend(opacity_edit(c, opacity));
            if is_title && fields.iter().any(|f| f.edge().is_some()) {
                let fade_out = title.1.min(c.duration - title.0.min(c.duration));
                edits.extend(set_fades(c, kind, title.0.min(c.duration), fade_out));
            }
            edits
        })
        .collect();
    one_step(edits)
}

/// Raises (or lowers) the gain of each of `targets` by `db`, keeping their differences.
pub fn nudge_gain(seq: &Sequence, targets: &[ClipId], db: f64) -> Option<Edit> {
    let edits = targets
        .iter()
        .filter_map(|id| seq.clip(*id))
        .filter_map(|c| {
            let next = ((c.gain().db + db) * 1e6).round() / 1e6;
            with_gain(c, next.clamp(GAIN_MIN, Gain::MAX_DB))
        })
        .collect();
    one_step(edits)
}

/// Makes the fade at `edge` of each of `clips` end (or start) at `at`: the other fade gives
/// way where the two would overlap. Clips `at` is not inside, and edges with a transition,
/// are left alone.
pub fn fade_to(seq: &Sequence, clips: &[ClipId], edge: Edge, at: Time) -> Option<Edit> {
    let edits = clips
        .iter()
        .filter_map(|&id| Some((seq.track_of(id)?, seq.clip(id)?)))
        .filter(|(t, c)| {
            c.timeline_start < at && at < c.timeline_end() && !transition_at(t, c.id, edge)
        })
        .filter_map(|(t, c)| {
            let (before, after) = (at - c.timeline_start, c.timeline_end() - at);
            let (fade_in, fade_out) = fades(c, t.kind())?;
            match edge {
                Edge::In => set_fades(c, t.kind(), before, fade_out.min(after)),
                Edge::Out => set_fades(c, t.kind(), fade_in.min(before), after),
            }
        })
        .collect();
    one_step(edits)
}

/// Takes away both fades of each of `clips`.
pub fn remove_fades(seq: &Sequence, clips: &[ClipId]) -> Option<Edit> {
    let edits = clips
        .iter()
        .filter_map(|&id| Some((seq.track_of(id)?, seq.clip(id)?)))
        .filter(|(t, c)| fades(c, t.kind()).is_some_and(|f| f != (Time::ZERO, Time::ZERO)))
        .filter_map(|(t, c)| set_fades(c, t.kind(), Time::ZERO, Time::ZERO))
        .collect();
    one_step(edits)
}

/// A level being changed: its value shows in the inspector, on the clips and in the viewer,
/// and becomes one edit on release.
#[derive(Debug, Clone)]
pub struct LevelDrag {
    pub field: LevelField,
    pub clips: Vec<ClipId>,
    pub value: f64,
    /// Whether the pointer moved the value: a click on a mixed value changes nothing.
    moved: bool,
}

/// The inspector's level controls between frames.
#[derive(Debug, Default)]
pub struct LevelEditor {
    pub drag: Option<LevelDrag>,
    /// Slider tracks from the last layout, in window coordinates.
    pub sliders: Rc<RefCell<HashMap<LevelField, Bounds<Pixels>>>>,
    /// The fade handles on the timeline's clips.
    pub handles: FadeHandles,
}

impl LevelEditor {
    /// Forgets what is being dragged, without a trace.
    pub fn drop_drags(&mut self) {
        self.drag = None;
        self.handles.drag = None;
    }
}

impl Workspace {
    /// The clips `field` acts on now.
    fn level_targets(&self, kind: TrackKind) -> Vec<ClipId> {
        targets(self.sequence(), self.selection.clips(), kind)
    }

    /// `field` of the selection as it is shown: the live value while it is dragged.
    pub fn level(&self, field: LevelField) -> Option<Level> {
        // A fade dragged by its handle shows here too.
        let seq = self.live_sequence().unwrap_or_else(|| self.sequence());
        let mut level = level(seq, &self.level_targets(field.kind()), field)?;
        if let Some(d) = self
            .levels
            .drag
            .as_ref()
            .filter(|d| d.field == field && d.moved)
        {
            level.value = d.value;
            level.mixed = false;
        }
        Some(level)
    }

    /// What the row says: `Mixed` for differing values.
    pub fn level_text(&self, field: LevelField, level: &Level) -> String {
        if level.mixed {
            "Mixed".into()
        } else {
            field.text(level.value, self.rate())
        }
    }

    /// Esc: drops the level or the fade being dragged. Returns whether there was one.
    pub fn cancel_level(&mut self, cx: &mut Context<Self>) -> bool {
        if self.end_fade(false, cx) {
            return true;
        }
        if self.levels.drag.is_none() {
            return false;
        }
        self.values.scrub = None;
        self.end_level(false, cx);
        true
    }

    /// Why `field` can't be changed, in the words its tooltip uses.
    pub fn level_blocked_text(&self, blocked: &Blocked) -> String {
        match blocked {
            Blocked::Transition => {
                "This edge has a transition, which replaces the fade.".to_string()
            }
            Blocked::Locked(track) => format!("{} is locked.", self.track_label(*track)),
            Blocked::Title => {
                "This title was made by a newer Framecut and can't be edited here.".to_string()
            }
        }
    }

    /// Starts changing `field`. Says why in the status bar and returns false when it can't be.
    pub fn begin_level(&mut self, field: LevelField, cx: &mut Context<Self>) -> bool {
        let Some(level) = self.level(field) else {
            return false;
        };
        if let Some(blocked) = &level.blocked {
            let why = self.level_blocked_text(blocked);
            self.show_message(why, true, cx);
            return false;
        }
        self.levels.drag = Some(LevelDrag {
            field,
            clips: self.level_targets(field.kind()),
            value: level.value,
            moved: false,
        });
        true
    }

    /// Shows `value` for the level being changed.
    pub fn level_to(&mut self, value: f64, cx: &mut Context<Self>) {
        let Some(d) = &mut self.levels.drag else {
            return;
        };
        if d.moved && d.value == value {
            return;
        }
        (d.value, d.moved) = (value, true);
        let (field, clips) = (d.field, d.clips.clone());
        let edit = set_level(self.sequence(), &clips, field, value);
        self.show_live(edit, cx);
    }

    /// Ends the change: one undo step with `apply`, else as if nothing had happened.
    pub fn end_level(&mut self, apply: bool, cx: &mut Context<Self>) {
        let Some(d) = self.levels.drag.take() else {
            return;
        };
        let edit = (apply && d.moved)
            .then(|| set_level(self.sequence(), &d.clips, d.field, d.value))
            .flatten();
        self.finish_live(edit, cx);
    }

    /// Mouse down on a level slider: it jumps there and follows. A double click resets it.
    pub fn level_slider_down(
        &mut self,
        field: LevelField,
        x: Pixels,
        click_count: usize,
        cx: &mut Context<Self>,
    ) {
        if click_count >= 2 {
            self.end_level(false, cx);
            self.reset_level_fields(&[field], cx);
            return;
        }
        if self.begin_level(field, cx) {
            self.level_slider_move(x, cx);
        }
    }

    pub fn level_slider_move(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let Some(field) = self.levels.drag.as_ref().map(|d| d.field) else {
            return;
        };
        let Some(b) = self.levels.sliders.borrow().get(&field).copied() else {
            return;
        };
        let width = f32::from(b.size.width);
        if width > 0.0 {
            let fraction = f64::from(f32::from(x - b.origin.x) / width);
            self.level_to(field.at_fraction(fraction), cx);
        }
    }

    /// Sets `field` of the selection as one undo step.
    pub fn set_level_value(&mut self, field: LevelField, value: f64, cx: &mut Context<Self>) {
        if self.begin_level(field, cx) {
            let clips = self.levels.drag.take().map(|d| d.clips).unwrap_or_default();
            if let Some(edit) = set_level(self.sequence(), &clips, field, value) {
                self.apply_edit(edit, cx);
            }
        }
    }

    /// Puts `fields` (all of one kind) back, as one undo step.
    pub fn reset_level_fields(&mut self, fields: &[LevelField], cx: &mut Context<Self>) {
        let Some(kind) = fields.first().map(|f| f.kind()) else {
            return;
        };
        let clips = self.level_targets(kind);
        if let Some(edit) = reset_levels(self.sequence(), &clips, fields) {
            self.apply_edit(edit, cx);
        }
    }

    fn change_gain(&mut self, db: f64, cx: &mut Context<Self>) {
        let clips = self.level_targets(TrackKind::Audio);
        if clips.is_empty() {
            self.show_message("Select a clip with sound to set its level", true, cx);
        } else if let Some(edit) = nudge_gain(self.sequence(), &clips, db)
            && self.apply_edit(edit, cx).is_some()
        {
            // Several clips can end at different levels: the first one's is said.
            let now = level(self.sequence(), &clips, LevelField::Gain);
            if let Some(l) = now.filter(|l| !l.mixed) {
                self.show_message(format!("Gain {}", gain_text(l.value)), false, cx);
            }
        }
    }

    pub fn gain_up(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.change_gain(1.0, cx);
    }

    pub fn gain_down(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.change_gain(-1.0, cx);
    }

    fn fade_at_playhead(&mut self, edge: Edge, cx: &mut Context<Self>) {
        let at = self.live_time(ViewerMode::Timeline);
        let clips = self.selection.clips();
        let seq = self.sequence();
        let inside = clips
            .iter()
            .filter_map(|id| seq.clip(*id))
            .any(|c| c.timeline_start < at && at < c.timeline_end());
        if !inside {
            self.show_message(
                "Select a clip and put the playhead inside it to fade it there",
                true,
                cx,
            );
            return;
        }
        if let Some(edit) = fade_to(seq, clips, edge, at) {
            self.apply_edit(edit, cx);
        }
    }

    pub fn fade_in_to_playhead(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.fade_at_playhead(Edge::In, cx);
    }

    pub fn fade_out_from_playhead(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.fade_at_playhead(Edge::Out, cx);
    }

    pub fn remove_fades(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(edit) = remove_fades(self.sequence(), self.selection.clips()) {
            self.apply_edit(edit, cx);
        }
    }

    pub fn reset_opacity(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.reset_level_fields(&[LevelField::Opacity], cx);
    }

    pub fn reset_gain(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.reset_level_fields(&[LevelField::Gain], cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::MediaId;
    use fc_timeline::{Generator, NewClip, Project, TrackFlags, TransitionKind, TransitionSpec};
    use fc_titles::{Template, TitleSpec};

    fn secs(s: i64) -> Time {
        Time::from_secs_int(s)
    }

    fn half() -> Time {
        Time::from_seconds(Rational::new(1, 2))
    }

    struct Fixture {
        project: Project,
        /// Two linked 10 s shots next to each other, picture then sound.
        shots: [(ClipId, ClipId); 2],
    }

    impl Fixture {
        fn new() -> Fixture {
            let mut project = Project::new();
            let media: MediaId = project.add_media("a/A001.mov");
            project.add_sequence("Main", FrameRate::FPS_24);
            let tracks: Vec<TrackId> = [TrackKind::Video, TrackKind::Audio]
                .into_iter()
                .map(|kind| {
                    let edit = Edit::AddTrack { kind, index: None };
                    project.apply(0, edit).unwrap().track.unwrap()
                })
                .collect();
            let mut shot = || {
                let edit = Edit::Append {
                    tracks: tracks.clone(),
                    clip: NewClip::new(media, secs(2), secs(10)),
                };
                let clips = project.apply(0, edit).unwrap().clips;
                (clips[0], clips[1])
            };
            let shots = [shot(), shot()];
            Fixture { project, shots }
        }

        fn seq(&self) -> &Sequence {
            self.project.sequence(0).unwrap()
        }

        fn clip(&self, id: ClipId) -> &Clip {
            self.seq().clip(id).unwrap()
        }

        fn apply(&mut self, edit: Option<Edit>) {
            self.project.apply(0, edit.expect("an edit")).unwrap();
        }

        fn title(&mut self, seconds: i64) -> ClipId {
            let spec = TitleSpec::new(Template::CenteredTitle, ["Morocco"]);
            let edit = titles::placement(
                self.seq(),
                Time::ZERO,
                title_generator(&spec),
                secs(seconds),
            );
            self.project.apply(0, edit).unwrap().clips[0]
        }
    }

    #[test]
    fn sound_controls_reach_the_sound_of_a_selected_picture() {
        let f = Fixture::new();
        let [(v1, a1), (v2, a2)] = f.shots;
        let seq = f.seq();
        assert_eq!(targets(seq, &[v1], TrackKind::Audio), [a1]);
        assert_eq!(targets(seq, &[v1, a1, v2], TrackKind::Audio), [a1, a2]);
        // Never the other way: a selected sound has no opacity.
        assert_eq!(targets(seq, &[a1], TrackKind::Video), []);
        assert_eq!(targets(seq, &[a1, v2], TrackKind::Video), [v2]);
    }

    /// Several clips change together in one undo step, and different values say so.
    #[test]
    fn several_clips_take_one_value_in_one_step() {
        let mut f = Fixture::new();
        let [(v1, a1), (v2, a2)] = f.shots;
        f.apply(set_level(f.seq(), &[v1], LevelField::Opacity, 60.0));
        assert_eq!(f.clip(v1).opacity().value, 0.6);
        let l = level(f.seq(), &[v1, v2], LevelField::Opacity).unwrap();
        assert!(l.mixed && l.changed);
        assert_eq!(l.value, 60.0);

        f.apply(set_level(f.seq(), &[v1, v2], LevelField::Opacity, 60.0));
        assert_eq!(f.clip(v2).opacity().value, 0.6);
        assert!(
            !level(f.seq(), &[v1, v2], LevelField::Opacity)
                .unwrap()
                .mixed
        );
        // Setting what is there already is no edit, so no undo step.
        assert_eq!(
            set_level(f.seq(), &[v1, v2], LevelField::Opacity, 60.0),
            None
        );

        f.apply(set_level(f.seq(), &[a1, a2], LevelField::Gain, -6.5));
        assert_eq!(f.clip(a1).gain().db, -6.5);
        assert_eq!(f.clip(a2).gain().db, -6.5);
        f.project.undo();
        assert_eq!((f.clip(a1).gain().db, f.clip(a2).gain().db), (0.0, 0.0));
    }

    #[test]
    fn values_clamp_to_what_the_model_takes() {
        let mut f = Fixture::new();
        let (v, a) = f.shots[0];
        f.apply(set_level(f.seq(), &[a], LevelField::Gain, 90.0));
        assert_eq!(f.clip(a).gain().db, Gain::MAX_DB);
        f.apply(set_level(f.seq(), &[a], LevelField::Gain, -200.0));
        assert_eq!(f.clip(a).gain().db, GAIN_MIN);
        f.apply(set_level(f.seq(), &[v], LevelField::Opacity, -5.0));
        assert_eq!(f.clip(v).opacity().value, 0.0);
        let l = level(f.seq(), &[a], LevelField::Gain).unwrap();
        assert_eq!((l.spec.min, l.spec.max), (GAIN_MIN, Gain::MAX_DB));
    }

    /// The two fades never overlap: the one being changed stops where the other begins.
    #[test]
    fn fades_stop_at_each_other_and_keep_the_level() {
        let mut f = Fixture::new();
        let (_, a) = f.shots[0];
        f.apply(set_level(f.seq(), &[a], LevelField::Gain, 3.0));
        f.apply(set_level(f.seq(), &[a], LevelField::AudioFadeOut, 48.0));
        let l = level(f.seq(), &[a], LevelField::AudioFadeIn).unwrap();
        assert_eq!(l.spec.max, 8.0 * 24.0);
        f.apply(set_level(f.seq(), &[a], LevelField::AudioFadeIn, 1e6));
        let g = f.clip(a).gain();
        assert_eq!((g.db, g.fade_in, g.fade_out), (3.0, secs(8), secs(2)));
        // Whole frames only: a tenth of a frame rounds away.
        let steps = level(f.seq(), &[a], LevelField::AudioFadeOut).unwrap().spec;
        assert_eq!((steps.step, steps.fine), (1.0, 1.0));
        f.apply(remove_fades(f.seq(), &[a]));
        assert_eq!(f.clip(a).gain(), Gain::new(3.0));
        assert_eq!(remove_fades(f.seq(), &[a]), None);
    }

    /// Fades a trim left longer than the clip don't make every other change fail.
    #[test]
    fn a_clip_trimmed_shorter_than_its_fades_still_takes_levels() {
        let mut f = Fixture::new();
        let (v, a) = f.shots[0];
        f.apply(set_level(f.seq(), &[v], LevelField::VideoFadeIn, 96.0));
        f.apply(set_level(f.seq(), &[v], LevelField::VideoFadeOut, 96.0));
        f.apply(set_level(f.seq(), &[a], LevelField::AudioFadeOut, 96.0));
        f.apply(Some(Edit::Trim {
            clip: v,
            edge: Edge::Out,
            delta: -secs(8),
            with_linked: true,
        }));
        f.apply(set_level(f.seq(), &[v], LevelField::Opacity, 50.0));
        f.apply(set_level(f.seq(), &[a], LevelField::Gain, 1.0));
        assert_eq!(f.clip(v).opacity().value, 0.5);
        assert_eq!(fades(f.clip(v), TrackKind::Video), Some((secs(2), secs(0))));
        assert_eq!(fades(f.clip(a), TrackKind::Audio), Some((secs(0), secs(2))));
    }

    /// A trim can leave two fades that overlap: both play, so both show, and either can be
    /// changed, the other giving way.
    #[test]
    fn fades_a_trim_left_overlapping_show_as_they_play() {
        let mut f = Fixture::new();
        let (_, a) = f.shots[0];
        f.apply(set_level(f.seq(), &[a], LevelField::AudioFadeIn, 96.0));
        f.apply(set_level(f.seq(), &[a], LevelField::AudioFadeOut, 96.0));
        f.apply(Some(Edit::Trim {
            clip: a,
            edge: Edge::Out,
            delta: -secs(5),
            with_linked: false,
        }));
        let fade = |f: &Fixture, field| level(f.seq(), &[a], field).unwrap();
        for field in [LevelField::AudioFadeIn, LevelField::AudioFadeOut] {
            let l = fade(&f, field);
            assert_eq!((l.value, l.spec.max), (96.0, 120.0), "{field:?}");
        }
        // Trimmed further, each is as long as the clip.
        f.apply(Some(Edit::Trim {
            clip: a,
            edge: Edge::Out,
            delta: -secs(2),
            with_linked: false,
        }));
        assert_eq!(fades(f.clip(a), TrackKind::Audio), Some((secs(3), secs(3))));
        f.apply(set_level(f.seq(), &[a], LevelField::AudioFadeIn, 24.0));
        assert_eq!(fades(f.clip(a), TrackKind::Audio), Some((secs(1), secs(2))));
        assert_eq!(fade(&f, LevelField::AudioFadeIn).spec.max, 24.0);
    }

    /// A trim can leave two fades that overlap: both play, so both show, and either can be
    /// changed, the other giving way.
    #[test]
    fn fades_a_trim_left_overlapping_show_as_they_play() {
        let mut f = Fixture::new();
        let (_, a) = f.shots[0];
        f.apply(set_level(f.seq(), &[a], LevelField::AudioFadeIn, 96.0));
        f.apply(set_level(f.seq(), &[a], LevelField::AudioFadeOut, 96.0));
        f.apply(Some(Edit::Trim {
            clip: a,
            edge: Edge::Out,
            delta: -secs(5),
            with_linked: false,
        }));
        let fade = |f: &Fixture, field| level(f.seq(), &[a], field).unwrap();
        for field in [LevelField::AudioFadeIn, LevelField::AudioFadeOut] {
            let l = fade(&f, field);
            assert_eq!((l.value, l.spec.max), (96.0, 120.0), "{field:?}");
        }
        // Trimmed further, each is as long as the clip.
        f.apply(Some(Edit::Trim {
            clip: a,
            edge: Edge::Out,
            delta: -secs(2),
            with_linked: false,
        }));
        assert_eq!(fades(f.clip(a), TrackKind::Audio), Some((secs(3), secs(3))));
        f.apply(set_level(f.seq(), &[a], LevelField::AudioFadeIn, 24.0));
        assert_eq!(fades(f.clip(a), TrackKind::Audio), Some((secs(1), secs(2))));
        assert_eq!(fade(&f, LevelField::AudioFadeIn).spec.max, 24.0);
    }

    /// A title fades by its own description; its opacity is the clip's.
    #[test]
    fn a_titles_fades_live_in_its_description() {
        let mut f = Fixture::new();
        let t = f.title(4);
        let l = level(f.seq(), &[t], LevelField::VideoFadeIn).unwrap();
        assert_eq!((l.value, l.spec.default, l.changed), (12.0, 12.0, false));
        f.apply(set_level(f.seq(), &[t], LevelField::VideoFadeIn, 24.0));
        f.apply(set_level(f.seq(), &[t], LevelField::Opacity, 80.0));
        let spec = editable_title(f.clip(t)).unwrap();
        assert_eq!((spec.fade_in, spec.fade_out), (secs(1), half()));
        assert_eq!(spec.lines[0].text, "Morocco");
        assert_eq!(f.clip(t).opacity(), Opacity::new(0.8));

        // Reset: a new title's fades, not none, and full opacity, together.
        let edit = reset_levels(f.seq(), &[t], &LevelField::VIDEO);
        f.apply(edit);
        assert_eq!(f.clip(t).opacity(), Opacity::default());
        assert_eq!(fades(f.clip(t), TrackKind::Video), Some((half(), half())));
        assert_eq!(reset_levels(f.seq(), &[t], &LevelField::VIDEO), None);
    }

    #[test]
    fn a_newer_title_keeps_its_fades_but_not_its_opacity() {
        let mut f = Fixture::new();
        let t = f.title(4);
        f.apply(Some(Edit::SetGenerator {
            clip: t,
            generator: Generator::title(99, serde_json::json!({"version": 99})),
        }));
        let l = level(f.seq(), &[t], LevelField::VideoFadeIn).unwrap();
        assert_eq!(l.blocked, Some(Blocked::Title));
        assert!(!l.has_value());
        assert_eq!(set_level(f.seq(), &[t], LevelField::VideoFadeIn, 5.0), None);
        f.apply(set_level(f.seq(), &[t], LevelField::Opacity, 50.0));
        assert_eq!(f.clip(t).generator.as_ref().unwrap().version, 99);
    }

    #[test]
    fn edges_with_transitions_and_locked_tracks_are_not_changed() {
        let mut f = Fixture::new();
        let [(v1, a1), (v2, _)] = f.shots;
        f.apply(Some(Edit::AddTransition {
            clip: v1,
            transition: TransitionSpec::new(TransitionKind::CrossDissolve, secs(1)),
            with_linked: true,
        }));
        let out = |f: &Fixture, ids: &[ClipId]| level(f.seq(), ids, LevelField::VideoFadeOut);
        assert_eq!(out(&f, &[v1]).unwrap().blocked, Some(Blocked::Transition));
        assert_eq!(
            set_level(f.seq(), &[v1], LevelField::VideoFadeOut, 5.0),
            None
        );
        // The other edge still fades, and so does the other clip's free edge.
        assert_eq!(
            level(f.seq(), &[v1], LevelField::VideoFadeIn)
                .unwrap()
                .blocked,
            None
        );
        let both = out(&f, &[v1, v2]).unwrap();
        assert_eq!((both.blocked, both.mixed), (None, false));

        let track = f.seq().track_of(a1).unwrap().id();
        f.apply(Some(Edit::SetTrackFlags {
            track,
            flags: TrackFlags {
                locked: true,
                ..TrackFlags::default()
            },
        }));
        let l = level(f.seq(), &[a1], LevelField::Gain).unwrap();
        assert_eq!(l.blocked, Some(Blocked::Locked(track)));
        assert!(l.has_value(), "a locked level still shows");
    }

    /// Fading to the playhead ends the fade exactly there; the other fade gives way.
    #[test]
    fn fades_reach_the_playhead() {
        let mut f = Fixture::new();
        let (v, a) = f.shots[0];
        f.apply(set_level(f.seq(), &[a], LevelField::AudioFadeOut, 192.0)); // 8 s of 10
        f.apply(fade_to(f.seq(), &[v, a], Edge::In, secs(4)));
        assert_eq!(fades(f.clip(v), TrackKind::Video), Some((secs(4), secs(0))));
        assert_eq!(fades(f.clip(a), TrackKind::Audio), Some((secs(4), secs(6))));
        f.apply(fade_to(f.seq(), &[a], Edge::Out, secs(3)));
        assert_eq!(fades(f.clip(a), TrackKind::Audio), Some((secs(3), secs(7))));
        // At or past an edge there is nothing to fade.
        assert_eq!(fade_to(f.seq(), &[v], Edge::In, secs(10)), None);
        assert_eq!(fade_to(f.seq(), &[v], Edge::In, Time::ZERO), None);
    }

    #[test]
    fn nudges_keep_differences_and_stop_at_the_limits() {
        let mut f = Fixture::new();
        let [(_, a1), (_, a2)] = f.shots;
        f.apply(set_level(f.seq(), &[a1], LevelField::Gain, 23.5));
        f.apply(nudge_gain(f.seq(), &[a1, a2], 1.0));
        assert_eq!((f.clip(a1).gain().db, f.clip(a2).gain().db), (24.0, 1.0));
        f.apply(nudge_gain(f.seq(), &[a1, a2], -1.0));
        assert_eq!((f.clip(a1).gain().db, f.clip(a2).gain().db), (23.0, 0.0));
    }

    #[test]
    fn levels_read_and_write_as_the_boxes_show_them() {
        let fps = FrameRate::FPS_24;
        let text = |f: LevelField, v| f.text(v, fps);
        assert_eq!(text(LevelField::Opacity, 100.0), "100%");
        assert_eq!(text(LevelField::Opacity, 59.5), "59.5%");
        assert_eq!(text(LevelField::Opacity, 0.0), "0%");
        assert_eq!(gain_text(0.0), "0.0 dB");
        assert_eq!(gain_text(-0.0001), "0.0 dB");
        assert_eq!(gain_text(3.0), "+3.0 dB");
        assert_eq!(gain_text(-6.25), "\u{2212}6.25 dB");
        assert_eq!(gain_text(10.0), "+10.0 dB");
        assert_eq!(text(LevelField::AudioFadeIn, 36.0), "1:12");

        let parse = |f: LevelField, t: &str| f.parse(t, fps);
        assert_eq!(parse(LevelField::Gain, "\u{2212}6.25 dB"), Some(-6.25));
        assert_eq!(parse(LevelField::Opacity, "60 %"), Some(60.0));
        assert_eq!(parse(LevelField::VideoFadeIn, "1:12"), Some(36.0));
        assert_eq!(parse(LevelField::VideoFadeIn, ":12"), Some(12.0));
        assert_eq!(parse(LevelField::VideoFadeIn, "18"), Some(18.0));
        assert_eq!(parse(LevelField::VideoFadeIn, "18f"), Some(18.0));
        assert_eq!(parse(LevelField::VideoFadeIn, "0.5s"), Some(12.0));
        assert_eq!(parse(LevelField::VideoFadeIn, "-3"), None);
        assert_eq!(parse(LevelField::VideoFadeIn, "1:x"), None);
        assert_eq!(parse(LevelField::VideoFadeIn, "99999999999999999999"), None);
        assert_eq!(parse(LevelField::VideoFadeIn, ""), None);
    }

    #[test]
    fn clips_say_an_unusual_level() {
        let mut f = Fixture::new();
        let (v, a) = f.shots[0];
        let badges = |f: &Fixture| {
            (
                badge(f.clip(v), TrackKind::Video),
                badge(f.clip(a), TrackKind::Audio),
            )
        };
        assert_eq!(badges(&f), (None, None));
        f.apply(set_level(f.seq(), &[v], LevelField::Opacity, 60.0));
        f.apply(set_level(f.seq(), &[a], LevelField::Gain, -3.0));
        let (opacity, gain) = badges(&f);
        assert_eq!(opacity.as_deref(), Some("60%"));
        assert_eq!(gain.as_deref(), Some("\u{2212}3.0 dB"));
    }

    #[test]
    fn sliders_land_on_steps_with_neutral_on_its_mark() {
        assert_eq!(LevelField::Opacity.at_fraction(0.604), 60.0);
        assert_eq!(LevelField::Opacity.at_fraction(2.0), 100.0);
        assert_eq!(LevelField::Gain.at_fraction(2.0 / 3.0), 0.0);
        assert_eq!(LevelField::Gain.at_fraction(0.0), GAIN_SLIDER_MIN);
        assert_eq!(LevelField::Gain.at_fraction(1.0), Gain::MAX_DB);
        assert_eq!(LevelField::Gain.at_fraction(0.5), -12.0);
        assert!((LevelField::Gain.fraction(0.0) - 2.0 / 3.0).abs() < 1e-9);
        // A typed gain below the slider shows at its left end.
        assert_eq!(LevelField::Gain.fraction(-96.0), 0.0);
    }

    #[test]
    fn opacities_read_without_float_noise() {
        assert_eq!(percent(0.29), 29.0);
        assert_eq!(percent(0.07), 7.0);
        assert_eq!(percent(0.595), 59.5);
    }
}
