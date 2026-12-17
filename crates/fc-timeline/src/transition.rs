//! Transitions: explicit objects joining two adjacent clips on one track.
//!
//! A transition sits on a cut, where its outgoing clip ends and its incoming clip starts. It
//! covers some timeline time before the cut and some after it (its alignment decides how
//! much). Before the cut the incoming clip plays source frames from before its in point; after
//! the cut the outgoing clip plays frames from after its out point. Those frames (handles) must
//! exist, so edits that would need more are refused.

use std::fmt;
use std::ops::Range;

use fc_core::{ClipId, Rational, Time};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::{EditError, math};

/// Stable identity of a transition. Allocated from the project's ID space, never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TransitionId(pub u64);

impl fmt::Display for TransitionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "transition#{}", self.0)
    }
}

/// How one clip passes into the next.
///
/// On audio tracks a cross-dissolve is an equal-power crossfade and a dip fades to silence
/// and back. Saved as a name; a name this build does not know is kept as
/// [`TransitionKind::Other`] and plays as a cross-dissolve.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TransitionKind {
    CrossDissolve,
    DipToBlack,
    DipToWhite,
    /// A kind from a newer Framecut, saved back unchanged.
    Other(String),
}

impl TransitionKind {
    /// The saved name, for example `"cross_dissolve"`.
    pub fn name(&self) -> &str {
        match self {
            TransitionKind::CrossDissolve => "cross_dissolve",
            TransitionKind::DipToBlack => "dip_to_black",
            TransitionKind::DipToWhite => "dip_to_white",
            TransitionKind::Other(name) => name,
        }
    }

    /// The kind saved as `name`.
    pub fn from_name(name: &str) -> TransitionKind {
        match name {
            "cross_dissolve" => TransitionKind::CrossDissolve,
            "dip_to_black" => TransitionKind::DipToBlack,
            "dip_to_white" => TransitionKind::DipToWhite,
            other => TransitionKind::Other(other.to_owned()),
        }
    }

    /// Whether the picture passes through a color (and the sound through silence) instead of
    /// blending the two clips.
    pub fn is_dip(&self) -> bool {
        self.dip_color().is_some()
    }

    /// The color a dip passes through, display-referred RGB in 0..1.
    pub fn dip_color(&self) -> Option<[f32; 3]> {
        match self {
            TransitionKind::DipToBlack => Some([0.0; 3]),
            TransitionKind::DipToWhite => Some([1.0; 3]),
            _ => None,
        }
    }

    /// Weights of the outgoing and incoming pictures at `progress` (0..1, clamped). For a dip
    /// the rest of the weight goes to [`TransitionKind::dip_color`]: the outgoing picture fades
    /// to the color over the first half and the incoming one up from it over the second.
    /// Otherwise the two weights sum to 1.
    ///
    /// At frame times a dip shows its color alone on the frame at its midpoint, which exists
    /// when the midpoint falls on a frame start: for a dip centered on a cut on the frame grid
    /// (its midpoint is the cut), and for one starting or ending at the cut that lasts an even
    /// number of frames. An odd one only gets close.
    ///
    /// Shared by preview and export so they blend identically.
    pub fn weights(&self, progress: f32) -> (f32, f32) {
        let p = progress.clamp(0.0, 1.0);
        if self.is_dip() {
            ((1.0 - 2.0 * p).max(0.0), (2.0 * p - 1.0).max(0.0))
        } else {
            (1.0 - p, p)
        }
    }
}

impl Serialize for TransitionKind {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.name())
    }
}

impl<'de> Deserialize<'de> for TransitionKind {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<TransitionKind, D::Error> {
        Ok(TransitionKind::from_name(&String::deserialize(d)?))
    }
}

/// Where a transition sits relative to its cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Alignment {
    /// Half before the cut and half after it.
    #[default]
    Center,
    /// Starts at the cut: the outgoing clip plays past its out point for the whole duration.
    StartAtCut,
    /// Ends at the cut: the incoming clip starts before its in point for the whole duration.
    EndAtCut,
}

/// What a transition does: the part an edit chooses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransitionSpec {
    pub kind: TransitionKind,
    /// Timeline length; must be positive.
    pub duration: Time,
    pub alignment: Alignment,
}

impl TransitionSpec {
    /// A transition centered on the cut.
    pub fn new(kind: TransitionKind, duration: Time) -> TransitionSpec {
        TransitionSpec {
            kind,
            duration,
            alignment: Alignment::Center,
        }
    }

    pub fn cross_dissolve(duration: Time) -> TransitionSpec {
        TransitionSpec::new(TransitionKind::CrossDissolve, duration)
    }

    pub fn with_alignment(mut self, alignment: Alignment) -> TransitionSpec {
        self.alignment = alignment;
        self
    }

    pub(crate) fn check(&self) -> Result<(), EditError> {
        if !self.duration.seconds().is_positive() {
            return Err(EditError::EmptyTransition);
        }
        split_duration(self.duration, self.alignment).map(|_| ())
    }

    /// The kind with a known name stored as its own variant.
    pub(crate) fn normalized_kind(&self) -> TransitionKind {
        TransitionKind::from_name(self.kind.name())
    }
}

/// A transition between two adjacent clips on one track.
///
/// Fields are read-only in practice: transitions change only through edits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transition {
    pub id: TransitionId,
    /// The outgoing clip. The cut is its end.
    pub from: ClipId,
    /// The incoming clip, which starts exactly where `from` ends on the same track.
    pub to: ClipId,
    pub kind: TransitionKind,
    pub duration: Time,
    #[serde(default)]
    pub alignment: Alignment,
    #[serde(flatten)]
    pub(crate) extra: Map<String, Value>,
}

impl Transition {
    pub(crate) fn new(id: TransitionId, from: ClipId, to: ClipId, spec: &TransitionSpec) -> Self {
        Transition {
            id,
            from,
            to,
            kind: spec.normalized_kind(),
            duration: spec.duration,
            alignment: spec.alignment,
            extra: Map::new(),
        }
    }

    pub fn spec(&self) -> TransitionSpec {
        TransitionSpec {
            kind: self.kind.clone(),
            duration: self.duration,
            alignment: self.alignment,
        }
    }

    /// Timeline time the transition covers before and after its cut; they sum to its
    /// duration.
    pub fn around_cut(&self) -> (Time, Time) {
        self.try_around_cut()
            .expect("transitions are checked when they are made and loaded")
    }

    pub(crate) fn try_around_cut(&self) -> Result<(Time, Time), EditError> {
        split_duration(self.duration, self.alignment)
    }

    /// The timeline range the transition covers when its cut is at `cut`.
    pub fn span(&self, cut: Time) -> Range<Time> {
        let (before, after) = self.around_cut();
        cut - before..cut + after
    }
}

fn split_duration(duration: Time, alignment: Alignment) -> Result<(Time, Time), EditError> {
    Ok(match alignment {
        Alignment::Center => {
            let before = math::mul(duration, Rational::new(1, 2))?;
            (before, math::sub(duration, before)?)
        }
        Alignment::StartAtCut => (Time::ZERO, duration),
        Alignment::EndAtCut => (duration, Time::ZERO),
    })
}
