//! Source identity: what makes an original the same movie wherever it is.
//!
//! A [`SourceIdentity`] is taken once per original at import, stored with its probe result
//! and saved in the project, so reopening a project can tell whether the file at a source's
//! path is still that source, and relinking can recognize it under another name or folder.
//!
//! It combines what the probe already knows (container duration, the video and audio stream
//! layout, the creation time tag) with the file size and a hash of two small fixed slices of
//! the content: the first and the last [`SLICE_BYTES`]. The head holds the container header
//! and the first coded pictures, which differ between any two recordings; the tail holds the
//! index of most camera files and the last pictures, so truncation, appended data and
//! rewritten indexes show. Reading 128 KiB with two reads costs well under a millisecond on
//! an SSD, so taking or checking an identity is near free in every power state, and it never
//! decodes. It does not prove that every byte in the middle is intact; that would mean
//! reading the whole file, which only an explicit integrity check should do.
//!
//! Comparison reports *what* differs ([`IdentityDifference`]), so the app can explain a
//! changed file instead of silently using it.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use fc_core::Time;
use fc_media::{MediaError, SourceDescription, StreamKind};
use serde::{Deserialize, Serialize};

use crate::day::{LOCAL_TIME_TAGS, UTC_TIME_TAGS};
use crate::error::CatalogError;
use crate::file::{SourceFile, absolute};
use crate::hash::Fnv128;
use crate::import::Importer;

/// Version of the identity recipe (slice size, hash, fields). Identities of different
/// formats compare only on their probed fields.
pub const IDENTITY_FORMAT: u32 = 1;

/// Bytes hashed at each end of a file.
pub const SLICE_BYTES: u64 = 64 * 1024;

/// One audio or video stream as the identity sees it: only properties that a re-probe of the
/// same file reports the same way. Data and unknown streams are left out, since providers
/// differ in which of those they list.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StreamSignature {
    Video {
        codec: String,
        width: u32,
        height: u32,
    },
    Audio {
        codec: String,
        sample_rate: u32,
        channels: u16,
    },
}

impl StreamSignature {
    /// The audio and video streams of a probe, in stream order.
    pub fn layout(desc: &SourceDescription) -> Vec<StreamSignature> {
        desc.streams
            .iter()
            .filter_map(|s| match &s.kind {
                StreamKind::Video(v) => Some(StreamSignature::Video {
                    codec: s.codec.clone(),
                    width: v.width,
                    height: v.height,
                }),
                StreamKind::Audio(a) => Some(StreamSignature::Audio {
                    codec: s.codec.clone(),
                    sample_rate: a.sample_rate,
                    channels: a.channels,
                }),
                StreamKind::Data | StreamKind::Unknown => None,
            })
            .collect()
    }
}

impl std::fmt::Display for StreamSignature {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StreamSignature::Video {
                codec,
                width,
                height,
            } => write!(f, "{codec} {width}x{height}"),
            StreamSignature::Audio {
                codec,
                sample_rate,
                channels,
            } => write!(f, "{codec} {sample_rate} Hz {channels} ch"),
        }
    }
}

/// Size and content hash of a file's two end slices, read in one open.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Slices {
    pub size: u64,
    /// 32 hex digits.
    pub hash: String,
}

/// Reads the first and last [`SLICE_BYTES`] of `path` (the whole file when it is smaller
/// than both) and hashes them together with the size. The size is the open file's, so it
/// matches the bytes that were hashed.
pub fn read_slices(path: &Path) -> std::io::Result<Slices> {
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    slices_of_start(&mut file, size)
}

/// [`read_slices`] of the first `size` bytes of `file`, as if it ended there.
fn slices_of_start(file: &mut std::fs::File, size: u64) -> std::io::Result<Slices> {
    let mut h = Fnv128::new();
    h.update(&IDENTITY_FORMAT.to_le_bytes());
    h.update(&size.to_le_bytes());
    if size <= 2 * SLICE_BYTES {
        // A file that shrank meanwhile fails here; one that grew is hashed up to `size`.
        let mut whole = vec![0u8; size as usize];
        file.read_exact(&mut whole)?;
        h.update(&whole);
    } else {
        let mut buf = vec![0u8; SLICE_BYTES as usize];
        file.read_exact(&mut buf)?;
        h.update(&buf);
        file.seek(SeekFrom::Start(size - SLICE_BYTES))?;
        file.read_exact(&mut buf)?;
        h.update(&buf);
    }
    Ok(Slices {
        size,
        hash: h.hex(),
    })
}

