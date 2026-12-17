//! Input profiles: data files that say how to turn a source's signal into scene light.
//!
//! A profile is JSON, not code. It names a transfer curve family and its parameters, the
//! primaries and white point, the Y′CbCr matrix and range to assume when the file has no
//! tags, and rules that match it to source metadata. Supporting a new camera means adding a
//! file; only a new curve family needs code (see [`crate::transfer`]).
//!
//! ```json
//! {
//!   "format": 1,
//!   "id": "rec709",
//!   "name": "Rec.709",
//!   "transfer": { "family": "rec709" },
//!   "primaries": "rec709",
//!   "white_point": "d65",
//!   "yuv": { "matrix": "bt709", "range": "limited" },
//!   "match": [
//!     { "score": 50, "all": [ { "keys": ["color_transfer"], "equals": ["bt709"] } ] }
//!   ]
//! }
//! ```
//!
//! Matching only *suggests* a profile. The user's override always wins, and sources tagged
//! PQ or HLG are flagged as unhandled instead of being guessed at.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::primaries::{PrimariesSpec, RgbSpace, WhiteSpec, rgb_to_rgb_matrix};
use crate::transfer::{CurveError, TaggedTransfer, TransferCurve, UnhandledTransfer};
use crate::yuv::{BitDepth, Range, YuvFormat, YuvMatrix};
use crate::{Mat3, WORKING_SPACE};

/// The profile file format this crate reads and writes.
pub const PROFILE_FORMAT: u32 = 1;

/// The profiles compiled into Framecut, as `(file name, JSON)`.
pub const BUILTIN_PROFILES: &[(&str, &str)] = &[
    ("apple-log.json", include_str!("../profiles/apple-log.json")),
    ("rec709.json", include_str!("../profiles/rec709.json")),
];

/// An input profile, as stored in a profile file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputProfile {
    /// File format version; must be [`PROFILE_FORMAT`].
    pub format: u32,
    /// Stable identity saved in projects, such as `apple-log`. Lowercase ASCII letters,
    /// digits, `-`, `_` and `.`.
    pub id: String,
    /// Name shown to the user.
    pub name: String,
    /// Optional notes for the user.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// How the decoded signal maps to linear light.
    pub transfer: TransferCurve,
    /// RGB primaries of the decoded signal.
    pub primaries: PrimariesSpec,
    /// White point of the decoded signal.
    pub white_point: WhiteSpec,
    /// Y′CbCr matrix and range to assume when the source has no tags.
    pub yuv: YuvDefaults,
    /// Rules that suggest this profile for a source. Empty means "only by user choice".
    #[serde(default, rename = "match", skip_serializing_if = "Vec::is_empty")]
    pub match_rules: Vec<MatchRule>,
}

/// Y′CbCr defaults for sources without tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct YuvDefaults {
    /// Matrix to assume.
    pub matrix: YuvMatrix,
    /// Range to assume.
    pub range: Range,
}

/// One way a profile can match a source. Every condition must hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchRule {
    /// Why this rule exists, shown next to the suggestion.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Confidence; the highest-scoring rule across all profiles wins.
    pub score: u32,
    /// Conditions, all of which must hold. At least one.
    pub all: Vec<MatchCondition>,
}

impl MatchRule {
    /// Whether every condition holds for these hints.
    pub fn matches(&self, hints: &SourceHints) -> bool {
        !self.all.is_empty() && self.all.iter().all(|c| c.matches(hints))
    }
}

/// A test on one or more metadata keys. It holds when any listed key has a value that
/// equals one of `equals` or contains one of `contains` (ASCII case-insensitive, trimmed).
/// With neither list, any present value holds. With `or_missing`, it also holds when none
/// of the keys has a value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchCondition {
    /// Metadata keys to look at, such as [`hint_keys::COLOR_PRIMARIES`] or a raw container
    /// tag like `com.apple.quicktime.model`.
    pub keys: Vec<String>,
    /// Exact values, any of which satisfies the condition.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub equals: Vec<String>,
    /// Substrings, any of which satisfies the condition.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contains: Vec<String>,
    /// Also hold when none of the keys has a value.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub or_missing: bool,
}

