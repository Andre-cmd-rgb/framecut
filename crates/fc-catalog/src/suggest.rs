//! Input profile suggestion: source metadata in, a profile id and the reason out.
//!
//! The catalog only gathers hints; the profile files decide what matches (see
//! `fc_color::profile`). Hints use FFmpeg / H.273 names for color tags, plus every raw
//! container and video stream tag under its own name, so a profile file can match on
//! camera-specific tags without code changes.

use fc_color::profile::{SelectionReason, hint_keys};
use fc_color::{ProfileRegistry, Range, SourceHints, TaggedTransfer, UnhandledTransfer, YuvMatrix};
use fc_media::{
    ColorPrimaries, ColorRange, MatrixCoefficients, SourceDescription, TransferCharacteristic,
};
use serde::{Deserialize, Serialize};

/// Container tags that name the camera maker, best first.
pub const MAKE_TAGS: &[&str] = &["com.apple.quicktime.make", "make"];
/// Container tags that name the camera model, best first.
pub const MODEL_TAGS: &[&str] = &["com.apple.quicktime.model", "model"];

pub(crate) fn primaries_tag(p: &ColorPrimaries) -> &str {
    match p {
        ColorPrimaries::Bt601 => "smpte170m",
        ColorPrimaries::Bt709 => "bt709",
        ColorPrimaries::Bt2020 => "bt2020",
        ColorPrimaries::DciP3 => "smpte431",
        ColorPrimaries::DisplayP3 => "smpte432",
        ColorPrimaries::Unknown => "unknown",
        ColorPrimaries::Other(s) => s.as_str(),
    }
}

pub(crate) fn matrix_tag(m: &MatrixCoefficients) -> &str {
    match m {
        MatrixCoefficients::Bt601 => "smpte170m",
        MatrixCoefficients::Bt709 => "bt709",
        MatrixCoefficients::Bt2020Ncl => "bt2020nc",
        MatrixCoefficients::Bt2020Cl => "bt2020c",
        MatrixCoefficients::Rgb => "gbr",
        MatrixCoefficients::Unknown => "unknown",
        MatrixCoefficients::Other(s) => s.as_str(),
    }
}

pub(crate) fn transfer_tag(t: &TransferCharacteristic) -> &str {
    match t {
        TransferCharacteristic::Bt709 => "bt709",
        TransferCharacteristic::Srgb => "iec61966-2-1",
        TransferCharacteristic::Linear => "linear",
        TransferCharacteristic::Pq => "smpte2084",
        TransferCharacteristic::Hlg => "arib-std-b67",
        TransferCharacteristic::Unknown => "unknown",
        TransferCharacteristic::Other(s) => s.as_str(),
    }
}

/// The Y′CbCr matrix a source is tagged with, if `fc_color` can decode it.
pub(crate) fn yuv_matrix(m: &MatrixCoefficients) -> Option<YuvMatrix> {
    match m {
        MatrixCoefficients::Bt601 => Some(YuvMatrix::Bt601),
        MatrixCoefficients::Bt709 => Some(YuvMatrix::Bt709),
        MatrixCoefficients::Bt2020Ncl => Some(YuvMatrix::Bt2020Ncl),
        MatrixCoefficients::Other(s) => YuvMatrix::from_tag(s),
        _ => None,
    }
}

pub(crate) fn yuv_range(r: ColorRange) -> Option<Range> {
    match r {
        ColorRange::Limited => Some(Range::Limited),
        ColorRange::Full => Some(Range::Full),
        ColorRange::Unknown => None,
    }
}

