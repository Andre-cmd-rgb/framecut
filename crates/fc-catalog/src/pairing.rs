//! Proxy pairing: is a proxy a faithful, lighter stand-in for its original?
//!
//! Two stages, so the cheap one never waits for the expensive one:
//!
//! 1. [`check_metadata`] compares the probes: frame count, duration (within one frame),
//!    nominal rate, stream start, rotation, displayed picture shape (pixel aspect ratio
//!    applied) and color tags. Instant.
//! 2. [`check_timestamps`] compares the presentation times of the first and last pictures.
//!    When a provider supports [`fc_media::MediaProvider::stream_times`] ([`packet_frame_span`]),
//!    those come directly from packet timestamps without decoding, which is cheap enough to run
//!    eagerly during import in every power profile. Providers without it fall back to
//!    [`decode_frame_span`], which decodes the first frame and the last group of pictures and
//!    stays deferred on battery; results are cached in both cases.
//!
//! A pairing is usable for preview only when both stages pass. Then original and proxy times
//! are the same ([`TimeMapping::IDENTITY`]).

use std::fmt;
use std::path::{Path, PathBuf};

use fc_core::{FrameRate, Time};
use fc_media::{
    ColorPrimaries, DecodePreferences, MediaError, ProviderRegistry, SourceDescription,
    StreamTimes, TransferCharacteristic, VideoStreamInfo,
};
use serde::{Deserialize, Serialize};

use crate::file::SourceFile;

/// Relative difference in displayed aspect ratio still treated as the same shape. Covers
/// rounding to even sizes when a proxy is scaled down.
pub const ASPECT_TOLERANCE: f64 = 0.005;

/// Presentation times of a stream's first and last decoded frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FrameSpan {
    pub first: Time,
    pub last: Time,
    /// How long the last one is shown, when the file says so.
    pub last_duration: Option<Time>,
}

impl FrameSpan {
    /// [`StreamTimes::last_length`].
    pub fn last_length(&self, usual: Option<Time>) -> Option<Time> {
        StreamTimes::from(*self).last_length(usual)
    }
}

impl From<StreamTimes> for FrameSpan {
    fn from(t: StreamTimes) -> FrameSpan {
        FrameSpan {
            first: t.first,
            last: t.last,
            last_duration: t.last_duration,
        }
    }
}

impl From<FrameSpan> for StreamTimes {
    fn from(s: FrameSpan) -> StreamTimes {
        StreamTimes {
            first: s.first,
            last: s.last,
            last_duration: s.last_duration,
            // A file that is says so in its description.
            cut_off: false,
        }
    }
}

/// Which file of a pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Side {
    Original,
    Proxy,
}

impl fmt::Display for Side {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Side::Original => "original",
            Side::Proxy => "proxy",
        })
    }
}

/// One reason a proxy cannot stand in for its original.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PairingIssue {
    MissingVideo {
        side: Side,
    },
    FrameCount {
        original: u64,
        proxy: u64,
    },
    /// Durations differ by more than one frame.
    Duration {
        original: Time,
        proxy: Time,
    },
    NominalRate {
        original: Option<FrameRate>,
        proxy: Option<FrameRate>,
    },
    StartTime {
        original: Time,
        proxy: Time,
    },
    Rotation {
        original: u16,
        proxy: u16,
    },
    /// The proxy displays a different picture shape. Only the displayed shape counts: a
    /// proxy stored 16:9 with 3:4 pixels shows the same 4:3 picture as a square-pixel 4:3
    /// original, and preview and thumbnails apply each file's own pixel aspect ratio.
    AspectRatio {
        original: PictureShape,
        proxy: PictureShape,
    },
    Primaries {
        original: ColorPrimaries,
        proxy: ColorPrimaries,
    },
    Transfer {
        original: TransferCharacteristic,
        proxy: TransferCharacteristic,
    },
    FirstTimestamp {
        original: Time,
        proxy: Time,
    },
    LastTimestamp {
        original: Time,
        proxy: Time,
    },
    /// The proxy could not be probed, or a file could not be decoded for verification.
    Unreadable {
        side: Side,
        message: String,
    },
}

/// A stored picture size and its pixel (sample) aspect ratio, before rotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PictureShape {
    pub width: u32,
    pub height: u32,
    /// Pixel width over pixel height, reduced; `(1, 1)` for square pixels.
    pub pixel_aspect: (u32, u32),
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