impl MatchCondition {
    /// Whether the condition holds for these hints.
    pub fn matches(&self, hints: &SourceHints) -> bool {
        let mut any_present = false;
        for value in self.keys.iter().filter_map(|k| hints.get(k)) {
            any_present = true;
            let value = value.to_ascii_lowercase();
            let any_test = !self.equals.is_empty() || !self.contains.is_empty();
            let equal = self
                .equals
                .iter()
                .any(|e| value == e.trim().to_ascii_lowercase());
            let contained = self
                .contains
                .iter()
                .any(|c| value.contains(&c.trim().to_ascii_lowercase()));
            if !any_test || equal || contained {
                return true;
            }
        }
        !any_present && self.or_missing
    }
}

/// Well-known keys for [`SourceHints`]. The media catalog fills these from the source
/// description, using FFmpeg / H.273 names for color tags (`bt2020`, `bt2020nc`, `tv`,
/// `unknown`, ...). Raw container tags may be added under their own names.
pub mod hint_keys {
    /// Camera manufacturer, for example `Apple`.
    pub const CAMERA_MAKE: &str = "camera_make";
    /// Camera model, for example `iPhone 15 Pro`.
    pub const CAMERA_MODEL: &str = "camera_model";
    /// Codec name, for example `hevc` or `prores`.
    pub const CODEC: &str = "codec";
    /// Color primaries tag, for example `bt2020`.
    pub const COLOR_PRIMARIES: &str = "color_primaries";
    /// Y′CbCr matrix tag, for example `bt2020nc`.
    pub const COLOR_MATRIX: &str = "color_matrix";
    /// Transfer tag, for example `bt709`, `arib-std-b67` or `unknown`.
    pub const COLOR_TRANSFER: &str = "color_transfer";
    /// Range tag, `tv` or `pc`.
    pub const COLOR_RANGE: &str = "color_range";
}

/// Metadata about a source, used to suggest a profile. Keys are free-form strings; see
/// [`hint_keys`]. Empty values count as missing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceHints {
    values: BTreeMap<String, String>,
}

impl SourceHints {
    /// No hints.
    pub fn new() -> Self {
        SourceHints::default()
    }

    /// Adds a hint, builder style.
    pub fn with(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.insert(key, value);
        self
    }

    /// Adds or replaces a hint.
    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.values.insert(key.into(), value.into());
    }

    /// The trimmed value for a key, or `None` if missing or empty.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.values
            .get(key)
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
    }
}

impl InputProfile {
    /// Parses and validates a profile file.
    pub fn from_json(json: &str) -> Result<Self, ProfileError> {
        let profile: InputProfile = serde_json::from_str(json)?;
        profile.validate()?;
        Ok(profile)
    }

    /// Checks everything serde cannot: format version, id syntax, curve parameters, a usable
    /// color space and non-empty rules.
    pub fn validate(&self) -> Result<(), ProfileError> {
        if self.format != PROFILE_FORMAT {
            return Err(ProfileError::UnsupportedFormat {
                found: self.format,
                supported: PROFILE_FORMAT,
            });
        }
        let id_ok = !self.id.is_empty()
            && self
                .id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.".contains(&b));
        if !id_ok {
            return Err(ProfileError::InvalidId(self.id.clone()));
        }
        if self.name.trim().is_empty() {
            return Err(ProfileError::EmptyName);
        }
        self.transfer.validate()?;
        self.to_working_matrix()?;
        for (index, rule) in self.match_rules.iter().enumerate() {
            let reason = if rule.all.is_empty() {
                Some("a rule needs at least one condition")
            } else if rule.all.iter().any(|c| c.keys.is_empty()) {
                Some("a condition needs at least one key")
            } else {
                None
            };
            if let Some(reason) = reason {
                return Err(ProfileError::InvalidRule { index, reason });
            }
        }
        Ok(())
    }

    /// The profile's RGB space.
    pub fn space(&self) -> RgbSpace {
        RgbSpace {
            primaries: self.primaries.resolve(),
            white: self.white_point.resolve(),
        }
    }

    /// The matrix from this profile's linear RGB to the working space.
    pub fn to_working_matrix(&self) -> Result<Mat3, ProfileError> {
        rgb_to_rgb_matrix(&self.space(), &WORKING_SPACE).ok_or(ProfileError::DegenerateSpace)
    }

