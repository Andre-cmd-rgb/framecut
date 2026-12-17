//! Generator clips: clips that draw their picture (a title, a solid color) instead of decoding
//! a file.
//!
//! The generator spec is stored in the clip itself, so it is part of the sequence: changing a
//! title's text is an undoable edit, and splitting a title gives two independent pieces. A
//! generator clip's `media` is [`NO_MEDIA`]. It has no length limit, and its source time (the
//! generator's own clock, for animation) is free to start anywhere, even before zero.

use fc_core::MediaId;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::EditError;

/// The `media` of a generator clip. ID 0 is never handed out, so it never names a file.
pub const NO_MEDIA: MediaId = MediaId(0);

pub(crate) fn no_media() -> MediaId {
    NO_MEDIA
}

pub(crate) fn is_no_media(id: &MediaId) -> bool {
    *id == NO_MEDIA
}

/// A versioned generator spec, kept opaque except for what compositing needs to know.
///
/// Kinds and versions this build does not understand are saved back unchanged, including
/// fields it does not know.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Generator {
    /// For example [`Generator::TITLE`].
    pub kind: String,
    pub version: u32,
    #[serde(default)]
    pub params: Value,
    #[serde(flatten)]
    pub(crate) extra: Map<String, Value>,
}

impl Generator {
    /// Text drawn over the picture. Its params belong to the title renderer (`fc-titles`).
    pub const TITLE: &'static str = "title";
    /// One color filling the frame. Version 1 params: `{ "rgb": [r, g, b] }`, display-referred
    /// values in 0..1 (generators are drawn after the grade).
    pub const SOLID_COLOR: &'static str = "solid_color";

    pub fn new(kind: impl Into<String>, version: u32, params: Value) -> Generator {
        Generator {
            kind: kind.into(),
            version,
            params,
            extra: Map::new(),
        }
    }

    /// A title. `params` is the title description (`fc-titles`' `TitleSpec` as JSON) and
    /// `version` its format version; the timeline keeps both opaque.
    pub fn title(version: u32, params: Value) -> Generator {
        Generator::new(Generator::TITLE, version, params)
    }

    /// A solid color in display-referred RGB, each channel in 0..1.
    pub fn solid_color(rgb: [f64; 3]) -> Generator {
        Generator::new(Generator::SOLID_COLOR, 1, json!({ "rgb": rgb }))
    }

    pub fn is_title(&self) -> bool {
        self.kind == Generator::TITLE
    }

    /// The color of a version 1 solid color generator.
    pub fn solid_rgb(&self) -> Option<[f64; 3]> {
        if self.kind != Generator::SOLID_COLOR || self.version != 1 {
            return None;
        }
        let rgb = self.params.get("rgb")?.as_array()?;
        let channel = |i: usize| {
            rgb.get(i)
                .and_then(Value::as_f64)
                .filter(|c| (0.0..=1.0).contains(c))
        };
        (rgb.len() == 3).then_some([channel(0)?, channel(1)?, channel(2)?])
    }

    /// Whether the generator fills the whole frame with opaque pixels. Solid colors do; titles
    /// are overlays; kinds this build does not know are assumed not to.
    pub fn is_opaque(&self) -> bool {
        self.solid_rgb().is_some()
    }

    /// The kind is named, and a solid color this build understands has a valid color.
    pub(crate) fn check(&self) -> Result<(), EditError> {
        let bad_color =
            self.kind == Generator::SOLID_COLOR && self.version == 1 && self.solid_rgb().is_none();
        if self.kind.is_empty() || bad_color {
            return Err(EditError::InvalidGenerator(self.kind.clone()));
        }
        Ok(())
    }
}

/// Where a clip's picture or sound comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipSource<'a> {
    /// Decoded from a source file.
    Media(MediaId),
    /// Drawn by a generator.
    Generator(&'a Generator),
}