/// Builds the hints `fc_color` matches profiles against: raw video stream tags, then raw
/// container tags (which win), then the well-known keys from the probe.
pub fn source_hints(desc: &SourceDescription) -> SourceHints {
    let mut hints = SourceHints::new();
    let video = desc.video();
    if let Some((stream, _)) = video {
        for (k, v) in &stream.tags {
            hints.insert(k.as_str(), v.as_str());
        }
    }
    for (k, v) in &desc.tags {
        hints.insert(k.as_str(), v.as_str());
    }
    if let Some((stream, info)) = video {
        hints.insert(hint_keys::CODEC, stream.codec.as_str());
        hints.insert(
            hint_keys::COLOR_PRIMARIES,
            primaries_tag(&info.color.primaries),
        );
        hints.insert(hint_keys::COLOR_MATRIX, matrix_tag(&info.color.matrix));
        hints.insert(
            hint_keys::COLOR_TRANSFER,
            transfer_tag(&info.color.transfer),
        );
        match info.color.range {
            ColorRange::Limited => hints.insert(hint_keys::COLOR_RANGE, "tv"),
            ColorRange::Full => hints.insert(hint_keys::COLOR_RANGE, "pc"),
            ColorRange::Unknown => {}
        }
    }
    let first_tag = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| desc.tags.get(*k).filter(|v| !v.trim().is_empty()))
            .map(String::as_str)
    };
    if let Some(make) = first_tag(MAKE_TAGS) {
        hints.insert(hint_keys::CAMERA_MAKE, make);
    }
    if let Some(model) = first_tag(MODEL_TAGS) {
        hints.insert(hint_keys::CAMERA_MODEL, model);
    }
    hints
}

/// Why a profile was (or was not) suggested.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SuggestionReason {
    /// A profile rule matched. `rule` is the rule's description from the profile file.
    Matched { score: u32, rule: String },
    /// Tagged PQ or HLG, which Framecut cannot convert yet. Nothing was guessed.
    UnhandledTransfer,
    /// No rule matched; the user has to choose.
    NoMatch,
    /// Audio only; input profiles apply to pictures.
    NotVideo,
}

/// The catalog's input profile suggestion for an original, kept apart from any user override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileSuggestion {
    /// The suggested profile id, such as `apple-log`.
    pub profile: Option<String>,
    pub reason: SuggestionReason,
    /// Set for PQ and HLG sources, so the UI can flag them.
    pub unhandled_transfer: Option<UnhandledTransfer>,
    /// Every matching profile id, best first, for the override menu.
    pub alternatives: Vec<String>,
}

impl ProfileSuggestion {
    /// A sentence for the inspector.
    pub fn explanation(&self) -> String {
        match (&self.reason, &self.profile) {
            (SuggestionReason::Matched { score, rule }, Some(id)) if rule.is_empty() => {
                format!("{id}: matched a profile rule (score {score})")
            }
            (SuggestionReason::Matched { score, rule }, Some(id)) => {
                format!("{id}: {rule} (score {score})")
            }
            (SuggestionReason::UnhandledTransfer, _) => {
                let kind = match self.unhandled_transfer {
                    Some(UnhandledTransfer::Pq) => "PQ (HDR10)",
                    Some(UnhandledTransfer::Hlg) => "HLG",
                    None => "an HDR transfer",
                };
                format!("tagged {kind}, which Framecut cannot convert yet")
            }
            (SuggestionReason::NotVideo, _) => "no picture to convert".into(),
            _ => "no profile matches this camera's metadata; choose one".into(),
        }
    }
}

/// Suggests an input profile for a probed original.
pub fn suggest_profile(desc: &SourceDescription, profiles: &ProfileRegistry) -> ProfileSuggestion {
    if desc.video().is_none() {
        return ProfileSuggestion {
            profile: None,
            reason: SuggestionReason::NotVideo,
            unhandled_transfer: None,
            alternatives: Vec::new(),
        };
    }
    let hints = source_hints(desc);
    let Ok(selection) = profiles.select(&hints, None) else {
        // Only an unknown override can fail, and there is none.
        return ProfileSuggestion {
            profile: None,
            reason: SuggestionReason::NoMatch,
            unhandled_transfer: None,
            alternatives: Vec::new(),
        };
    };
    let reason = match selection.reason {
        SelectionReason::Suggested { score } => SuggestionReason::Matched {
            score,
            rule: selection
                .suggestions
                .first()
                .map(|s| s.rule.description.clone())
                .unwrap_or_default(),
        },
        SelectionReason::UnhandledTransfer => SuggestionReason::UnhandledTransfer,
        SelectionReason::NoMatch | SelectionReason::UserOverride => SuggestionReason::NoMatch,
    };
    ProfileSuggestion {
        profile: selection.profile.map(|p| p.id.clone()),
        reason,
        unhandled_transfer: selection.unhandled_transfer,
        alternatives: selection
            .suggestions
            .iter()
            .map(|s| s.profile.id.clone())
            .collect(),
    }
}

