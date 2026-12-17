//! What the catalog records about a file on disk: its size and modified time (the cache
//! identity), a hash of its first mebibyte (for relinking) and the probe result.

use std::cell::RefCell;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use fc_core::Time;
use fc_media::{SourceDescription, StreamDescription, VideoStreamInfo};
use serde::{Deserialize, Serialize};

use crate::hash::Fnv128;
use crate::pairing::FrameSpan;

/// How many leading bytes [`head_hash`] reads.
pub const HEAD_HASH_BYTES: u64 = 1 << 20;

/// A file time as seconds and nanoseconds since the Unix epoch (UTC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FileTime {
    pub secs: i64,
    pub nanos: u32,
}

impl FileTime {
    pub fn from_system(t: SystemTime) -> FileTime {
        match t.duration_since(UNIX_EPOCH) {
            Ok(d) => FileTime {
                secs: d.as_secs() as i64,
                nanos: d.subsec_nanos(),
            },
            Err(before) => {
                let d = before.duration();
                let (secs, nanos) = (d.as_secs() as i64, d.subsec_nanos());
                if nanos == 0 {
                    FileTime { secs: -secs, nanos }
                } else {
                    FileTime {
                        secs: -secs - 1,
                        nanos: 1_000_000_000 - nanos,
                    }
                }
            }
        }
    }
}

/// Size and modified time: if either changes, cached results for the file are stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileStamp {
    pub size: u64,
    pub modified: Option<FileTime>,
}

impl FileStamp {
    pub fn from_metadata(meta: &std::fs::Metadata) -> FileStamp {
        FileStamp {
            size: meta.len(),
            modified: meta.modified().ok().map(FileTime::from_system),
        }
    }

    pub fn read(path: &Path) -> std::io::Result<FileStamp> {
        let meta = std::fs::metadata(path)?;
        Ok(FileStamp::from_metadata(&meta))
    }
}

/// Hash of the first [`HEAD_HASH_BYTES`] of a file, as 32 hex digits. Cheap enough to take
/// at import, and enough (with name, size and duration) to recognize a moved file.
pub fn head_hash(path: &Path) -> std::io::Result<String> {
    thread_local! {
        static READ_BUF: RefCell<Vec<u8>> = RefCell::new(vec![0u8; 64 * 1024]);
    }
    let mut file = std::fs::File::open(path)?.take(HEAD_HASH_BYTES);
    let mut h = Fnv128::new();
    READ_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        Ok::<(), std::io::Error>(())
    })?;
    Ok(h.hex())
}

/// One probed file: the provider's description plus what the catalog measured itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceFile {
    /// The provider's probe. `description.path` is the file's absolute path.
    pub description: SourceDescription,
    pub stamp: FileStamp,
    /// Hash of the first mebibyte, taken for originals so they can be relinked.
    pub head_hash: Option<String>,
    /// Decoded first and last video frame times, once measured.
    pub frame_span: Option<FrameSpan>,
}

impl SourceFile {
    pub fn path(&self) -> &Path {
        &self.description.path
    }

    /// The file name, lossily converted for display and matching.
    pub fn file_name(&self) -> String {
        file_name_of(self.path())
    }

    /// The first video stream.
    pub fn video(&self) -> Option<(&StreamDescription, &VideoStreamInfo)> {
        self.description.video()
    }

    /// Video stream duration, else the container's.
    pub fn duration(&self) -> Option<Time> {
        self.video()
            .and_then(|(s, _)| s.duration)
            .or(self.description.duration)
    }
}

pub(crate) fn file_name_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The absolute form of `path`, without resolving links.
pub(crate) fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn file_time_handles_times_before_the_epoch() {
        let t = UNIX_EPOCH + Duration::new(1_781_000_000, 700);
        assert_eq!(
            FileTime::from_system(t),
            FileTime {
                secs: 1_781_000_000,
                nanos: 700
            }
        );
        let before = UNIX_EPOCH - Duration::new(2, 250_000_000);
        assert_eq!(
            FileTime::from_system(before),
            FileTime {
                secs: -3,
                nanos: 750_000_000
            }
        );
    }
}
