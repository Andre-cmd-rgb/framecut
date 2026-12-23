//! Per-clip opacity (video) and gain (audio) with fades, stored as versioned operations next
//! to the grade.
//!
//! Fades belong to a clip's edges. Trims move an edge with its fade; a split, or an overwrite
//! that cuts a clip, makes new edges without fades. An edge with a transition ignores its fade
//! (the transition already passes between the clips), and queries shorten a fade that has
//! become longer than its clip.

use fc_core::{ClipId, Time};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::model::Operation;
use crate::operations::Operations;
use crate::{Edge, EditError};

/// A video clip's opacity and fades, saved as its `video.opacity` operation (version 1).
///
/// Fades ramp the opacity linearly from zero at the clip's start and to zero at its end.
/// Equality compares the exact bits of `value`.
#[derive(Debug, Clone, Copy)]
pub struct Opacity {
    /// 0 is transparent, 1 opaque.
    pub value: f64,
    pub fade_in: Time,
    pub fade_out: Time,
}

impl Opacity {
    pub const KIND: &'static str = "video.opacity";
    pub const VERSION: u32 = 1;

    pub fn new(value: f64) -> Opacity {
        Opacity {
            value,
            ..Opacity::default()
        }
    }

    pub fn with_fades(mut self, fade_in: Time, fade_out: Time) -> Opacity {
        self.fade_in = fade_in;
        self.fade_out = fade_out;
        self
    }

    /// The opacity set by a clip's operations: the first `video.opacity` operation of version
    /// 1. Opaque without fades if there is none, or if it is malformed.
    pub fn from_operations(operations: &[Operation]) -> Opacity {
        OPACITY
            .read(operations)
            .unwrap_or_else(|| OPACITY.default_level())
            .into()
    }

    /// The opacity `operation` sets, or `None` if it isn't a valid `video.opacity` operation of
    /// version 1. For checks that must not fall back to opaque, such as an export's.
    pub fn from_operation(operation: &Operation) -> Option<Opacity> {
        OPACITY.read_valid(operation).map(Opacity::from)
    }

    fn level(self) -> Level {
        Level {
            value: self.value,
            fade_in: self.fade_in,
            fade_out: self.fade_out,
        }
    }
}

impl Default for Opacity {
    fn default() -> Self {
        OPACITY.default_level().into()
    }
}

impl From<Level> for Opacity {
    fn from(l: Level) -> Opacity {
        Opacity {
            value: l.value,
            fade_in: l.fade_in,
            fade_out: l.fade_out,
        }
    }
}

impl PartialEq for Opacity {
    fn eq(&self, other: &Opacity) -> bool {
        self.level().same(&other.level())
    }
}

impl Eq for Opacity {}

/// An audio clip's gain and fades, saved as its `audio.gain` operation (version 1).
///
/// Fades follow an equal-power curve (a quarter sine) from and to silence, the same curve as
/// crossfades. Equality compares the exact bits of `db`.
#[derive(Debug, Clone, Copy)]
pub struct Gain {
    /// Decibels: 0 leaves the level unchanged. At most [`Gain::MAX_DB`].
    pub db: f64,
    pub fade_in: Time,
    pub fade_out: Time,
}

impl Gain {
    pub const KIND: &'static str = "audio.gain";
    pub const VERSION: u32 = 1;
    /// The loudest gain a clip may have.
    pub const MAX_DB: f64 = 24.0;

    pub fn new(db: f64) -> Gain {
        Gain {
            db,
            ..Gain::default()
        }
    }

    pub fn with_fades(mut self, fade_in: Time, fade_out: Time) -> Gain {
        self.fade_in = fade_in;
        self.fade_out = fade_out;
        self
    }

    /// The gain set by a clip's operations: the first `audio.gain` operation of version 1.
    /// Unity without fades if there is none, or if it is malformed.
    pub fn from_operations(operations: &[Operation]) -> Gain {
        GAIN.read(operations)
            .unwrap_or_else(|| GAIN.default_level())
            .into()
    }

    /// The gain `operation` sets, or `None` if it isn't a valid `audio.gain` operation of
    /// version 1. For checks that must not fall back to unity, such as an export's.
    pub fn from_operation(operation: &Operation) -> Option<Gain> {
        GAIN.read_valid(operation).map(Gain::from)
    }

    /// The gain as a factor on sample values.
    pub fn linear(&self) -> f64 {
        10f64.powf(self.db / 20.0)
    }