/// The profile assumed for video that no profile rule recognizes and that is not tagged
/// HDR or wide gamut.
pub const DEFAULT_SDR_PROFILE: &str = "rec709";

/// Rules scoring at least this recognize a source (a camera, or explicit transfer tags).
/// Weaker rules only guess, such as "untagged video is usually Rec.709" or "BT.2020 without
/// a transfer tag is possibly a log recording".
pub const CONFIDENT_SCORE: u32 = 50;

/// Why a profile is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnownBasis {
    /// The user chose it.
    UserChoice,
    /// A profile rule recognized the source's metadata.
    Recognized { rule: String, score: u32 },
}

/// Why a profile is only assumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssumedBasis {
    /// Only a weak rule (below [`CONFIDENT_SCORE`]) matched.
    WeakMatch { rule: String, score: u32 },
    /// No rule matched; [`DEFAULT_SDR_PROFILE`] is assumed.
    NoMatch,
}

/// Why a source's colors cannot be converted correctly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnsupportedColor {
    /// Tagged PQ or HLG (HDR), which Framecut cannot convert yet.
    Hdr(UnhandledTransfer),
    /// Tagged with wide-gamut primaries (FFmpeg / H.273 name) that no profile recognizes:
    /// showing it as Rec.709 would change its colors.
    WideGamut { primaries: String },
    /// The chosen or suggested profile is not installed.
    MissingProfile(String),
}

/// What happens to a source's colors, stated explicitly so the app never assumes silently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileDiagnosis {
    /// The user chose the profile, or a rule recognized the source.
    Known { profile: String, basis: KnownBasis },
    /// The profile is a guess: flag it, and let the user confirm it (by choosing it, which
    /// makes it [`KnownBasis::UserChoice`]) or choose another.
    Assumed {
        profile: String,
        basis: AssumedBasis,
    },
    /// No profile converts this source correctly. `chosen` is the user's explicit choice,
    /// if any (it is used, with a warning); otherwise preview falls back to
    /// [`DEFAULT_SDR_PROFILE`], flagged, and exports are blocked.
    Unsupported {
        problem: UnsupportedColor,
        chosen: Option<String>,
    },
    /// Audio only.
    NotVideo,
}

/// What an export of a sequence using a source should do about its colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ExportGate {
    Allow,
    /// Export, but tell the user first (the colors rest on an assumption or an explicit
    /// choice for an unsupported source).
    Warn,
    /// Do not export until the user chooses a profile: the output would silently show
    /// wrong colors.
    Block,
}

fn wide_gamut(p: &ColorPrimaries) -> bool {
    matches!(
        p,
        ColorPrimaries::Bt2020 | ColorPrimaries::DciP3 | ColorPrimaries::DisplayP3
    )
}

impl ProfileDiagnosis {
    /// The profile to preview (and, unless blocked, export) with.
    pub fn preview_profile(&self) -> Option<&str> {
        match self {
            ProfileDiagnosis::Known { profile, .. } | ProfileDiagnosis::Assumed { profile, .. } => {
                Some(profile.as_str())
            }
            ProfileDiagnosis::Unsupported {
                chosen: Some(c), ..
            } => Some(c.as_str()),
            ProfileDiagnosis::Unsupported { chosen: None, .. } => Some(DEFAULT_SDR_PROFILE),
            ProfileDiagnosis::NotVideo => None,
        }
    }

    pub fn export_gate(&self) -> ExportGate {
        match self {
            ProfileDiagnosis::Known { .. } | ProfileDiagnosis::NotVideo => ExportGate::Allow,
            ProfileDiagnosis::Assumed { .. } => ExportGate::Warn,
            ProfileDiagnosis::Unsupported {
                chosen: Some(_), ..
            } => ExportGate::Warn,
            ProfileDiagnosis::Unsupported { chosen: None, .. } => ExportGate::Block,
        }
    }

    /// Whether the UI should flag the source (anything but a known profile or no video).
    pub fn needs_attention(&self) -> bool {
        self.export_gate() != ExportGate::Allow
    }