impl PictureShape {
    pub fn of(v: &VideoStreamInfo) -> PictureShape {
        let (n, d) = v
            .sample_aspect_ratio
            .filter(|&(n, d)| n > 0 && d > 0)
            .unwrap_or((1, 1));
        let g = gcd(n, d).max(1);
        PictureShape {
            width: v.width,
            height: v.height,
            pixel_aspect: (n / g, d / g),
        }
    }

    pub fn is_square(&self) -> bool {
        self.pixel_aspect == (1, 1)
    }

    /// Width over height of the stored pixels.
    pub fn storage_aspect(&self) -> f64 {
        f64::from(self.width) / f64::from(self.height.max(1))
    }

    /// Width over height as displayed, with the pixel aspect applied.
    pub fn display_aspect(&self) -> f64 {
        let (n, d) = self.pixel_aspect;
        self.storage_aspect() * f64::from(n) / f64::from(d.max(1))
    }

    /// The displayed size: width scaled by the pixel aspect.
    pub fn display_size(&self) -> (u32, u32) {
        let (n, d) = self.pixel_aspect;
        let w = u64::from(self.width) * u64::from(n) / u64::from(d.max(1));
        (w as u32, self.height)
    }
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= ASPECT_TOLERANCE * a.abs()
}

/// `16:9`, `4:3`, or `1.90:1` when the reduced ratio is unwieldy.
fn ratio_name(w: u32, h: u32) -> String {
    let g = gcd(w, h).max(1);
    let (a, b) = (w / g, h / g);
    if a <= 64 && b <= 64 {
        format!("{a}:{b}")
    } else {
        format!("{:.2}:1", f64::from(w) / f64::from(h.max(1)))
    }
}

fn rate_name(r: &Option<FrameRate>) -> String {
    r.map_or_else(|| "unknown".to_string(), |r| r.to_string())
}

impl fmt::Display for PairingIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use PairingIssue::*;
        match self {
            MissingVideo { side } => write!(f, "the {side} has no video stream"),
            FrameCount { original, proxy } => write!(
                f,
                "frame counts differ: the original has {original}, the proxy {proxy}"
            ),
            Duration { original, proxy } => write!(
                f,
                "durations differ by more than one frame: original {original}, proxy {proxy}"
            ),
            NominalRate { original, proxy } => write!(
                f,
                "frame rates differ: original {}, proxy {}",
                rate_name(original),
                rate_name(proxy)
            ),
            StartTime { original, proxy } => write!(
                f,
                "the streams start at different times: original {original}, proxy {proxy}"
            ),
            Rotation { original, proxy } => {
                write!(f, "rotations differ: original {original}°, proxy {proxy}°")
            }
            AspectRatio { original, proxy } => {
                let (o, p) = (original, proxy);
                let (od, pd) = (o.display_size(), p.display_size());
                let pixels = |s: &PictureShape| {
                    if s.is_square() {
                        "square pixels".to_string()
                    } else {
                        format!("{}:{} pixels", s.pixel_aspect.0, s.pixel_aspect.1)
                    }
                };
                write!(
                    f,
                    "the proxy shows a {} picture ({}×{}, {}) but the original is {} \
                     ({}×{}, {}); previewing with it would show a different picture shape",
                    ratio_name(pd.0, pd.1),
                    p.width,
                    p.height,
                    pixels(p),
                    ratio_name(od.0, od.1),
                    o.width,
                    o.height,
                    pixels(o)
                )
            }
            Primaries { original, proxy } => write!(
                f,
                "color primaries differ: original {original:?}, proxy {proxy:?}"
            ),
            Transfer { original, proxy } => write!(
                f,
                "transfer characteristics differ: original {original:?}, proxy {proxy:?}"
            ),
            FirstTimestamp { original, proxy } => write!(
                f,
                "the first frames have different timestamps: original {original}, proxy {proxy}"
            ),
            LastTimestamp { original, proxy } => write!(
                f,
                "the last frames have different timestamps: original {original}, proxy {proxy}"
            ),
            Unreadable { side, message } => write!(f, "could not read the {side}: {message}"),
        }
    }
}

fn abs_diff(a: Time, b: Time) -> Time {
    if a > b { a - b } else { b - a }
}