    /// The Y′CbCr format to decode with: the source's tags where present, otherwise this
    /// profile's defaults.
    pub fn yuv_format(
        &self,
        tagged_matrix: Option<YuvMatrix>,
        tagged_range: Option<Range>,
        depth: BitDepth,
    ) -> YuvFormat {
        YuvFormat {
            matrix: tagged_matrix.unwrap_or(self.yuv.matrix),
            range: tagged_range.unwrap_or(self.yuv.range),
            depth,
        }
    }

    /// The best matching rule and its score, if any rule matches.
    pub fn best_match(&self, hints: &SourceHints) -> Option<&MatchRule> {
        self.match_rules
            .iter()
            .filter(|r| r.matches(hints))
            .max_by_key(|r| r.score)
    }
}

/// Where a registered profile came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileOrigin {
    /// Compiled in ([`BUILTIN_PROFILES`]).
    BuiltIn,
    /// Loaded from a file.
    File(PathBuf),
    /// Added by code.
    Added,
}

/// A profile and its origin.
#[derive(Debug, Clone, PartialEq)]
pub struct RegisteredProfile {
    /// The profile.
    pub profile: InputProfile,
    /// Where it came from.
    pub origin: ProfileOrigin,
}

/// A profile whose rules match a source.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Suggestion<'a> {
    /// The matching profile.
    pub profile: &'a InputProfile,
    /// Score of the best matching rule.
    pub score: u32,
    /// The best matching rule.
    pub rule: &'a MatchRule,
}

/// Why [`ProfileRegistry::select`] chose what it chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionReason {
    /// The user picked the profile.
    UserOverride,
    /// The highest-scoring matching rule picked it.
    Suggested {
        /// Score of the winning rule.
        score: u32,
    },
    /// The source is tagged PQ or HLG, which is not handled yet; nothing was guessed.
    UnhandledTransfer,
    /// No rule matched; ask the user.
    NoMatch,
}

/// The result of choosing a profile for a source.
#[derive(Debug, Clone, PartialEq)]
pub struct Selection<'a> {
    /// The chosen profile, if any.
    pub profile: Option<&'a InputProfile>,
    /// Why.
    pub reason: SelectionReason,
    /// Set when the source is tagged with a transfer Framecut cannot convert yet. Also set
    /// under a user override, so the UI can keep showing the warning.
    pub unhandled_transfer: Option<UnhandledTransfer>,
    /// Every matching profile, best first, for the override menu.
    pub suggestions: Vec<Suggestion<'a>>,
}

/// What [`ProfileRegistry::load_dir`] did.
#[derive(Debug, Default)]
pub struct LoadReport {
    /// Ids of the profiles added, in file name order.
    pub loaded: Vec<String>,
    /// Files that were skipped and why.
    pub failed: Vec<(PathBuf, ProfileError)>,
}

/// All known input profiles: the built-ins plus any loaded from files.
#[derive(Debug, Clone, Default)]
pub struct ProfileRegistry {
    profiles: Vec<RegisteredProfile>,
}