    /// A sentence for the inspector and the export preflight.
    pub fn explanation(&self) -> String {
        match self {
            ProfileDiagnosis::Known {
                profile,
                basis: KnownBasis::UserChoice,
            } => format!("{profile}: chosen by you"),
            ProfileDiagnosis::Known {
                profile,
                basis: KnownBasis::Recognized { rule, .. },
            } if rule.is_empty() => format!("{profile}: recognized from the clip's metadata"),
            ProfileDiagnosis::Known {
                profile,
                basis: KnownBasis::Recognized { rule, .. },
            } => format!("{profile}: {rule}"),
            ProfileDiagnosis::Assumed {
                profile,
                basis: AssumedBasis::WeakMatch { rule, .. },
            } => format!("{profile} assumed ({rule}); choose a profile to confirm"),
            ProfileDiagnosis::Assumed {
                profile,
                basis: AssumedBasis::NoMatch,
            } => format!(
                "{profile} assumed: no profile recognizes this clip's metadata; choose one to confirm"
            ),
            ProfileDiagnosis::Unsupported { problem, chosen } => {
                let what = match problem {
                    UnsupportedColor::Hdr(UnhandledTransfer::Pq) => {
                        "tagged PQ (HDR10), which Framecut cannot convert yet".to_string()
                    }
                    UnsupportedColor::Hdr(UnhandledTransfer::Hlg) => {
                        "tagged HLG (HDR), which Framecut cannot convert yet".to_string()
                    }
                    UnsupportedColor::WideGamut { primaries } => {
                        format!("tagged with {primaries} primaries, which no profile recognizes")
                    }
                    UnsupportedColor::MissingProfile(id) => {
                        format!("profile {id} is not installed")
                    }
                };
                match chosen {
                    Some(c) => format!("{what}; converting as {c} because you chose it"),
                    None => format!(
                        "{what}; previewed as {DEFAULT_SDR_PROFILE} and not exported until you choose a profile"
                    ),
                }
            }
            ProfileDiagnosis::NotVideo => "no picture to convert".into(),
        }
    }
}

