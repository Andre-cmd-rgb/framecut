use std::io;
use std::path::{Path, PathBuf};

use fc_media::MediaError;

use crate::{ExportJob, Problem, ProblemKind};

/// Why an export did not produce a file. Messages are for people, and say what is wrong before
/// any path: the list of exports cuts off what doesn't fit. Match on the variant.
#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    /// No working encoder for the preset on this machine. Nothing was written.
    #[error("{preset} is not available on this machine: {reason}")]
    PresetUnavailable {
        preset: &'static str,
        reason: String,
    },
    #[error("nothing to export: the range holds no frames")]
    EmptyRange,
    #[error("{0} already exists")]
    OutputExists(PathBuf),
    #[error("refusing to write over source media {0}")]
    WouldOverwriteSource(PathBuf),
    /// The timeline can't be exported as it is, or the file can't go there: everything the
    /// check before the export found ([`crate::preflight`]), one per line. Nothing was
    /// written.
    #[error("{}", lines(.0))]
    Problems(Vec<Problem>),
    /// A picture or sound of a source couldn't be read while exporting. The message names the
    /// clip and the timeline time.
    #[error("{message} ({path})")]
    Decode { path: PathBuf, message: String },
    #[error("rendering: {0}")]
    Render(String),
    #[error("{}", writing(.0))]
    Write(#[from] MediaError),
    /// The file was written but doesn't match what was asked for; it was deleted.
    #[error("the written file failed validation: {0}")]
    Validation(String),
    #[error("{}", not_written(.path, .source))]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("export cancelled")]
    Cancelled,
}

fn writing(e: &MediaError) -> String {
    match e {
        MediaError::Io { path, source } => not_written(path, source),
        e => format!("writing: {e}"),
    }
}

/// Why the exported file at `path` couldn't be written, and what to do where that helps.
fn not_written(path: &Path, source: &io::Error) -> String {
    use io::ErrorKind::{
        FileTooLarge, NotFound, PermissionDenied, QuotaExceeded, ReadOnlyFilesystem, StorageFull,
    };
    let what = match source.kind() {
        StorageFull | QuotaExceeded => "the disk is full: free some space or export to another one",
        FileTooLarge => "the file got too large for this disk: export to another one",
        PermissionDenied | ReadOnlyFilesystem => {
            "Framecut may not write to this folder: choose another one"
        }
        NotFound => "the folder is gone: connect its disk again or choose another one",
        _ => return format!("{source} (writing {})", path.display()),
    };
    let folder = path.parent().unwrap_or(path);
    format!("{what} ({})", folder.display())
}

fn lines(problems: &[Problem]) -> String {
    let lines: Vec<String> = problems.iter().map(Problem::to_string).collect();
    lines.join("\n")
}

impl ExportError {
    /// The error for a job whose preflight found `problems` (at least one). One with the job
    /// itself has its own variant and comes first: it stands whatever is on the timeline.
    pub(crate) fn refused(job: &ExportJob, problems: Vec<Problem>) -> ExportError {
        let of = |kind| problems.iter().find(|p| p.kind == kind);
        if of(ProblemKind::EmptyRange).is_some() {
            ExportError::EmptyRange
        } else if of(ProblemKind::OverwritesSource).is_some() {
            ExportError::WouldOverwriteSource(job.output.clone())
        } else if of(ProblemKind::OutputExists).is_some() {
            ExportError::OutputExists(job.output.clone())
        } else if let Some(p) = of(ProblemKind::Encoder) {
            ExportError::PresetUnavailable {
                preset: job.preset.label(),
                reason: p.message.clone(),
            }
        } else {
            ExportError::Problems(problems)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    #[test]
    fn what_is_wrong_is_said_before_the_path() {
        let path = || PathBuf::from("films").join("Trip.framecut-partial-1.mp4");
        // The same from the writer and from what is done with the finished file.
        let failed = |kind| {
            let source = || Error::from(kind);
            let written = ExportError::from(MediaError::Io {
                path: path(),
                source: source(),
            });
            let finished = ExportError::Io {
                path: path(),
                source: source(),
            };
            assert_eq!(written.to_string(), finished.to_string());
            written.to_string()
        };
        for (kind, start) in [
            (ErrorKind::StorageFull, "the disk is full: free some space"),
            (
                ErrorKind::QuotaExceeded,
                "the disk is full: free some space",
            ),
            (ErrorKind::FileTooLarge, "the file got too large"),
            (ErrorKind::PermissionDenied, "Framecut may not write"),
            (ErrorKind::ReadOnlyFilesystem, "Framecut may not write"),
            (ErrorKind::NotFound, "the folder is gone"),
        ] {
            let text = failed(kind);
            assert!(text.starts_with(start), "{text}");
            assert!(text.ends_with(" (films)"), "{text}");
        }
        let other = failed(ErrorKind::TimedOut);
        assert!(other.starts_with("timed out (writing films"), "{other}");
        let unread = ExportError::Decode {
            path: path(),
            message: "Coast at 00:12 can't be read".into(),
        };
        let text = unread.to_string();
        assert!(
            text.starts_with("Coast at 00:12 can't be read (films"),
            "{text}"
        );
    }
}