    fn level(self) -> Level {
        Level {
            value: self.db,
            fade_in: self.fade_in,
            fade_out: self.fade_out,
        }
    }
}

impl Default for Gain {
    fn default() -> Self {
        GAIN.default_level().into()
    }
}

impl From<Level> for Gain {
    fn from(l: Level) -> Gain {
        Gain {
            db: l.value,
            fade_in: l.fade_in,
            fade_out: l.fade_out,
        }
    }
}

impl PartialEq for Gain {
    fn eq(&self, other: &Gain) -> bool {
        self.level().same(&other.level())
    }
}

impl Eq for Gain {}

/// A level value with fades, before it is known to be an opacity or a gain.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Level {
    pub value: f64,
    pub fade_in: Time,
    pub fade_out: Time,
}

impl Level {
    fn same(&self, other: &Level) -> bool {
        self.value.to_bits() == other.value.to_bits()
            && self.fade_in == other.fade_in
            && self.fade_out == other.fade_out
    }
}

/// How one level operation is saved and checked.
pub(crate) struct LevelKind {
    kind: &'static str,
    key: &'static str,
    default: f64,
    valid: fn(f64) -> bool,
    error: fn(ClipId) -> EditError,
}

pub(crate) const OPACITY: LevelKind = LevelKind {
    kind: Opacity::KIND,
    key: "opacity",
    default: 1.0,
    valid: |v| (0.0..=1.0).contains(&v),
    error: |clip| EditError::InvalidOpacity { clip },
};

pub(crate) const GAIN: LevelKind = LevelKind {
    kind: Gain::KIND,
    key: "gain_db",
    default: 0.0,
    valid: |v| v.is_finite() && v <= Gain::MAX_DB,
    error: |clip| EditError::InvalidGain { clip },
};

const FADE_IN: &str = "fade_in";
const FADE_OUT: &str = "fade_out";

impl LevelKind {
    fn default_level(&self) -> Level {
        Level {
            value: self.default,
            fade_in: Time::ZERO,
            fade_out: Time::ZERO,
        }
    }

    /// Index of the operation this build reads: the first of its kind with version 1.
    fn position(&self, operations: &[Operation]) -> Option<usize> {
        operations
            .iter()
            .position(|o| o.kind == self.kind && o.version == 1)
    }

    /// The level the operations set, or `None` if the operation is malformed.
    fn read(&self, operations: &[Operation]) -> Option<Level> {
        match self.position(operations) {
            None => Some(self.default_level()),
            Some(i) => self.parse(&operations[i].params),
        }
    }

    /// The level of one operation, if it is this kind in version 1 and valid.
    fn read_valid(&self, operation: &Operation) -> Option<Level> {
        if operation.kind != self.kind || operation.version != 1 {
            return None;
        }
        let level = self.parse(&operation.params)?;
        let fades = !level.fade_in.is_negative() && !level.fade_out.is_negative();
        ((self.valid)(level.value) && fades).then_some(level)
    }

    fn parse(&self, params: &Value) -> Option<Level> {
        let map = match params {
            Value::Null => return Some(self.default_level()),
            Value::Object(map) => map,
            _ => return None,
        };
        let value = match map.get(self.key) {
            None => self.default,
            Some(v) => v.as_f64()?,
        };
        let fade = |key: &str| match map.get(key) {
            None => Some(Time::ZERO),
            Some(v) => Time::deserialize(v).ok(),
        };
        Some(Level {
            value,
            fade_in: fade(FADE_IN)?,
            fade_out: fade(FADE_OUT)?,
        })
    }

    /// The level's value is in range and its fades are not negative.
    pub(crate) fn check(&self, clip: ClipId, level: &Level) -> Result<(), EditError> {
        if !(self.valid)(level.value) {
            return Err((self.error)(clip));
        }
        if level.fade_in.is_negative() || level.fade_out.is_negative() {
            return Err(EditError::InvalidFade { clip });
        }
        Ok(())
    }

    /// Checks the operation this build reads, if there is one.
    pub(crate) fn check_operations(
        &self,
        clip: ClipId,
        operations: &[Operation],
    ) -> Result<(), EditError> {
        let level = self.read(operations).ok_or((self.error)(clip))?;
        self.check(clip, &level)
    }