/// Diagnoses a source's input profile from its probe, the catalog's suggestion and the
/// user's choice, against the profiles installed now.
pub fn diagnose_profile(
    desc: &SourceDescription,
    suggestion: &ProfileSuggestion,
    user_choice: Option<&str>,
    profiles: &ProfileRegistry,
) -> ProfileDiagnosis {
    let Some((_, video)) = desc.video() else {
        return ProfileDiagnosis::NotVideo;
    };
    let hdr = suggestion.unhandled_transfer.or_else(|| {
        TaggedTransfer::from_tag(Some(transfer_tag(&video.color.transfer))).unhandled()
    });
    let installed = |id: &str| profiles.get(id).is_some();
    if let Some(choice) = user_choice {
        return if !installed(choice) {
            ProfileDiagnosis::Unsupported {
                problem: UnsupportedColor::MissingProfile(choice.to_string()),
                chosen: None,
            }
        } else if let Some(t) = hdr {
            ProfileDiagnosis::Unsupported {
                problem: UnsupportedColor::Hdr(t),
                chosen: Some(choice.to_string()),
            }
        } else {
            ProfileDiagnosis::Known {
                profile: choice.to_string(),
                basis: KnownBasis::UserChoice,
            }
        };
    }
    if let Some(t) = hdr {
        return ProfileDiagnosis::Unsupported {
            problem: UnsupportedColor::Hdr(t),
            chosen: None,
        };
    }
    if let (SuggestionReason::Matched { score, rule }, Some(id)) =
        (&suggestion.reason, &suggestion.profile)
    {
        return if !installed(id) {
            ProfileDiagnosis::Unsupported {
                problem: UnsupportedColor::MissingProfile(id.clone()),
                chosen: None,
            }
        } else if *score >= CONFIDENT_SCORE {
            ProfileDiagnosis::Known {
                profile: id.clone(),
                basis: KnownBasis::Recognized {
                    rule: rule.clone(),
                    score: *score,
                },
            }
        } else {
            ProfileDiagnosis::Assumed {
                profile: id.clone(),
                basis: AssumedBasis::WeakMatch {
                    rule: rule.clone(),
                    score: *score,
                },
            }
        };
    }
    if wide_gamut(&video.color.primaries) {
        return ProfileDiagnosis::Unsupported {
            problem: UnsupportedColor::WideGamut {
                primaries: primaries_tag(&video.color.primaries).to_string(),
            },
            chosen: None,
        };
    }
    if !installed(DEFAULT_SDR_PROFILE) {
        return ProfileDiagnosis::Unsupported {
            problem: UnsupportedColor::MissingProfile(DEFAULT_SDR_PROFILE.to_string()),
            chosen: None,
        };
    }
    ProfileDiagnosis::Assumed {
        profile: DEFAULT_SDR_PROFILE.to_string(),
        basis: AssumedBasis::NoMatch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{info_mut, video_desc};
    use fc_core::FrameRate;

    fn iphone_log() -> SourceDescription {
        let mut d = video_desc(3840, 2160, 166, FrameRate::FPS_24);
        // As in the test clips: model and manufacturer, no make.
        d.tags.insert(
            "com.apple.quicktime.model".into(),
            "Apple iPhone 15 Pro 24mm".into(),
        );
        d.tags
            .insert("com.apple.proapps.manufacturer".into(), "Apple Inc.".into());
        d
    }

    #[test]
    fn hints_carry_tag_names_and_raw_tags() {
        let hints = source_hints(&iphone_log());
        assert_eq!(hints.get(hint_keys::COLOR_PRIMARIES), Some("bt2020"));
        assert_eq!(hints.get(hint_keys::COLOR_MATRIX), Some("bt2020nc"));
        assert_eq!(hints.get(hint_keys::COLOR_TRANSFER), Some("unknown"));
        assert_eq!(hints.get(hint_keys::COLOR_RANGE), Some("tv"));
        assert_eq!(hints.get(hint_keys::CODEC), Some("hevc"));
        assert_eq!(
            hints.get(hint_keys::CAMERA_MODEL),
            Some("Apple iPhone 15 Pro 24mm")
        );
        assert_eq!(hints.get(hint_keys::CAMERA_MAKE), None);
        assert_eq!(
            hints.get("com.apple.proapps.manufacturer"),
            Some("Apple Inc.")
        );
    }

    #[test]
    fn iphone_log_suggests_apple_log() {
        let s = suggest_profile(&iphone_log(), &ProfileRegistry::with_builtins());
        assert_eq!(s.profile.as_deref(), Some("apple-log"));
        assert!(
            matches!(s.reason, SuggestionReason::Matched { score: 80, .. }),
            "{s:?}"
        );
        assert_eq!(s.unhandled_transfer, None);
        assert!(
            s.explanation().starts_with("apple-log: Apple camera"),
            "{}",
            s.explanation()
        );
    }

    #[test]
    fn rec709_tagged_suggests_rec709() {
        let mut d = video_desc(3840, 2160, 114, FrameRate::FPS_24);
        let v = info_mut(&mut d);
        v.color.primaries = ColorPrimaries::Bt709;
        v.color.matrix = MatrixCoefficients::Bt709;
        v.color.transfer = TransferCharacteristic::Bt709;
        let s = suggest_profile(&d, &ProfileRegistry::with_builtins());
        assert_eq!(s.profile.as_deref(), Some("rec709"));
    }

    #[test]
    fn pq_and_hlg_are_flagged_not_guessed() {
        for (t, kind) in [
            (TransferCharacteristic::Pq, UnhandledTransfer::Pq),
            (TransferCharacteristic::Hlg, UnhandledTransfer::Hlg),
        ] {
            let mut d = iphone_log();
            info_mut(&mut d).color.transfer = t;
            let s = suggest_profile(&d, &ProfileRegistry::with_builtins());
            assert_eq!(s.profile, None);
            assert_eq!(s.reason, SuggestionReason::UnhandledTransfer);
            assert_eq!(s.unhandled_transfer, Some(kind));
        }
    }

    #[test]
    fn audio_only_has_no_profile() {
        let mut d = iphone_log();
        d.streams.clear();
        let s = suggest_profile(&d, &ProfileRegistry::with_builtins());
        assert_eq!(s.reason, SuggestionReason::NotVideo);
        assert_eq!(s.profile, None);
    }
}
