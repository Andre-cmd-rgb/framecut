//! The title description a project stores: text, template, style and fades.
//!
//! A [`TitleSpec`] is meant to live in a timeline generator clip. It is plain data, versioned
//! and forgiving: missing fields take their defaults, fields this build doesn't know are kept
//! in `extra` maps and written back unchanged (except inside `safe_area`), and an unknown
//! template name survives a round trip (it renders as a centered title). A newer format
//! version, version 0 and values of the wrong type are refused. Out-of-range numbers are
//! accepted and clamped when the title is laid out.
//!
//! Lengths are fractions of the frame height (sizes, padding, offsets, blur), except the safe
//! area, whose left and right margins are fractions of the frame width. Colors are Rec.709
//! display-referred values, the same numbers a color picker shows.

use std::fmt;

use fc_core::Time;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

/// The title format version this build reads and writes.
///
/// Adding an optional field doesn't need a new version: older builds keep fields they don't
/// know. Bump it only for changes an older build would misread.
pub const FORMAT_VERSION: u32 = 1;

/// Why a stored title can't be read.
#[derive(Debug, thiserror::Error)]
pub enum SpecError {
    #[error("title format version {found} is newer than this build supports ({supported})")]
    NewerVersion { found: u32, supported: u32 },
    #[error("title format version {0} is not supported")]
    UnsupportedVersion(u32),
    #[error("title JSON: {0}")]
    Json(#[from] serde_json::Error),
}

/// A title or lower third.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawTitleSpec")]
pub struct TitleSpec {
    /// Format version; see [`FORMAT_VERSION`].
    pub version: u32,
    /// Where the block sits and how its lines are styled by default.
    pub template: Template,
    /// The text, one entry per styled line. The first line has the template's primary style
    /// (name, place, title); the others its secondary style (role, date, subtitle). A `\n`
    /// inside a line forces a break; long lines wrap within the safe area. Only the first
    /// [`MAX_TEXT_CHARS`](crate::MAX_TEXT_CHARS) characters are shown.
    pub lines: Vec<TitleLine>,
    /// Horizontal alignment of the lines and of the block, as written whatever the text's
    /// direction. `None` uses the template's, mirrored for right-to-left paragraphs (a lower
    /// third in Arabic starts on the right).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub align: Option<Align>,
    /// Text color, unless a line sets its own.
    pub color: Color,
    /// The area text and backing must stay inside.
    pub safe_area: SafeArea,
    /// An optional box behind the text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backing: Option<Backing>,
    /// An optional soft shadow behind the text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadow: Option<Shadow>,
    /// Fade-in duration from the clip start.
    pub fade_in: Time,
    /// Fade-out duration before the clip end.
    pub fade_out: Time,
    /// Shape of both fades.
    pub fade_curve: FadeCurve,
    /// Fields written by a newer build, kept as they were.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for TitleSpec {
    /// An empty centered title: white text, title-safe margins, no backing, shadow or fade.
    fn default() -> Self {
        TitleSpec {
            version: FORMAT_VERSION,
            template: Template::CenteredTitle,
            lines: Vec::new(),
            align: None,
            color: Color::WHITE,
            safe_area: SafeArea::TITLE_SAFE,
            backing: None,
            shadow: None,
            fade_in: Time::ZERO,
            fade_out: Time::ZERO,
            fade_curve: FadeCurve::Linear,
            extra: Map::new(),
        }
    }
}

impl TitleSpec {
    /// A title with the template's recommended look: a soft shadow for centered titles and
    /// place-and-date captions, a backing box for lower thirds, and half-second fades.
    ///
    /// ```
    /// use fc_titles::{Template, TitleSpec};
    /// let title = TitleSpec::new(Template::LowerThird, ["Amina Haddad", "Guide, Essaouira"]);
    /// assert_eq!(title.lines.len(), 2);
    /// assert!(title.backing.is_some());
    /// ```
    pub fn new<I, S>(template: Template, lines: I) -> TitleSpec
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let half_second = Time::from_seconds(fc_core::Rational::new(1, 2));
        let (backing, shadow) = match template {
            Template::LowerThird => (Some(Backing::default()), None),
            _ => (None, Some(Shadow::default())),
        };
        TitleSpec {
            template,
            lines: lines.into_iter().map(TitleLine::new).collect(),
            backing,
            shadow,
            fade_in: half_second,
            fade_out: half_second,
            ..TitleSpec::default()
        }
    }