    /// Stores `level`, editing the operation in place so its unknown params and fields are
    /// kept. A level at the default removes an operation that holds nothing else, unless a
    /// later one of its kind would set the level then.
    pub(crate) fn write(&self, operations: &mut Vec<Operation>, level: &Level) {
        // The level the clip has already is no change, however the operation spells it.
        if self.read(operations).is_some_and(|now| now.same(level)) {
            return;
        }
        let at = self.position(operations);
        let mut map = at
            .and_then(|i| operations[i].params.as_object().cloned())
            .unwrap_or_default();
        set(
            &mut map,
            self.key,
            (level.value.to_bits() != self.default.to_bits()).then(|| Value::from(level.value)),
        );
        set(&mut map, FADE_IN, fade_value(level.fade_in));
        set(&mut map, FADE_OUT, fade_value(level.fade_out));
        match at {
            Some(i)
                if map.is_empty()
                    && operations[i].extra.is_empty()
                    && self.position(&operations[i + 1..]).is_none() =>
            {
                operations.remove(i);
            }
            Some(i) => operations[i].params = Value::Object(map),
            None if map.is_empty() => {}
            None => {
                let max = operations.iter().map(|o| o.id).max().unwrap_or(0);
                let id = max.checked_add(1).unwrap_or_else(|| {
                    (0..)
                        .find(|i| operations.iter().all(|o| o.id != *i))
                        .expect("a clip has fewer than 2^64 operations")
                });
                operations.push(Operation::new(id, self.kind, 1, Value::Object(map)));
            }
        }
    }

    /// Whether the operation this build reads holds a fade at `edge`.
    fn has_fade(&self, operations: &[Operation], edge: Edge) -> bool {
        self.position(operations)
            .is_some_and(|i| operations[i].params.get(fade_key(edge)).is_some())
    }

    /// Removes the fade at `edge`, for an edge made by cutting the clip.
    fn drop_fade(&self, operations: &mut [Operation], edge: Edge) {
        if let Some(i) = self.position(operations)
            && let Some(map) = operations[i].params.as_object_mut()
        {
            map.remove(fade_key(edge));
        }
    }
}

fn fade_key(edge: Edge) -> &'static str {
    match edge {
        Edge::In => FADE_IN,
        Edge::Out => FADE_OUT,
    }
}

fn fade_value(fade: Time) -> Option<Value> {
    (fade != Time::ZERO).then(|| serde_json::to_value(fade).expect("times serialize"))
}

fn set(map: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    match value {
        Some(v) => {
            map.insert(key.to_owned(), v);
        }
        None => {
            map.remove(key);
        }
    }
}

/// Removes the fades at the edges a cut made: `Edge::Out` on a left piece, `Edge::In` on a
/// right one. A clip without fades keeps sharing its operations.
pub(crate) fn drop_fades(operations: &mut Operations, edge: Edge) {
    if [&OPACITY, &GAIN]
        .iter()
        .any(|k| k.has_fade(operations, edge))
    {
        operations.edit(|list| {
            OPACITY.drop_fade(list, edge);
            GAIN.drop_fade(list, edge);
        });
    }
}

/// Checks the opacity and gain operations this build reads.
pub(crate) fn check_levels(clip: ClipId, operations: &[Operation]) -> Result<(), EditError> {
    OPACITY.check_operations(clip, operations)?;
    GAIN.check_operations(clip, operations)
}

pub(crate) fn opacity_level(o: &Opacity) -> Level {
    o.level()
}

pub(crate) fn gain_level(g: &Gain) -> Level {
    g.level()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn strict_reading_falls_back_to_nothing() {
        let op = |kind: &str, version, params| Operation::new(1, kind, version, params);
        let half = op(Opacity::KIND, 1, json!({ "opacity": 0.5, "later": true }));
        assert_eq!(Opacity::from_operation(&half), Some(Opacity::new(0.5)));
        assert_eq!(Gain::from_operation(&half), None, "another kind");
        let quiet = op(Gain::KIND, 1, json!({ "gain_db": -6.0 }));
        assert_eq!(Gain::from_operation(&quiet), Some(Gain::new(-6.0)));

        // What the tolerant readers show at full opacity or unity gain.
        for bad in [
            op(Opacity::KIND, 2, json!({ "opacity": 0.5 })),
            op(Opacity::KIND, 1, json!({ "opacity": 1.5 })),
            op(Opacity::KIND, 1, json!({ "opacity": "half" })),
            op(Gain::KIND, 2, json!({ "gain_db": -6.0 })),
            op(Gain::KIND, 1, json!({ "gain_db": 100.0 })),
        ] {
            assert_eq!(Opacity::from_operation(&bad), None, "{bad:?}");
            assert_eq!(Gain::from_operation(&bad), None, "{bad:?}");
        }
    }
}