/// Stage 1: everything the probes can tell. Returns no issues when the proxy may stand in
/// for the original, pending timestamp verification.
pub fn check_metadata(
    original: &SourceDescription,
    proxy: &SourceDescription,
) -> Vec<PairingIssue> {
    let (Some((os, ov)), Some((ps, pv))) = (original.video(), proxy.video()) else {
        let mut issues = Vec::new();
        if original.video().is_none() {
            issues.push(PairingIssue::MissingVideo {
                side: Side::Original,
            });
        }
        if proxy.video().is_none() {
            issues.push(PairingIssue::MissingVideo { side: Side::Proxy });
        }
        return issues;
    };

    let mut issues = Vec::new();
    if let (Some(a), Some(b)) = (os.frame_count, ps.frame_count)
        && a != b
    {
        issues.push(PairingIssue::FrameCount {
            original: a,
            proxy: b,
        });
    }
    if ov.nominal_rate != pv.nominal_rate {
        issues.push(PairingIssue::NominalRate {
            original: ov.nominal_rate,
            proxy: pv.nominal_rate,
        });
    }
    let duration =
        |d: &SourceDescription, s: &fc_media::StreamDescription| s.duration.or(d.duration);
    if let (Some(a), Some(b)) = (duration(original, os), duration(proxy, ps)) {
        let one_frame = ov
            .nominal_rate
            .or(ov.average_rate)
            .map_or(Time::ZERO, FrameRate::frame_duration);
        if abs_diff(a, b) > one_frame {
            issues.push(PairingIssue::Duration {
                original: a,
                proxy: b,
            });
        }
    }
    let (a, b) = (
        os.start.unwrap_or(Time::ZERO),
        ps.start.unwrap_or(Time::ZERO),
    );
    if a != b {
        issues.push(PairingIssue::StartTime {
            original: a,
            proxy: b,
        });
    }
    if ov.rotation != pv.rotation {
        issues.push(PairingIssue::Rotation {
            original: ov.rotation,
            proxy: pv.rotation,
        });
    }
    // Only the displayed shape counts: preview and thumbnails apply each file's own pixel
    // aspect ratio, so an anamorphic proxy of a square-pixel original (or the reverse) shows
    // the same picture.
    let (so, sp) = (PictureShape::of(ov), PictureShape::of(pv));
    if !close(so.display_aspect(), sp.display_aspect()) {
        issues.push(PairingIssue::AspectRatio {
            original: so,
            proxy: sp,
        });
    }
    if ov.color.primaries != pv.color.primaries {
        issues.push(PairingIssue::Primaries {
            original: ov.color.primaries.clone(),
            proxy: pv.color.primaries.clone(),
        });
    }
    if ov.color.transfer != pv.color.transfer {
        issues.push(PairingIssue::Transfer {
            original: ov.color.transfer.clone(),
            proxy: pv.color.transfer.clone(),
        });
    }
    issues
}

/// Stage 2: decoded first and last presentation times must match exactly.
pub fn check_timestamps(original: FrameSpan, proxy: FrameSpan) -> Vec<PairingIssue> {
    let mut issues = Vec::new();
    if original.first != proxy.first {
        issues.push(PairingIssue::FirstTimestamp {
            original: original.first,
            proxy: proxy.first,
        });
    }
    if original.last != proxy.last {
        issues.push(PairingIssue::LastTimestamp {
            original: original.last,
            proxy: proxy.last,
        });
    }
    issues
}

/// Reads the first and last presentation times of a video stream from packet timestamps,
/// without decoding. Returns [`MediaError::Unsupported`] when no registered provider supports
/// [`fc_media::MediaProvider::stream_times`].
pub fn packet_frame_span(
    registry: &ProviderRegistry,
    path: &Path,
    stream: u32,
) -> Result<FrameSpan, MediaError> {
    Ok(registry.stream_times(path, stream)?.into())
}

/// First and last presentation times of a video stream, and whether it ends early: reads
/// packet timestamps when a provider supports them, and falls back to [`decode_frame_span`]
/// only when no provider supports packet-time scanning.
pub fn read_frame_span(
    registry: &ProviderRegistry,
    path: &Path,
    stream: u32,
    end_hint: Option<Time>,
    prefs: &DecodePreferences,
) -> Result<StreamTimes, MediaError> {
    match registry.stream_times(path, stream) {
        Ok(times) => Ok(times),
        Err(MediaError::Unsupported(_)) => {
            Ok(decode_frame_span(registry, path, stream, end_hint, prefs)?.into())
        }
        Err(e) => Err(e),
    }
}