    /// Reads a stored title. Refuses newer format versions; keeps unknown fields.
    pub fn from_json(json: &str) -> Result<TitleSpec, SpecError> {
        // Through a value, as parameters are read: read straight into an `f32`, a number beyond
        // its range is infinite or refused depending on serde_json's features.
        TitleSpec::from_value(serde_json::from_str(json)?)
    }

    /// Reads a title from an already parsed JSON value, such as a generator clip's
    /// parameters.
    pub fn from_value(value: Value) -> Result<TitleSpec, SpecError> {
        Ok(serde_json::from_value(value)?)
    }

    /// The title as pretty-printed JSON.
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("a title always serializes")
    }

    /// The title as a JSON value.
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).expect("a title always serializes")
    }

    /// Opacity in `[0, 1]` at time `t` from the clip start, for a clip lasting `duration`.
    ///
    /// The compositor multiplies the rendered title by this; the rendered image itself never
    /// changes during the clip, so it is rasterized once. Opacity is 0 outside the clip,
    /// ramps from 0 at the clip start over `fade_in`, and ramps back to 0 at the clip end
    /// over `fade_out`. If the fades overlap in a short clip, the title peaks below 1 where
    /// they cross.
    pub fn opacity_at(&self, t: Time, duration: Time) -> f32 {
        if t < Time::ZERO || t >= duration {
            return 0.0;
        }
        let ramp = |elapsed: Time, length: Time| -> f64 {
            if length <= Time::ZERO || elapsed >= length {
                1.0
            } else {
                (elapsed.as_secs_f64() / length.as_secs_f64()).clamp(0.0, 1.0)
            }
        };
        let fade_out = match duration.checked_sub(t) {
            Ok(remaining) => ramp(remaining, self.fade_out),
            // Only absurdly distant times overflow; that far from the end, no fade applies.
            Err(_) => 1.0,
        };
        let x = ramp(t, self.fade_in).min(fade_out);
        self.fade_curve.apply(x) as f32
    }

    /// A string that identifies how the title looks, for caching rendered images: the
    /// serialized title without its fades and fill marks, which don't change the image.
    pub fn appearance_key(&self) -> String {
        let mut still = self.clone();
        for line in &mut still.lines {
            line.filled = None;
        }
        still.fade_in = Time::ZERO;
        still.fade_out = Time::ZERO;
        still.fade_curve = FadeCurve::Linear;
        serde_json::to_string(&still).expect("a title always serializes")
    }
}

/// The deserialization shape: every field optional, checked by `TryFrom`.
#[derive(Deserialize)]
#[serde(default)]
struct RawTitleSpec {
    version: u32,
    template: Template,
    lines: Vec<TitleLine>,
    align: Option<Align>,
    color: Color,
    safe_area: SafeArea,
    backing: Option<Backing>,
    shadow: Option<Shadow>,
    fade_in: Time,
    fade_out: Time,
    fade_curve: FadeCurve,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl Default for RawTitleSpec {
    fn default() -> Self {
        let d = TitleSpec::default();
        RawTitleSpec {
            version: d.version,
            template: d.template,
            lines: d.lines,
            align: d.align,
            color: d.color,
            safe_area: d.safe_area,
            backing: d.backing,
            shadow: d.shadow,
            fade_in: d.fade_in,
            fade_out: d.fade_out,
            fade_curve: d.fade_curve,
            extra: d.extra,
        }
    }
}

impl TryFrom<RawTitleSpec> for TitleSpec {
    type Error = SpecError;