impl ProfileRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        ProfileRegistry::default()
    }

    /// A registry holding [`BUILTIN_PROFILES`].
    pub fn with_builtins() -> Self {
        let mut registry = ProfileRegistry::new();
        for (file, json) in BUILTIN_PROFILES {
            let profile = InputProfile::from_json(json)
                .unwrap_or_else(|e| panic!("built-in profile {file} is invalid: {e}"));
            registry
                .insert(profile, ProfileOrigin::BuiltIn)
                .unwrap_or_else(|e| panic!("built-in profile {file}: {e}"));
        }
        registry
    }

    /// Validates and adds a profile. Ids must be unique.
    pub fn add(&mut self, profile: InputProfile) -> Result<(), ProfileError> {
        profile.validate()?;
        self.insert(profile, ProfileOrigin::Added)
    }

    fn insert(&mut self, profile: InputProfile, origin: ProfileOrigin) -> Result<(), ProfileError> {
        if self.get(&profile.id).is_some() {
            return Err(ProfileError::DuplicateId(profile.id));
        }
        self.profiles.push(RegisteredProfile { profile, origin });
        Ok(())
    }

    /// Loads every `*.json` file in `dir` (not recursive), in file name order. A bad file is
    /// reported and skipped; only an unreadable directory is an error.
    pub fn load_dir(&mut self, dir: &Path) -> Result<LoadReport, ProfileError> {
        let io_err = |source| ProfileError::Io {
            path: dir.to_path_buf(),
            source,
        };
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(dir).map_err(io_err)? {
            let path = entry.map_err(io_err)?.path();
            let is_json = path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("json"));
            if is_json && path.is_file() {
                paths.push(path);
            }
        }
        paths.sort();

        let mut report = LoadReport::default();
        for path in paths {
            let result = std::fs::read_to_string(&path)
                .map_err(|source| ProfileError::Io {
                    path: path.clone(),
                    source,
                })
                .and_then(|json| InputProfile::from_json(&json))
                .and_then(|profile| {
                    let id = profile.id.clone();
                    self.insert(profile, ProfileOrigin::File(path.clone()))?;
                    Ok(id)
                });
            match result {
                Ok(id) => report.loaded.push(id),
                Err(e) => report.failed.push((path, e)),
            }
        }
        Ok(report)
    }

    /// The profile with this id.
    pub fn get(&self, id: &str) -> Option<&InputProfile> {
        self.profiles
            .iter()
            .map(|r| &r.profile)
            .find(|p| p.id == id)
    }

    /// All profiles in registration order (built-ins first).
    pub fn profiles(&self) -> impl Iterator<Item = &RegisteredProfile> {
        self.profiles.iter()
    }

    /// Every profile with a matching rule, best score first. Ties keep registration order.
    pub fn suggest(&self, hints: &SourceHints) -> Vec<Suggestion<'_>> {
        let mut out: Vec<Suggestion<'_>> = self
            .profiles
            .iter()
            .filter_map(|r| {
                let rule = r.profile.best_match(hints)?;
                Some(Suggestion {
                    profile: &r.profile,
                    score: rule.score,
                    rule,
                })
            })
            .collect();
        out.sort_by_key(|s| std::cmp::Reverse(s.score));
        out
    }

    /// Chooses a profile: the user's override if given, otherwise the best suggestion,
    /// unless the source is tagged PQ or HLG.
    pub fn select(
        &self,
        hints: &SourceHints,
        user_override: Option<&str>,
    ) -> Result<Selection<'_>, ProfileError> {
        let unhandled_transfer =
            TaggedTransfer::from_tag(hints.get(hint_keys::COLOR_TRANSFER)).unhandled();
        let suggestions = self.suggest(hints);
        let (profile, reason) = if let Some(id) = user_override {
            let profile = self
                .get(id)
                .ok_or_else(|| ProfileError::UnknownProfile(id.to_owned()))?;
            (Some(profile), SelectionReason::UserOverride)
        } else if unhandled_transfer.is_some() {
            (None, SelectionReason::UnhandledTransfer)
        } else if let Some(best) = suggestions.first() {
            (
                Some(best.profile),
                SelectionReason::Suggested { score: best.score },
            )
        } else {
            (None, SelectionReason::NoMatch)
        };
        Ok(Selection {
            profile,
            reason,
            unhandled_transfer,
            suggestions,
        })
    }
}

