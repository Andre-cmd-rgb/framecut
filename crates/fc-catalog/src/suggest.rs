//! Input profile suggestion: source metadata in, a profile id and the reason out.
//!
//! The catalog only gathers hints; the profile files decide what matches (see
//! `fc_color::profile`). Hints use FFmpeg / H.273 names for color tags, plus every raw
//! container and video stream tag under its own name, so a profile file can match on
//! camera-specific tags without code changes.

use fc_color::profile::{SelectionReason, hint_keys};
use fc_color::{ProfileRegistry, Range, SourceHints, UnhandledTransfer, YuvMatrix};
use fc_media::{
    ColorPrimaries, ColorRange, MatrixCoefficients, SourceDescription, TransferCharacteristic,
};
use serde::{Deserialize, Serialize};

/// Container tags that name the camera maker, best first.
pub const MAKE_TAGS: &[&str] = &["com.apple.quicktime.make", "make"];
/// Container tags that name the camera model, best first.
pub const MODEL_TAGS: &[&str] = &["com.apple.quicktime.model", "model"];

pub(crate) fn primaries_tag(p: &ColorPrimaries) -> String {
    match p {
        ColorPrimaries::Bt601 => "smpte170m".into(),
        ColorPrimaries::Bt709 => "bt709".into(),
        ColorPrimaries::Bt2020 => "bt2020".into(),
        ColorPrimaries::DciP3 => "smpte431".into(),
        ColorPrimaries::DisplayP3 => "smpte432".into(),
        ColorPrimaries::Unknown => "unknown".into(),
        ColorPrimaries::Other(s) => s.clone(),
    }
}

pub(crate) fn matrix_tag(m: &MatrixCoefficients) -> String {
    match m {
        MatrixCoefficients::Bt601 => "smpte170m".into(),
        MatrixCoefficients::Bt709 => "bt709".into(),
        MatrixCoefficients::Bt2020Ncl => "bt2020nc".into(),
        MatrixCoefficients::Bt2020Cl => "bt2020c".into(),
        MatrixCoefficients::Rgb => "gbr".into(),
        MatrixCoefficients::Unknown => "unknown".into(),
        MatrixCoefficients::Other(s) => s.clone(),
    }
}

pub(crate) fn transfer_tag(t: &TransferCharacteristic) -> String {
    match t {
        TransferCharacteristic::Bt709 => "bt709".into(),
        TransferCharacteristic::Srgb => "iec61966-2-1".into(),
        TransferCharacteristic::Linear => "linear".into(),
        TransferCharacteristic::Pq => "smpte2084".into(),
        TransferCharacteristic::Hlg => "arib-std-b67".into(),
        TransferCharacteristic::Unknown => "unknown".into(),
        TransferCharacteristic::Other(s) => s.clone(),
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
            .cloned()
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