    fn try_from(raw: RawTitleSpec) -> Result<Self, Self::Error> {
        if raw.version > FORMAT_VERSION {
            return Err(SpecError::NewerVersion {
                found: raw.version,
                supported: FORMAT_VERSION,
            });
        }
        if raw.version == 0 {
            return Err(SpecError::UnsupportedVersion(raw.version));
        }
        let mut spec = TitleSpec {
            version: FORMAT_VERSION,
            template: raw.template,
            lines: raw.lines,
            align: raw.align,
            color: raw.color,
            safe_area: raw.safe_area,
            backing: raw.backing,
            shadow: raw.shadow,
            fade_in: raw.fade_in,
            fade_out: raw.fade_out,
            fade_curve: raw.fade_curve,
            extra: raw.extra,
        };
        spec.keep_finite();
        Ok(spec)
    }
}

impl TitleSpec {
    /// Brings numbers beyond the range of `f32`, which JSON can hold, back to its ends. Kept
    /// as infinite they would be written as `null`, and the title could not be read again.
    fn keep_finite(&mut self) {
        let sa = &mut self.safe_area;
        let mut numbers = vec![&mut sa.left, &mut sa.top, &mut sa.right, &mut sa.bottom];
        for line in &mut self.lines {
            numbers.extend(line.size.as_mut());
            numbers.extend(line.tracking.as_mut());
        }
        if let Some(b) = &mut self.backing {
            numbers.extend([&mut b.opacity, &mut b.padding_x, &mut b.padding_y]);
            numbers.push(&mut b.corner_radius);
        }
        if let Some(s) = &mut self.shadow {
            numbers.extend([&mut s.opacity, &mut s.offset_x, &mut s.offset_y]);
            numbers.push(&mut s.blur);
        }
        for number in numbers {
            *number = number.clamp(f32::MIN, f32::MAX);
        }
    }
}

/// Where the text block sits and how lines are styled by default.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum Template {
    /// Large text centered in the frame, with optional smaller lines below.
    #[default]
    CenteredTitle,
    /// A name and a role at the bottom of the safe area, usually on a backing box.
    LowerThird,
    /// A tracked, uppercase place and a date below it, at the bottom of the safe area.
    PlaceAndDate,
    /// A template from a newer build. Kept by name and rendered as a centered title.
    Unknown(String),
}

impl Template {
    /// The name stored in project files.
    pub fn name(&self) -> &str {
        match self {
            Template::CenteredTitle => "centered_title",
            Template::LowerThird => "lower_third",
            Template::PlaceAndDate => "place_and_date",
            Template::Unknown(name) => name,
        }
    }

    pub fn from_name(name: &str) -> Template {
        match name {
            "centered_title" => Template::CenteredTitle,
            "lower_third" => Template::LowerThird,
            "place_and_date" => Template::PlaceAndDate,
            other => Template::Unknown(other.to_owned()),
        }
    }
}

impl Serialize for Template {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

impl<'de> Deserialize<'de> for Template {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        Ok(Template::from_name(&name))
    }
}

/// One styled line of text. Unset fields take the template's style for the line's role.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TitleLine {
    pub text: String,
    /// Font weight, 100 (thin) to 900 (black). 400 is regular, 600 semibold, 700 bold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight: Option<u16>,
    /// Font size (em) as a fraction of the frame height. 0.05 is 54 px at 1080p.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<Color>,
    /// Extra space after each letter, in em. 0.05 is open tracking for capitals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracking: Option<f32>,
    /// Show the text in capitals (the stored text is unchanged).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uppercase: Option<bool>,
    /// What an automatic fill wrote here last (the recording date of the clip underneath).
    /// While the text still says it, filling again may replace it; text the user wrote is
    /// never replaced. Has no effect on how the line looks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filled: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl TitleLine {
    pub fn new(text: impl Into<String>) -> TitleLine {
        TitleLine {
            text: text.into(),
            ..TitleLine::default()
        }
    }

    pub fn weight(mut self, weight: u16) -> TitleLine {
        self.weight = Some(weight);
        self
    }

    pub fn size(mut self, size: f32) -> TitleLine {
        self.size = Some(size);
        self
    }

    pub fn color(mut self, color: Color) -> TitleLine {
        self.color = Some(color);
        self
    }
}

/// Horizontal alignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Align {
    Left,
    Center,
    Right,
}