/// The creation time tag as written, from the container or else the video stream: the local
/// time tag first, then the UTC one.
pub fn creation_tag(desc: &SourceDescription) -> Option<String> {
    let video_tags = desc.video().map(|(s, _)| &s.tags);
    LOCAL_TIME_TAGS
        .iter()
        .chain(UTC_TIME_TAGS)
        .find_map(|k| {
            desc.tags
                .get(*k)
                .or_else(|| video_tags.and_then(|t| t.get(*k)))
                .map(|v| v.trim())
                .filter(|v| !v.is_empty())
        })
        .map(str::to_owned)
}

/// What identifies an original's content wherever it is. Serializable for the probe cache
/// and the project file.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SourceIdentity {
    /// [`IDENTITY_FORMAT`] when taken.
    pub format: u32,
    pub size: u64,
    /// Hash of the size and the two end slices (see [`read_slices`]).
    pub slices: String,
    /// The container's duration, when the probe knew it.
    #[serde(default)]
    pub duration: Option<Time>,
    /// Audio and video streams in order.
    #[serde(default)]
    pub streams: Vec<StreamSignature>,
    /// The creation time tag as written, if any.
    #[serde(default)]
    pub created: Option<String>,
}

/// One way a file differs from a saved identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityDifference {
    Size {
        saved: u64,
        found: u64,
    },
    /// The first or last bytes differ.
    Content,
    Duration {
        saved: Time,
        found: Time,
    },
    Streams {
        saved: Vec<StreamSignature>,
        found: Vec<StreamSignature>,
    },
    CreationTime {
        saved: String,
        found: String,
    },
}

impl std::fmt::Display for IdentityDifference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn list(s: &[StreamSignature]) -> String {
            if s.is_empty() {
                return "no audio or video".into();
            }
            s.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        }
        match self {
            IdentityDifference::Size { saved, found } => {
                write!(f, "size is {found} bytes, was {saved}")
            }
            IdentityDifference::Content => write!(f, "content differs"),
            IdentityDifference::Duration { saved, found } => write!(
                f,
                "length is {:.3} s, was {:.3} s",
                found.as_secs_f64(),
                saved.as_secs_f64()
            ),
            IdentityDifference::Streams { saved, found } => {
                write!(f, "streams are {}, were {}", list(found), list(saved))
            }
            IdentityDifference::CreationTime { saved, found } => {
                write!(f, "recorded {found}, was {saved}")
            }
        }
    }
}

/// Whether a file is the source a saved identity describes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityCheck {
    Same,
    Changed(Vec<IdentityDifference>),
    /// Nothing differs that could be compared, but the content could not be: the file has no
    /// identity (it could not be read) or the saved identity uses another recipe. Treat it as
    /// unconfirmed, not as the same file.
    Unverified,
}

impl SourceIdentity {
    /// The identity of a probed file whose slices were just read.
    pub fn new(desc: &SourceDescription, slices: Slices) -> SourceIdentity {
        SourceIdentity {
            format: IDENTITY_FORMAT,
            size: slices.size,
            slices: slices.hash,
            duration: desc.duration,
            streams: StreamSignature::layout(desc),
            created: creation_tag(desc),
        }
    }

    /// Reads `path`'s slices and builds its identity from `desc`, its probe.
    pub fn read(path: &Path, desc: &SourceDescription) -> std::io::Result<SourceIdentity> {
        Ok(SourceIdentity::new(desc, read_slices(path)?))
    }

    /// Whether `slices` are this identity's (same recipe, size and hash).
    pub fn same_slices(&self, slices: &Slices) -> bool {
        self.format == IDENTITY_FORMAT && self.size == slices.size && self.slices == slices.hash
    }

    /// Whether the file at `path` is longer than this source was and begins with it: the source
    /// is a copy that stopped halfway, and this is the whole file or more of it. The same two
    /// slices are read that identify the source, at the places they were taken from.
    pub fn is_start_of(&self, path: &Path) -> std::io::Result<bool> {
        let mut file = std::fs::File::open(path)?;
        if self.format != IDENTITY_FORMAT || file.metadata()?.len() <= self.size {
            return Ok(false);
        }
        Ok(self.same_slices(&slices_of_start(&mut file, self.size)?))
    }