/// Decodes the first frame, then seeks past the end so the session returns the last frame.
/// The seek lands on the last keyframe, so only the final group of pictures is decoded.
pub fn decode_frame_span(
    registry: &ProviderRegistry,
    path: &Path,
    stream: u32,
    end_hint: Option<Time>,
    prefs: &DecodePreferences,
) -> Result<FrameSpan, MediaError> {
    let mut session = registry.open_video(path, stream, prefs)?;
    let first = session
        .next_frame()?
        .ok_or_else(|| MediaError::Unsupported(format!("{} has no video frames", path.display())))?
        .pts;
    let past_end = end_hint.map_or(Time::from_secs_int(1 << 30), |end| {
        end + Time::from_secs_int(1)
    });
    session.seek(past_end)?;
    let (last, last_duration) = session
        .next_frame()?
        .map_or((first, None), |f| (f.pts, f.duration));
    Ok(FrameSpan {
        first,
        last,
        last_duration,
    })
}

/// Maps original times to proxy times. Verified camera proxies share timestamps with their
/// originals, so today this is always the identity; the type keeps callers honest about
/// which clock a time belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TimeMapping {
    offset: Time,
}

impl TimeMapping {
    pub const IDENTITY: TimeMapping = TimeMapping { offset: Time::ZERO };

    /// Proxy time minus original time.
    pub fn offset(self) -> Time {
        self.offset
    }

    pub fn is_identity(self) -> bool {
        self.offset == Time::ZERO
    }

    pub fn to_proxy(self, original: Time) -> Time {
        original + self.offset
    }

    pub fn to_original(self, proxy: Time) -> Time {
        proxy - self.offset
    }
}

/// A proxy found for an original, and what is known about it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProxyPairing {
    /// Absolute path of the proxy file.
    pub path: PathBuf,
    /// Its probe, unless it could not be read.
    pub file: Option<SourceFile>,
    /// Every failed check. Empty means usable so far.
    pub issues: Vec<PairingIssue>,
    /// Decoded first and last timestamps matched the original's.
    pub timestamps_verified: bool,
}

/// Where a pairing stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingStatus<'a> {
    /// Metadata and decoded timestamps match: use it for preview.
    Verified,
    /// Metadata matches; timestamps not decoded yet. Not used for preview until verified.
    Unverified,
    /// At least one check failed; never used in place of the original.
    NotUsable(&'a [PairingIssue]),
}

impl ProxyPairing {
    /// Runs the metadata checks, and the timestamp check too when both files already have
    /// decoded spans (for example from the cache).
    pub fn new(original: &SourceFile, path: PathBuf, proxy: SourceFile) -> ProxyPairing {
        let mut issues = check_metadata(&original.description, &proxy.description);
        let mut verified = false;
        if issues.is_empty()
            && let (Some(a), Some(b)) = (original.frame_span, proxy.frame_span)
        {
            issues = check_timestamps(a, b);
            verified = issues.is_empty();
        }
        ProxyPairing {
            path,
            file: Some(proxy),
            issues,
            timestamps_verified: verified,
        }
    }

    /// A proxy that exists but could not be probed.
    pub fn unreadable(path: PathBuf, message: String) -> ProxyPairing {
        ProxyPairing {
            path,
            file: None,
            issues: vec![PairingIssue::Unreadable {
                side: Side::Proxy,
                message,
            }],
            timestamps_verified: false,
        }
    }