/// An opaque Rec.709 display-referred color, stored as `"#rrggbb"`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Color {
    pub const WHITE: Color = Color::rgb(255, 255, 255);
    pub const BLACK: Color = Color::rgb(0, 0, 0);

    pub const fn rgb(r: u8, g: u8, b: u8) -> Color {
        Color { r, g, b }
    }

    /// Parses `#rgb` or `#rrggbb` (the `#` is optional).
    pub fn from_hex(hex: &str) -> Option<Color> {
        let digits = hex.strip_prefix('#').unwrap_or(hex);
        if !digits.is_ascii() {
            return None;
        }
        let channel = |s: &str| u8::from_str_radix(s, 16).ok();
        match digits.len() {
            6 => Some(Color::rgb(
                channel(&digits[0..2])?,
                channel(&digits[2..4])?,
                channel(&digits[4..6])?,
            )),
            3 => {
                let short = |i: usize| channel(&digits[i..i + 1]).map(|v| v * 17);
                Some(Color::rgb(short(0)?, short(1)?, short(2)?))
            }
            _ => None,
        }
    }

    pub fn to_hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }

    /// Display-referred channel values in `[0, 1]`.
    pub fn to_f32(self) -> [f32; 3] {
        [self.r, self.g, self.b].map(|c| f32::from(c) / 255.0)
    }
}

impl fmt::Debug for Color {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl Serialize for Color {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Color {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let hex = String::deserialize(deserializer)?;
        Color::from_hex(&hex)
            .ok_or_else(|| serde::de::Error::custom(format!("invalid color {hex:?}")))
    }
}

/// Margins text and backing stay inside. Left and right are fractions of the frame width,
/// top and bottom fractions of the frame height; each is clamped to `0..=0.45` for layout.
/// Unlike the other parts of a title, unknown fields here are not kept.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SafeArea {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl SafeArea {
    /// Title-safe: the central 90% of each dimension (SMPTE ST 2046-1).
    pub const TITLE_SAFE: SafeArea = SafeArea::uniform(0.05);
    /// Action-safe: the central 93% of each dimension.
    pub const ACTION_SAFE: SafeArea = SafeArea::uniform(0.035);

    pub const fn uniform(margin: f32) -> SafeArea {
        SafeArea {
            left: margin,
            top: margin,
            right: margin,
            bottom: margin,
        }
    }
}

impl Default for SafeArea {
    fn default() -> Self {
        SafeArea::TITLE_SAFE
    }
}

/// A box behind the text block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Backing {
    pub color: Color,
    /// 0 transparent to 1 opaque, blended in display space like clip opacity.
    pub opacity: f32,
    /// Space between the text and the box's left and right edges.
    pub padding_x: f32,
    /// Space above the capitals of the first line and below the baseline of the last.
    /// Grows if needed so descenders stay inside the box.
    pub padding_y: f32,
    pub corner_radius: f32,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for Backing {
    fn default() -> Self {
        Backing {
            color: Color::rgb(16, 16, 18),
            opacity: 0.72,
            padding_x: 0.024,
            padding_y: 0.02,
            corner_radius: 0.004,
            extra: Map::new(),
        }
    }
}

/// A soft drop shadow behind the text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Shadow {
    pub color: Color,
    /// 0 transparent to 1 opaque at the shadow's densest point.
    pub opacity: f32,
    pub offset_x: f32,
    pub offset_y: f32,
    /// Gaussian blur radius (standard deviation).
    pub blur: f32,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for Shadow {
    fn default() -> Self {
        Shadow {
            color: Color::BLACK,
            opacity: 0.5,
            offset_x: 0.0,
            offset_y: 0.002,
            blur: 0.006,
            extra: Map::new(),
        }
    }
}

/// How opacity changes during a fade.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FadeCurve {
    /// Opacity changes at a constant rate.
    #[default]
    Linear,
    /// Eases in and out (smoothstep).
    Smooth,
}