    /// Whether both identities were taken with the same recipe from the same size and end
    /// slices: the same bytes as far as an identity can tell.
    pub fn same_bytes(&self, found: &SourceIdentity) -> bool {
        self.format == found.format && self.size == found.size && self.slices == found.slices
    }

    /// Whether the same end slices mean the same recording even under another name. Sound
    /// alone may begin and end in silence: the stems of one mix are equally long and share
    /// both ends, so there only a file of the same name is taken for the source.
    pub fn is_distinctive(&self) -> bool {
        self.streams
            .iter()
            .any(|s| matches!(s, StreamSignature::Video { .. }))
    }

    /// Everything that differs between this (saved) identity and `found`. Size and content
    /// always. Duration, streams and creation time come from a probe, not from the bytes:
    /// they are compared only when the bytes differ or cannot be compared (another recipe),
    /// and only when both sides know them. Identical bytes with other probed fields mean a
    /// provider reads the same file differently (another FFmpeg version, a fast and a full
    /// probe path, a fixed tag reader), which must not turn a source into another file.
    pub fn differences(&self, found: &SourceIdentity) -> Vec<IdentityDifference> {
        if self.same_bytes(found) {
            return Vec::new();
        }
        let mut out = Vec::new();
        if self.size != found.size {
            out.push(IdentityDifference::Size {
                saved: self.size,
                found: found.size,
            });
        }
        if self.format == found.format && self.slices != found.slices {
            out.push(IdentityDifference::Content);
        }
        if let (Some(saved), Some(now)) = (self.duration, found.duration)
            && saved != now
        {
            out.push(IdentityDifference::Duration { saved, found: now });
        }
        if !self.streams.is_empty() && !found.streams.is_empty() && self.streams != found.streams {
            out.push(IdentityDifference::Streams {
                saved: self.streams.clone(),
                found: found.streams.clone(),
            });
        }
        if let (Some(saved), Some(now)) = (&self.created, &found.created)
            && saved != now
        {
            out.push(IdentityDifference::CreationTime {
                saved: saved.clone(),
                found: now.clone(),
            });
        }
        out
    }

    /// Checks a file's identity (`None` when it has none) against this saved one.
    pub fn check(&self, found: Option<&SourceIdentity>) -> IdentityCheck {
        let Some(found) = found else {
            return IdentityCheck::Unverified;
        };
        let differences = self.differences(found);
        if !differences.is_empty() {
            IdentityCheck::Changed(differences)
        } else if self.format != found.format {
            IdentityCheck::Unverified
        } else {
            IdentityCheck::Same
        }
    }
}

/// What [`crate::Importer::check_source`] found at a source's path.
#[derive(Debug, Clone, PartialEq)]
pub enum SourceCheck {
    /// The saved source is there. The file is probed (through the cache) and identified.
    Same(Box<SourceFile>),
    /// A file is there, but it is not (or no longer) the saved source. Never use it in the
    /// source's place without asking.
    Changed {
        differences: Vec<IdentityDifference>,
        /// The file as probed, when it could be probed.
        file: Option<Box<SourceFile>>,
        /// Why it could not be probed, if it could not (a truncated file often cannot).
        probe_error: Option<String>,
    },
    /// The file matches on everything comparable, but its content could not be compared
    /// (see [`IdentityCheck::Unverified`]).
    Unverified(Box<SourceFile>),
    /// Nothing is at the path.
    Missing,
    /// Something is at the path but cannot be read: a folder, a locked file, no permission.
    Unreadable(String),
}

impl SourceCheck {
    pub fn is_same(&self) -> bool {
        matches!(self, SourceCheck::Same(_))
    }
}