/// Errors from reading, validating or looking up profiles.
#[derive(Debug, Error)]
pub enum ProfileError {
    /// The JSON is malformed or has unknown fields.
    #[error("profile JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// The file is for a different format version.
    #[error("profile format {found} is not supported (expected {supported})")]
    UnsupportedFormat {
        /// Version in the file.
        found: u32,
        /// Version this build reads.
        supported: u32,
    },
    /// The id is empty or has characters other than `a-z 0-9 - _ .`.
    #[error("invalid profile id {0:?}")]
    InvalidId(String),
    /// The name is empty.
    #[error("profile name is empty")]
    EmptyName,
    /// The transfer curve's parameters are unusable.
    #[error("profile transfer: {0}")]
    Transfer(#[from] CurveError),
    /// The primaries and white point do not define an invertible RGB space.
    #[error("profile primaries and white point are degenerate")]
    DegenerateSpace,
    /// A match rule is malformed.
    #[error("match rule {index}: {reason}")]
    InvalidRule {
        /// Position in the `match` list.
        index: usize,
        /// What is wrong.
        reason: &'static str,
    },
    /// Another profile already uses this id.
    #[error("duplicate profile id {0:?}")]
    DuplicateId(String),
    /// No profile has this id.
    #[error("unknown profile id {0:?}")]
    UnknownProfile(String),
    /// A file or directory could not be read.
    #[error("{path}: {source}")]
    Io {
        /// The path being read.
        path: PathBuf,
        /// The underlying error.
        source: std::io::Error,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer::AppleLog;

    /// Metadata from the iPhone 15 Pro test clips (Blackmagic Camera app, Apple Log):
    /// BT.2020 primaries and matrix, limited range, transfer "unknown".
    fn iphone_log_hints() -> SourceHints {
        SourceHints::new()
            .with(hint_keys::CODEC, "hevc")
            .with(hint_keys::COLOR_PRIMARIES, "bt2020")
            .with(hint_keys::COLOR_MATRIX, "bt2020nc")
            .with(hint_keys::COLOR_TRANSFER, "unknown")
            .with(hint_keys::COLOR_RANGE, "tv")
            .with("com.apple.quicktime.model", "Apple iPhone 15 Pro 13mm")
            .with("com.apple.proapps.manufacturer", "Apple Inc.")
            .with("com.apple.proapps.logNote", "")
    }

    #[test]
    fn builtins_load_and_validate() {
        let registry = ProfileRegistry::with_builtins();
        let ids: Vec<_> = registry.profiles().map(|r| r.profile.id.as_str()).collect();
        assert_eq!(ids, ["apple-log", "rec709"]);
        assert!(
            registry
                .profiles()
                .all(|r| r.origin == ProfileOrigin::BuiltIn)
        );

        let apple = registry.get("apple-log").unwrap();
        assert_eq!(apple.transfer, TransferCurve::AppleLog(AppleLog::PUBLISHED));
        assert_eq!(apple.space(), RgbSpace::REC2020);
        assert_eq!(apple.yuv.matrix, YuvMatrix::Bt2020Ncl);
        assert_eq!(apple.yuv.range, Range::Limited);
        assert_eq!(apple.to_working_matrix().unwrap(), Mat3::IDENTITY);

        let rec709 = registry.get("rec709").unwrap();
        assert_eq!(rec709.transfer, TransferCurve::Rec709);
        assert_eq!(rec709.space(), RgbSpace::REC709);
        assert_eq!(rec709.yuv.matrix, YuvMatrix::Bt709);
    }

    #[test]
    fn builtin_json_round_trips_through_serde() {
        for (file, json) in BUILTIN_PROFILES {
            let profile = InputProfile::from_json(json).unwrap();
            let again = InputProfile::from_json(&serde_json::to_string(&profile).unwrap())
                .unwrap_or_else(|e| panic!("{file}: {e}"));
            assert_eq!(again, profile);
        }
    }

    #[test]
    fn iphone_log_clip_suggests_apple_log() {
        let registry = ProfileRegistry::with_builtins();
        let selection = registry.select(&iphone_log_hints(), None).unwrap();
        assert_eq!(selection.profile.unwrap().id, "apple-log");
        assert!(matches!(
            selection.reason,
            SelectionReason::Suggested { .. }
        ));
        assert_eq!(selection.unhandled_transfer, None);
        // The proxy uses the same tags; the profile's YUV defaults agree with them.
        let apple = selection.profile.unwrap();
        let fmt = apple.yuv_format(
            YuvMatrix::from_tag("bt2020nc"),
            Range::from_tag("tv"),
            BitDepth::TEN,
        );
        assert_eq!(fmt.matrix, apple.yuv.matrix);
        assert_eq!(fmt.range, apple.yuv.range);
    }

    #[test]
    fn wide_gamut_unknown_transfer_still_suggests_apple_log_weakly() {
        let registry = ProfileRegistry::with_builtins();
        let hints = SourceHints::new()
            .with(hint_keys::COLOR_PRIMARIES, "bt2020")
            .with(hint_keys::COLOR_TRANSFER, "unknown");
        let selection = registry.select(&hints, None).unwrap();
        let Some(apple) = selection.profile else {
            panic!("expected a suggestion");
        };
        assert_eq!(apple.id, "apple-log");
        let SelectionReason::Suggested { score } = selection.reason else {
            panic!("expected a suggestion");
        };
        let strong = registry.select(&iphone_log_hints(), None).unwrap();
        assert!(matches!(strong.reason, SelectionReason::Suggested { score: s } if s > score));
    }

    #[test]
    fn rec709_sources_suggest_rec709() {
        let registry = ProfileRegistry::with_builtins();
        let tagged = SourceHints::new()
            .with(hint_keys::COLOR_PRIMARIES, "bt709")
            .with(hint_keys::COLOR_MATRIX, "bt709")
            .with(hint_keys::COLOR_TRANSFER, "bt709");
        let s = registry.select(&tagged, None).unwrap();
        assert_eq!(s.profile.unwrap().id, "rec709");
        // An untagged SDR file falls back to Rec.709 with a low score.
        let untagged = SourceHints::new().with(hint_keys::CODEC, "h264");
        let s = registry.select(&untagged, None).unwrap();
        assert_eq!(s.profile.unwrap().id, "rec709");
        assert!(matches!(s.reason, SelectionReason::Suggested { score } if score < 20));
        // An Apple-tagged iPhone file that is plain Rec.709 must not get Apple Log.
        let iphone_sdr = tagged.with("com.apple.quicktime.make", "Apple");
        assert_eq!(
            registry
                .select(&iphone_sdr, None)
                .unwrap()
                .profile
                .unwrap()
                .id,
            "rec709"
        );
    }

    #[test]
    fn hdr_sources_are_flagged_not_guessed() {
        let registry = ProfileRegistry::with_builtins();
        for (tag, expected) in [
            ("arib-std-b67", UnhandledTransfer::Hlg),
            ("smpte2084", UnhandledTransfer::Pq),
        ] {
            let hints = SourceHints::new()
                .with(hint_keys::COLOR_PRIMARIES, "bt2020")
                .with(hint_keys::COLOR_TRANSFER, tag)
                .with("com.apple.quicktime.make", "Apple");
            let s = registry.select(&hints, None).unwrap();
            assert_eq!(s.profile, None);
            assert_eq!(s.reason, SelectionReason::UnhandledTransfer);
            assert_eq!(s.unhandled_transfer, Some(expected));
            // The user can still override, and the warning stays visible.
            let s = registry.select(&hints, Some("apple-log")).unwrap();
            assert_eq!(s.profile.unwrap().id, "apple-log");
            assert_eq!(s.reason, SelectionReason::UserOverride);
            assert_eq!(s.unhandled_transfer, Some(expected));
        }
    }

    #[test]
    fn user_override_always_wins() {
        let registry = ProfileRegistry::with_builtins();
        let s = registry
            .select(&iphone_log_hints(), Some("rec709"))
            .unwrap();
        assert_eq!(s.profile.unwrap().id, "rec709");
        assert_eq!(s.reason, SelectionReason::UserOverride);
        assert_eq!(s.suggestions[0].profile.id, "apple-log");
        assert!(matches!(
            registry.select(&iphone_log_hints(), Some("s-log3")),
            Err(ProfileError::UnknownProfile(id)) if id == "s-log3"
        ));
    }

    #[test]
    fn conditions_follow_documented_semantics() {
        let hints = SourceHints::new()
            .with("a", " Apple iPhone ")
            .with("empty", "  ");
        let cond = |keys: &[&str], equals: &[&str], contains: &[&str], or_missing| MatchCondition {
            keys: keys.iter().map(|s| s.to_string()).collect(),
            equals: equals.iter().map(|s| s.to_string()).collect(),
            contains: contains.iter().map(|s| s.to_string()).collect(),
            or_missing,
        };
        assert!(cond(&["a"], &["apple iphone"], &[], false).matches(&hints));
        assert!(cond(&["a"], &[], &["IPHONE"], false).matches(&hints));
        assert!(cond(&["a"], &[], &[], false).matches(&hints));
        assert!(!cond(&["a"], &["apple"], &[], false).matches(&hints));
        assert!(!cond(&["a"], &["apple"], &[], true).matches(&hints));
        assert!(cond(&["missing", "a"], &[], &["phone"], false).matches(&hints));
        assert!(!cond(&["empty"], &[], &[], false).matches(&hints));
        assert!(cond(&["empty", "missing"], &["x"], &[], true).matches(&hints));
    }

    #[test]
    fn invalid_profiles_are_rejected() {
        let base = InputProfile::from_json(BUILTIN_PROFILES[1].1).unwrap();
        let check = |edit: &dyn Fn(&mut InputProfile)| {
            let mut p = base.clone();
            edit(&mut p);
            p.validate()
        };
        assert!(matches!(
            check(&|p| p.format = 2),
            Err(ProfileError::UnsupportedFormat { found: 2, .. })
        ));
        assert!(matches!(
            check(&|p| p.id = "Rec 709".into()),
            Err(ProfileError::InvalidId(_))
        ));
        assert!(matches!(
            check(&|p| p.name = " ".into()),
            Err(ProfileError::EmptyName)
        ));
        assert!(matches!(
            check(
                &|p| p.transfer = TransferCurve::Table(crate::transfer::TransferTable {
                    values: vec![1.0, 0.0]
                })
            ),
            Err(ProfileError::Transfer(_))
        ));
        assert!(matches!(
            check(&|p| p.match_rules[0].all.clear()),
            Err(ProfileError::InvalidRule { index: 0, .. })
        ));

        let unknown_field = BUILTIN_PROFILES[1].1.replacen("\"name\"", "\"nmae\"", 1);
        assert!(matches!(
            InputProfile::from_json(&unknown_field),
            Err(ProfileError::Json(_))
        ));

        let mut registry = ProfileRegistry::with_builtins();
        assert!(matches!(registry.add(base), Err(ProfileError::DuplicateId(id)) if id == "rec709"));
    }

    /// A unique, empty directory under the system temp dir, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir =
                std::env::temp_dir().join(format!("fc-color-{tag}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Adding a camera means adding a file: an S-Log3 profile that uses the existing
    /// `log_linear_toe` family and custom S-Gamut3 primaries loads without code changes.
    #[test]
    fn load_dir_adds_profiles_from_files() {
        let dir = TempDir::new("profiles");
        let d = (420.0 - 261.5 * 0.19f64.log10()) / 1023.0;
        let e = (171.210_294_692_9 - 95.0) / 0.011_25 / 1023.0;
        let s_log3 = format!(
            r#"{{
                "format": 1,
                "id": "s-log3",
                "name": "Sony S-Log3 / S-Gamut3",
                "transfer": {{ "family": "log_linear_toe", "cut": 0.01125, "a": 1.0, "b": 0.01,
                               "c": {c:?}, "d": {d:?}, "e": {e:?}, "f": {f:?} }},
                "primaries": {{ "red": {{"x": 0.730, "y": 0.280}}, "green": {{"x": 0.140, "y": 0.855}},
                                "blue": {{"x": 0.100, "y": -0.050}} }},
                "white_point": "d65",
                "yuv": {{ "matrix": "bt709", "range": "limited" }},
                "match": [{{ "score": 90, "all": [
                    {{ "keys": ["camera_make"], "equals": ["Sony"] }},
                    {{ "keys": ["com.sony.gamma"], "equals": ["s-log3-cine", "s-log3"] }}
                ] }}]
            }}"#,
            c = 261.5 / 1023.0,
            f = 95.0 / 1023.0,
        );
        std::fs::write(dir.0.join("s-log3.json"), s_log3).unwrap();
        std::fs::write(dir.0.join("broken.json"), "{ not json").unwrap();
        std::fs::write(dir.0.join("dupe.json"), BUILTIN_PROFILES[0].1).unwrap();
        std::fs::write(dir.0.join("notes.txt"), "ignored").unwrap();

        let mut registry = ProfileRegistry::with_builtins();
        let report = registry.load_dir(&dir.0).unwrap();
        assert_eq!(report.loaded, ["s-log3"]);
        let failed: Vec<_> = report
            .failed
            .iter()
            .map(|(p, _)| p.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(failed, ["broken.json", "dupe.json"]);
        assert!(matches!(report.failed[1].1, ProfileError::DuplicateId(_)));

        let s_log3 = registry.get("s-log3").unwrap();
        assert!((s_log3.transfer.from_linear(0.18) * 1023.0 - 420.0).abs() < 1e-9);
        let origin = &registry.profiles().last().unwrap().origin;
        assert_eq!(origin, &ProfileOrigin::File(dir.0.join("s-log3.json")));

        let sony = SourceHints::new()
            .with(hint_keys::CAMERA_MAKE, "Sony")
            .with("com.sony.gamma", "s-log3-cine");
        assert_eq!(
            registry.select(&sony, None).unwrap().profile.unwrap().id,
            "s-log3"
        );

        assert!(matches!(
            registry.load_dir(&dir.0.join("missing")),
            Err(ProfileError::Io { .. })
        ));
    }
}