    pub fn status(&self) -> PairingStatus<'_> {
        if !self.issues.is_empty() {
            PairingStatus::NotUsable(&self.issues)
        } else if self.timestamps_verified {
            PairingStatus::Verified
        } else {
            PairingStatus::Unverified
        }
    }

    pub fn usable_for_preview(&self) -> bool {
        self.status() == PairingStatus::Verified
    }

    /// Metadata passed and only the timestamp check is outstanding.
    pub fn needs_verification(&self) -> bool {
        self.status() == PairingStatus::Unverified
    }

    /// Original-to-proxy time mapping, only for a verified pairing.
    pub fn mapping(&self) -> Option<TimeMapping> {
        self.usable_for_preview().then_some(TimeMapping::IDENTITY)
    }

    /// The issues as one sentence each, for the UI.
    pub fn reasons(&self) -> Vec<String> {
        self.issues.iter().map(ToString::to_string).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{info_mut as info, tb, video_desc as video};

    #[test]
    fn matching_camera_proxy_passes() {
        let original = video(3840, 2160, 166, FrameRate::FPS_24);
        let proxy = video(1920, 1080, 166, FrameRate::FPS_24);
        assert_eq!(check_metadata(&original, &proxy), vec![]);
        // 720p proxy for a UHD original, and a proxy rounded to even sizes.
        assert_eq!(
            check_metadata(&original, &video(1280, 720, 166, FrameRate::FPS_24)),
            vec![]
        );
        let dci = video(4096, 2160, 166, FrameRate::FPS_24);
        assert_eq!(
            check_metadata(&dci, &video(2048, 1080, 166, FrameRate::FPS_24)),
            vec![]
        );
    }

    #[test]
    fn four_by_three_original_with_sixteen_by_nine_proxy_is_caught() {
        let original = video(1920, 1440, 124, FrameRate::FPS_24);
        let shape = |width, height, pixel_aspect| PictureShape {
            width,
            height,
            pixel_aspect,
        };
        let proxy = video(1920, 1080, 124, FrameRate::FPS_24);
        let issues = check_metadata(&original, &proxy);
        assert_eq!(
            issues,
            vec![PairingIssue::AspectRatio {
                original: shape(1920, 1440, (1, 1)),
                proxy: shape(1920, 1080, (1, 1)),
            }]
        );
        let text = issues[0].to_string();
        assert!(
            text.contains("shows a 16:9") && text.contains("4:3"),
            "{text}"
        );

        // A wrong squeeze is caught too: 16:9 storage with 4:3 pixels displays 64:27.
        let mut wrong = video(1920, 1080, 124, FrameRate::FPS_24);
        info(&mut wrong).sample_aspect_ratio = Some((4, 3));
        let issues = check_metadata(&original, &wrong);
        assert_eq!(
            issues,
            vec![PairingIssue::AspectRatio {
                original: shape(1920, 1440, (1, 1)),
                proxy: shape(1920, 1080, (4, 3)),
            }]
        );
        let text = issues[0].to_string();
        assert!(
            text.contains("shows a 64:27") && text.contains("4:3 pixels"),
            "{text}"
        );
    }

    #[test]
    fn anamorphic_proxy_with_the_same_displayed_shape_passes() {
        // The test set's C119/C120 proxies: stored 16:9 with 3:4 pixels, displayed 4:3 like
        // their square-pixel 1920x1440 originals.
        let original = video(1920, 1440, 124, FrameRate::FPS_24);
        let mut anamorphic = video(1920, 1080, 124, FrameRate::FPS_24);
        info(&mut anamorphic).sample_aspect_ratio = Some((3, 4));
        assert_eq!(check_metadata(&original, &anamorphic), vec![]);
        let shape = PictureShape::of(match &anamorphic.streams[0].kind {
            fc_media::StreamKind::Video(v) => v,
            _ => unreachable!(),
        });
        assert_eq!(shape.display_size(), (1440, 1080));
        // And the reverse: a squeezed original with a square-pixel proxy of the same shape.
        let mut squeezed = video(1440, 1080, 24, FrameRate::FPS_24);
        info(&mut squeezed).sample_aspect_ratio = Some((4, 3));
        assert_eq!(
            check_metadata(&squeezed, &video(1280, 720, 24, FrameRate::FPS_24)),
            vec![]
        );
    }

    #[test]
    fn matching_pixel_aspect_ratios_pass() {
        // An anamorphic original with a proxy using the same squeeze.
        let mut original = video(1440, 1080, 24, FrameRate::FPS_24);
        info(&mut original).sample_aspect_ratio = Some((4, 3));
        let mut proxy = video(960, 720, 24, FrameRate::FPS_24);
        info(&mut proxy).sample_aspect_ratio = Some((8, 6));
        assert_eq!(check_metadata(&original, &proxy), vec![]);
        // 1:1 is square.
        info(&mut proxy).sample_aspect_ratio = Some((1, 1));
        let mut square = video(3840, 2160, 24, FrameRate::FPS_24);
        info(&mut square).sample_aspect_ratio = Some((1, 1));
        assert_eq!(
            check_metadata(&square, &video(1920, 1080, 24, FrameRate::FPS_24)),
            vec![]
        );
    }

    #[test]
    fn counts_rates_rotation_and_color_must_match() {
        let original = video(3840, 2160, 166, FrameRate::FPS_24);

        let fewer = video(1920, 1080, 165, FrameRate::FPS_24);
        assert!(matches!(
            check_metadata(&original, &fewer)[..],
            [PairingIssue::FrameCount { .. }]
        ));

        let mut rate = video(1920, 1080, 166, FrameRate::FPS_24);
        info(&mut rate).nominal_rate = Some(FrameRate::new(24000, 1001));
        assert!(matches!(
            check_metadata(&original, &rate)[..],
            [PairingIssue::NominalRate { .. }]
        ));

        let mut turned = video(1920, 1080, 166, FrameRate::FPS_24);
        info(&mut turned).rotation = 90;
        assert!(matches!(
            check_metadata(&original, &turned)[..],
            [PairingIssue::Rotation { .. }]
        ));

        let mut graded = video(1920, 1080, 166, FrameRate::FPS_24);
        info(&mut graded).color.transfer = TransferCharacteristic::Bt709;
        info(&mut graded).color.primaries = ColorPrimaries::Bt709;
        let issues = check_metadata(&original, &graded);
        assert!(matches!(
            issues[..],
            [
                PairingIssue::Primaries { .. },
                PairingIssue::Transfer { .. }
            ]
        ));

        let mut late = video(1920, 1080, 166, FrameRate::FPS_24);
        late.streams[0].start = Some(Time::from_ticks(20, tb()));
        assert!(matches!(
            check_metadata(&original, &late)[..],
            [PairingIssue::StartTime { .. }]
        ));
    }

    #[test]
    fn duration_may_differ_by_up_to_one_frame() {
        let original = video(3840, 2160, 166, FrameRate::FPS_24);
        let one_frame = Time::from_ticks(20, tb());
        let mut close = video(1920, 1080, 166, FrameRate::FPS_24);
        close.streams[0].duration = Some(original.streams[0].duration.unwrap() + one_frame);
        assert_eq!(check_metadata(&original, &close), vec![]);
        close.streams[0].duration =
            Some(original.streams[0].duration.unwrap() + one_frame + Time::from_ticks(1, tb()));
        assert!(matches!(
            check_metadata(&original, &close)[..],
            [PairingIssue::Duration { .. }]
        ));
    }

    #[test]
    fn missing_video_is_reported_per_side() {
        let original = video(3840, 2160, 166, FrameRate::FPS_24);
        let mut audio_only = original.clone();
        audio_only.streams.clear();
        assert_eq!(
            check_metadata(&original, &audio_only),
            vec![PairingIssue::MissingVideo { side: Side::Proxy }]
        );
    }

    #[test]
    fn timestamps_must_match_exactly() {
        let t = |ticks| Time::from_ticks(ticks, tb());
        let a = FrameSpan {
            first: t(0),
            last: t(3300),
            last_duration: Some(t(20)),
        };
        assert_eq!(check_timestamps(a, a), vec![]);
        let unsaid = FrameSpan {
            last_duration: None,
            ..a
        };
        assert_eq!(
            check_timestamps(a, unsaid),
            vec![],
            "shown at the same time"
        );
        let shifted = FrameSpan { last: t(3320), ..a };
        assert_eq!(
            check_timestamps(a, shifted),
            vec![PairingIssue::LastTimestamp {
                original: t(3300),
                proxy: t(3320)
            }]
        );
    }

    #[test]
    fn identity_mapping() {
        let t = Time::from_ticks(1234, tb());
        let m = TimeMapping::IDENTITY;
        assert!(m.is_identity());
        assert_eq!(m.to_proxy(t), t);
        assert_eq!(m.to_original(t), t);
    }

    #[test]
    fn ratio_names() {
        assert_eq!(ratio_name(1920, 1080), "16:9");
        assert_eq!(ratio_name(1920, 1440), "4:3");
        assert_eq!(ratio_name(2160, 3840), "9:16");
        assert_eq!(ratio_name(1998, 1080), "37:20");
        assert_eq!(ratio_name(4096, 2163), "1.89:1");
    }
}