impl Importer {
    /// Whether the file at `path` is still the source `saved` describes.
    ///
    /// Costs a stat, one open with two 64 KiB reads, and a probe only when the probe cache
    /// does not know the file as it is now. Never decodes. Safe to call on any thread.
    pub fn check_source(&self, path: &Path, saved: &SourceIdentity) -> SourceCheck {
        let path = absolute(path);
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => {
                return SourceCheck::Unreadable(format!("{} is not a file", path.display()));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return SourceCheck::Missing,
            Err(e) => return SourceCheck::Unreadable(format!("{}: {e}", path.display())),
        }
        match self.probe_fresh(&path) {
            Ok(file) => match saved.check(file.identity()) {
                IdentityCheck::Same => SourceCheck::Same(Box::new(file)),
                IdentityCheck::Unverified => SourceCheck::Unverified(Box::new(file)),
                IdentityCheck::Changed(differences) => SourceCheck::Changed {
                    differences,
                    file: Some(Box::new(file)),
                    probe_error: None,
                },
            },
            Err(CatalogError::Media(MediaError::NotFound(_))) => SourceCheck::Missing,
            Err(probe) => {
                // The provider cannot read it (often a truncated or damaged file). Compare
                // what can be compared without a probe.
                let slices = match read_slices(&path) {
                    Ok(s) => s,
                    Err(e) => return SourceCheck::Unreadable(format!("{}: {e}", path.display())),
                };
                let found = SourceIdentity {
                    format: IDENTITY_FORMAT,
                    size: slices.size,
                    slices: slices.hash,
                    duration: None,
                    streams: Vec::new(),
                    created: None,
                };
                let differences = saved.differences(&found);
                if differences.is_empty() {
                    // The same bytes as before, unreadable now: a provider problem, not a
                    // different file.
                    SourceCheck::Unreadable(probe.to_string())
                } else {
                    SourceCheck::Changed {
                        differences,
                        file: None,
                        probe_error: Some(probe.to_string()),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::video_desc;
    use fc_core::FrameRate;

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fc-catalog-identity-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn bytes(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u32).wrapping_mul(2_654_435_761).to_le_bytes()[1] ^ seed)
            .collect()
    }

    #[test]
    fn a_copy_that_stopped_halfway_is_the_start_of_the_whole_file() {
        let dir = temp("start");
        let path = dir.join("a.mov");
        let slice = SLICE_BYTES as usize;
        let whole = bytes(5 * slice, 0);
        let desc = video_desc(64, 36, 48, FrameRate::FPS_24);
        // A cut in a small file, which is hashed as a whole, and in a large one.
        for cut in [slice / 2, 2 * slice, 2 * slice + 1, 4 * slice + 7] {
            std::fs::write(&path, &whole[..cut]).unwrap();
            let half = SourceIdentity::read(&path, &desc).unwrap();
            let is_start = |b: &[u8]| {
                std::fs::write(&path, b).unwrap();
                half.is_start_of(&path).unwrap()
            };
            assert!(is_start(&whole), "cut at {cut}");
            assert!(is_start(&whole[..cut + 1]), "still being copied");
            assert!(!is_start(&whole[..cut]), "nothing was added");
            assert!(!is_start(&whole[..cut - 1]));
            let mut other = whole.clone();
            other[cut - 1] ^= 1;
            assert!(!is_start(&other), "another file");
            other[cut - 1] ^= 1;
            other[0] ^= 1;
            assert!(!is_start(&other));
            let older = SourceIdentity {
                format: 0,
                ..half.clone()
            };
            std::fs::write(&path, &whole).unwrap();
            assert!(!older.is_start_of(&path).unwrap(), "can't be compared");
        }
        assert!(
            SourceIdentity::read(&path, &desc)
                .unwrap()
                .is_start_of(&dir.join("gone"))
                .is_err()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn slices_see_both_ends_and_the_size_but_not_the_middle() {
        let dir = temp("slices");
        let len = 3 * SLICE_BYTES as usize + 17;
        let base = bytes(len, 0);
        let path = dir.join("a.mov");
        std::fs::write(&path, &base).unwrap();
        let a = read_slices(&path).unwrap();
        assert_eq!(a.size, len as u64);
        assert_eq!(a.hash.len(), 32);
        assert_eq!(read_slices(&path).unwrap(), a, "stable");

        let changed = |at: usize| {
            let mut b = base.clone();
            b[at] ^= 1;
            std::fs::write(&path, &b).unwrap();
            read_slices(&path).unwrap()
        };
        assert_ne!(changed(0), a, "first byte");
        assert_ne!(changed(SLICE_BYTES as usize - 1), a, "end of head slice");
        assert_ne!(changed(len - 1), a, "last byte");
        assert_ne!(
            changed(len - SLICE_BYTES as usize),
            a,
            "start of tail slice"
        );
        // Documented limit: the middle is not read.
        assert_eq!(changed(len / 2).hash, a.hash);

        std::fs::write(&path, &base[..len - 1]).unwrap();
        assert_ne!(read_slices(&path).unwrap().hash, a.hash, "truncated");

        // Small files are hashed whole, and two small files differ.
        std::fs::write(&path, b"tiny").unwrap();
        let tiny = read_slices(&path).unwrap();
        std::fs::write(&path, b"tinY").unwrap();
        assert_ne!(read_slices(&path).unwrap(), tiny);
        std::fs::write(&path, b"").unwrap();
        assert_eq!(read_slices(&path).unwrap().size, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn identity() -> SourceIdentity {
        let mut d = video_desc(3840, 2160, 166, FrameRate::FPS_24);
        d.tags.insert(
            "com.apple.quicktime.creationdate".into(),
            "2026-06-15T08:32:00+0200".into(),
        );
        SourceIdentity::new(
            &d,
            Slices {
                size: 31_910_686,
                hash: "0".repeat(32),
            },
        )
    }

    #[test]
    fn identity_takes_probe_fields() {
        let id = identity();
        assert_eq!(id.format, IDENTITY_FORMAT);
        assert_eq!(
            id.streams,
            vec![StreamSignature::Video {
                codec: "hevc".into(),
                width: 3840,
                height: 2160
            }]
        );
        assert_eq!(id.created.as_deref(), Some("2026-06-15T08:32:00+0200"));
        assert_eq!(id.duration, Some(FrameRate::FPS_24.time_of_frame(166)));
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(serde_json::from_str::<SourceIdentity>(&json).unwrap(), id);
    }

    #[test]
    fn differences_name_what_changed() {
        let saved = identity();
        assert_eq!(saved.check(Some(&saved.clone())), IdentityCheck::Same);
        assert_eq!(saved.check(None), IdentityCheck::Unverified);

        let mut found = saved.clone();
        found.size += 1;
        found.slices = "1".repeat(32);
        found.duration = Some(Time::from_secs_int(2));
        found.created = Some("2026-06-16T08:00:00+0200".into());
        found.streams.push(StreamSignature::Audio {
            codec: "aac".into(),
            sample_rate: 48_000,
            channels: 2,
        });
        let IdentityCheck::Changed(d) = saved.check(Some(&found)) else {
            panic!("must be changed");
        };
        assert_eq!(d.len(), 5, "{d:?}");
        assert!(matches!(d[0], IdentityDifference::Size { .. }));
        assert_eq!(d[1], IdentityDifference::Content);
        assert!(d.iter().all(|x| !x.to_string().is_empty()));

        // The same bytes read differently by another provider (or version) are the same
        // file: probed fields only explain differences in the bytes.
        let mut reread = saved.clone();
        reread.duration = Some(Time::from_secs_int(7));
        reread.created = Some("2026-06-15T06:32:00.000000Z".into());
        reread.streams = vec![StreamSignature::Video {
            codec: "h265".into(),
            width: 3840,
            height: 2176,
        }];
        assert_eq!(saved.check(Some(&reread)), IdentityCheck::Same);
        assert_eq!(reread.check(Some(&saved)), IdentityCheck::Same);
        assert!(saved.differences(&reread).is_empty());

        // Unknown on either side is not a difference.
        let mut vague = saved.clone();
        vague.duration = None;
        vague.created = None;
        vague.streams.clear();
        assert_eq!(saved.check(Some(&vague)), IdentityCheck::Same);
        assert_eq!(vague.check(Some(&saved)), IdentityCheck::Same);

        // Another recipe compares only what it can.
        let mut older = saved.clone();
        older.format = 0;
        older.slices = "x".into();
        assert_eq!(older.check(Some(&saved)), IdentityCheck::Unverified);
        older.size = 1;
        assert!(matches!(
            older.check(Some(&saved)),
            IdentityCheck::Changed(d) if d.len() == 1
        ));
    }

    #[test]
    fn saved_identities_without_optional_fields_load() {
        let json = r#"{"format":1,"size":10,"slices":"ab"}"#;
        let id: SourceIdentity = serde_json::from_str(json).unwrap();
        assert_eq!(id.duration, None);
        assert!(id.streams.is_empty());
    }
}
