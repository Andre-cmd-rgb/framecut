use std::path::PathBuf;

use fc_media::MediaError;

use crate::{ExportJob, Problem, ProblemKind};

/// Why an export did not produce a file. Messages are for people; match on the variant.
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
    #[error("decoding {path}: {message}")]
    Decode { path: PathBuf, message: String },
    #[error("rendering: {0}")]
    Render(String),
    #[error("{}", writing(.0))]
    Write(#[from] MediaError),
    /// The file was written but doesn't match what was asked for; it was deleted.
    #[error("the written file failed validation: {0}")]
    Validation(String),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("export cancelled")]
    Cancelled,
}

/// A disk that filled up while the export ran is said in words, before the long path.
fn writing(e: &MediaError) -> String {
    use std::io::ErrorKind::{QuotaExceeded, StorageFull};
    match e {
        MediaError::Io { path, source } if matches!(source.kind(), StorageFull | QuotaExceeded) => {
            let folder = path.parent().unwrap_or(path);
            format!(
                "the disk is full: free some space or export to another one ({})",
                folder.display()
            )
        }
        e => format!("writing: {e}"),
    }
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
    fn a_full_disk_is_said_first() {
        let failed = |kind| {
            let path = PathBuf::from("films").join("Trip.framecut-partial-1.mp4");
            ExportError::from(MediaError::Io {
                path,
                source: Error::from(kind),
            })
            .to_string()
        };
        for full in [ErrorKind::StorageFull, ErrorKind::QuotaExceeded] {
            assert_eq!(
                failed(full),
                "the disk is full: free some space or export to another one (films)"
            );
        }
        assert!(failed(ErrorKind::PermissionDenied).starts_with("writing: I/O error on films"));
    }
}