impl FadeCurve {
    fn apply(self, x: f64) -> f64 {
        match self {
            FadeCurve::Linear => x,
            FadeCurve::Smooth => x * x * (3.0 - 2.0 * x),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::Rational;

    fn secs(num: i64, den: i64) -> Time {
        Time::from_seconds(Rational::new(num, den))
    }

    #[test]
    fn round_trip_keeps_every_field() {
        let mut spec = TitleSpec::new(Template::LowerThird, ["Amina Haddad", "Guide"]);
        spec.lines[1].weight = Some(300);
        spec.lines[1].color = Some(Color::rgb(230, 200, 120));
        spec.lines[1].filled = Some("Guide".into());
        spec.align = Some(Align::Right);
        spec.shadow = Some(Shadow::default());
        spec.fade_curve = FadeCurve::Smooth;
        spec.fade_out = secs(3, 4);
        let json = spec.to_json();
        let back = TitleSpec::from_json(&json).unwrap();
        assert_eq!(back, spec);
        assert_eq!(back.to_json(), json);
    }

    #[test]
    fn unknown_fields_and_templates_survive() {
        let json = r##"{
            "version": 1,
            "template": "end_credits",
            "lines": [{"text": "Fin", "italic": true}],
            "backing": {"color": "#202020", "gradient": [1, 2]},
            "motion": {"kind": "slide"}
        }"##;
        let spec = TitleSpec::from_json(json).unwrap();
        assert_eq!(spec.template, Template::Unknown("end_credits".into()));
        assert_eq!(spec.lines[0].extra["italic"], Value::Bool(true));
        assert_eq!(spec.extra["motion"]["kind"], "slide");
        let backing = spec.backing.as_ref().unwrap();
        assert_eq!(backing.color, Color::rgb(0x20, 0x20, 0x20));
        assert_eq!(backing.opacity, Backing::default().opacity);
        assert!(backing.extra.contains_key("gradient"));

        let again: Value = serde_json::from_str(&spec.to_json()).unwrap();
        assert_eq!(again["template"], "end_credits");
        assert_eq!(again["motion"]["kind"], "slide");
        assert_eq!(again["lines"][0]["italic"], true);
        assert_eq!(again["backing"]["gradient"][1], 2);
    }

    #[test]
    fn missing_fields_take_defaults() {
        let spec = TitleSpec::from_json(r#"{"lines": [{"text": "Morocco"}]}"#).unwrap();
        assert_eq!(spec.version, FORMAT_VERSION);
        assert_eq!(spec.template, Template::CenteredTitle);
        assert_eq!(spec.color, Color::WHITE);
        assert_eq!(spec.safe_area, SafeArea::TITLE_SAFE);
        assert_eq!(spec.backing, None);
        assert_eq!(spec.fade_in, Time::ZERO);
        assert_eq!(spec.lines[0].weight, None);
    }

    #[test]
    fn newer_versions_are_refused() {
        let err = TitleSpec::from_json(r#"{"version": 2, "lines": []}"#).unwrap_err();
        assert!(err.to_string().contains("newer"), "{err}");
        assert!(TitleSpec::from_json(r#"{"version": 0}"#).is_err());
        assert!(TitleSpec::from_json(r##"{"color": "#12345"}"##).is_err());
    }

    /// A number too large for the title's fields is read as the largest, and the title can
    /// still be saved and read again.
    #[test]
    fn huge_numbers_survive_a_round_trip() {
        let json = r#"{
            "lines": [{"text": "a", "size": 1e300, "tracking": -1e300}],
            "safe_area": {"left": 1e300, "top": -1e300},
            "backing": {"padding_x": 1e300, "opacity": 1e300},
            "shadow": {"blur": 1e300, "offset_y": -1e300}
        }"#;
        let spec = TitleSpec::from_json(json).unwrap();
        assert_eq!(spec.safe_area.left, f32::MAX);
        assert_eq!(spec.lines[0].tracking, Some(f32::MIN));
        assert_eq!(TitleSpec::from_json(&spec.to_json()).unwrap(), spec);
        assert_eq!(TitleSpec::from_value(spec.to_value()).unwrap(), spec);
    }

    #[test]
    fn colors_parse_and_print() {
        assert_eq!(Color::from_hex("#ff8000"), Some(Color::rgb(255, 128, 0)));
        assert_eq!(Color::from_hex("fa0"), Some(Color::rgb(255, 170, 0)));
        assert_eq!(Color::from_hex("#ff80"), None);
        assert_eq!(Color::from_hex("#gg0000"), None);
        assert_eq!(Color::rgb(1, 2, 255).to_hex(), "#0102ff");
    }

    #[test]
    fn fades_ramp_at_both_ends() {
        let mut spec = TitleSpec::new(Template::CenteredTitle, ["Morocco"]);
        spec.fade_in = secs(1, 2);
        spec.fade_out = secs(1, 1);
        let duration = secs(5, 1);
        assert_eq!(spec.opacity_at(secs(-1, 24), duration), 0.0);
        assert_eq!(spec.opacity_at(Time::ZERO, duration), 0.0);
        assert!((spec.opacity_at(secs(1, 4), duration) - 0.5).abs() < 1e-6);
        assert_eq!(spec.opacity_at(secs(1, 2), duration), 1.0);
        assert_eq!(spec.opacity_at(secs(4, 1), duration), 1.0);
        assert!((spec.opacity_at(secs(9, 2), duration) - 0.5).abs() < 1e-6);
        assert_eq!(spec.opacity_at(duration, duration), 0.0);
        // The last frame of a 24 fps clip is still slightly visible.
        let last = spec.opacity_at(duration - secs(1, 24), duration);
        assert!((last - 1.0 / 24.0).abs() < 1e-6, "{last}");

        spec.fade_curve = FadeCurve::Smooth;
        assert!((spec.opacity_at(secs(1, 4), duration) - 0.5).abs() < 1e-6);
        assert!(spec.opacity_at(secs(1, 8), duration) < 0.25);

        // Overlapping fades in a short clip peak where they cross.
        spec.fade_curve = FadeCurve::Linear;
        let short = secs(1, 1);
        let peak = spec.opacity_at(secs(1, 3), short);
        assert!((peak - 2.0 / 3.0).abs() < 1e-6, "{peak}");

        // No fades: fully visible for the whole clip.
        spec.fade_in = Time::ZERO;
        spec.fade_out = Time::ZERO;
        assert_eq!(spec.opacity_at(Time::ZERO, duration), 1.0);
        assert_eq!(spec.opacity_at(duration - secs(1, 24), duration), 1.0);
    }

    #[test]
    fn fades_survive_extreme_times() {
        let mut spec = TitleSpec::new(Template::CenteredTitle, ["Morocco"]);
        spec.fade_out = secs(i64::MAX, 1);
        spec.fade_in = secs(1, i64::MAX);
        // `duration - t` overflows 64 bits here.
        let duration = secs(i64::MAX, 1);
        let t = secs(1, 3);
        assert_eq!(spec.opacity_at(t, duration), 1.0);
        assert_eq!(spec.opacity_at(secs(-i64::MAX, 1), duration), 0.0);
        let x = spec.opacity_at(secs(i64::MAX - 1, 1), duration);
        assert!((0.0..=1.0).contains(&x), "{x}");
    }

    #[test]
    fn lines_without_text_or_with_odd_numbers_still_load() {
        let json =
            r#"{"lines": [{"weight": 700}, {"text": "x", "size": -1e39, "tracking": 1e39}]}"#;
        let spec = TitleSpec::from_json(json).unwrap();
        assert_eq!(spec.lines[0].text, "");
        assert_eq!(spec.lines[0].weight, Some(700));
        // Out-of-range numbers are kept as far as `f32` goes and clamped at layout time.
        assert_eq!(spec.lines[1].size, Some(f32::MIN));
        let image = crate::render(&spec, 640, 360, crate::PixelFormat::Rgba8);
        assert!(!image.is_empty());
        // Wrong types are refused rather than guessed.
        assert!(TitleSpec::from_json(r#"{"lines": [{"text": 5}]}"#).is_err());
        assert!(TitleSpec::from_json(r#"{"lines": [{"weight": 70000}]}"#).is_err());
    }

    #[test]
    fn appearance_ignores_fades() {
        let a = TitleSpec::new(Template::CenteredTitle, ["Morocco"]);
        let mut b = a.clone();
        b.fade_in = secs(2, 1);
        b.fade_curve = FadeCurve::Smooth;
        b.lines[0].filled = Some("Morocco".into());
        assert_eq!(a.appearance_key(), b.appearance_key());
        b.lines[0].text.push('!');
        assert_ne!(a.appearance_key(), b.appearance_key());
    }
}
