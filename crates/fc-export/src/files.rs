//! The files an export touches: its temporary file, held while it is written; publishing it
//! under the output's name; the files it must never replace; and what a crashed one left behind.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use fc_core::MediaId;
use fc_playback::grade::GradeParams;
use fc_power::PreviewCeiling;
use fc_timeline::{NO_MEDIA, Sequence};

use crate::{ExportContext, ExportError, ExportFiles, ExportJob};

/// What every temporary export file has in its name, between the output's stem and its
/// extension, followed by a token unique to the job.
pub const PARTIAL_MARKER: &str = ".framecut-partial-";

/// What a temporary file for `output` is named after.
fn temp_stem(output: &Path) -> OsString {
    output
        .file_stem()
        .map_or_else(|| "export".into(), OsString::from)
}

/// A temporary file name for `output` with `token`, next to it so publishing never crosses
/// volumes.
fn temp_candidate(output: &Path, token: &str) -> PathBuf {
    let mut name = temp_stem(output);
    name.push(PARTIAL_MARKER);
    name.push(token);
    // No trailing dot without an extension: Windows drops it, so the name would change.
    if let Some(ext) = output.extension() {
        name.push(".");
        name.push(ext);
    }
    output.with_file_name(name)
}

/// Whether `path` is a temporary file of an export to `output`, finished or not.
pub fn is_partial_of(path: &Path, output: &Path) -> bool {
    let (Some(name), Some(stem)) = (
        path.file_name().and_then(|n| n.to_str()),
        output.file_stem().and_then(|n| n.to_str()),
    ) else {
        return false;
    };
    path.parent() == output.parent()
        && name
            .strip_prefix(stem)
            .is_some_and(|rest| rest.starts_with(PARTIAL_MARKER))
}

/// Creates a new, empty temporary file for `output` with the first of `tokens` whose name is
/// free, and keeps it open. Creation is exclusive, so the file can't be anyone else's: an
/// existing file with that name, or another export's temporary file, is skipped and never
/// touched. While the returned handle is open nobody can rename, replace or delete the file
/// (with the platform's [`ExportFiles::create_held`]), so the writer, which opens it again
/// by name, writes into this file and never into one put in its place.
fn reserve_temp_with(
    output: &Path,
    tokens: impl IntoIterator<Item = String>,
    files: &ExportFiles,
) -> Result<(PathBuf, File), ExportError> {
    let mut last = None;
    for token in tokens {
        let path = temp_candidate(output, &token);
        match (files.create_held)(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(path),
            Err(source) => return Err(ExportError::Io { path, source }),
        }
    }
    Err(ExportError::Io {
        path: last.unwrap_or_else(|| output.to_path_buf()),
        source: std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "no free name for the temporary file",
        ),
    })
}

/// Reserves a temporary file for `output`, named after this process and a per-process
/// counter, and holds it (see [`reserve_temp_with`]).
pub(crate) fn reserve_temp(
    output: &Path,
    files: &ExportFiles,
) -> Result<(PathBuf, File), ExportError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    let stem = temp_stem(output).to_string_lossy().into_owned();
    // A name nobody claims later when the maker is unknown.
    let maker = (files.maker)().unwrap_or(0);
    reserve_temp_with(
        output,
        (0..64).map(|_| {
            let id = format!("{pid:x}-{:x}", NEXT.fetch_add(1, Ordering::Relaxed));
            format!("{id}-{:016x}", signature(maker, &stem, &id))
        }),
        files,
    )
}

/// Ends every temporary name an export makes: a checksum of the name's other parts and of who
/// made it ([`ExportFiles::maker`]). Names that only look like ours (typed by a person, a
/// renamed leftover someone kept, or another user's or computer's export) don't have it, so
/// [`sweep_leftovers`] never takes them for its own. FNV-1a, 64 bits.
fn signature(maker: u64, stem: &str, id: &str) -> u64 {
    let parts = ["framecut export", stem, id];
    maker
        .to_le_bytes()
        .into_iter()
        .chain(parts.iter().flat_map(|part| part.bytes().chain([0])))
        .fold(0xcbf2_9ce4_8422_2325, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
        })
}

/// Whether an export of `maker` made the file name `name` for its temporary file: marker, token
/// and the token's [`signature`] all fit together.
fn is_our_name(name: &str, maker: u64) -> bool {
    let Some((stem, rest)) = name.rsplit_once(PARTIAL_MARKER) else {
        return false;
    };
    let token = rest.split_once('.').map_or(rest, |(token, _)| token);
    token.rsplit_once('-').is_some_and(|(id, check)| {
        check.len() == 16 && u64::from_str_radix(check, 16) == Ok(signature(maker, stem, id))
    })
}

/// Deletes temporary files that exports ended by a crash, a power loss or the task manager
/// left in `folder`, and returns them. Only files whose name an export of this user on this
/// computer made (see [`is_our_name`]) and that no running export holds
/// ([`ExportFiles::remove_unused`]); everything else, links and folders included, stays. A
/// folder that can't be read has none.
///
/// [`crate::export`] does this in its output folder before it checks the space there. Call it
/// for other folders exports went to, at startup for example.
pub fn sweep_leftovers(folder: &Path, files: &ExportFiles) -> Vec<PathBuf> {
    let Some(maker) = (files.maker)() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|name| is_our_name(name, maker))
        })
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        // One that can't be deleted now is tried again by the next export.
        .filter(|path| (files.remove_unused)(path).unwrap_or(false))
        .collect()
}

/// How long renaming, linking or deleting an export's file keeps trying while another
/// program has the file open. On Windows a file open without delete sharing can't be
/// renamed, replaced or deleted, and virus scanners, the search indexer and thumbnailers
/// open new files right after they are written and let go a moment later. A file held for
/// longer (a player showing the previous export) fails after this.
const BUSY_RETRY: Duration = Duration::from_secs(5);

/// Whether waiting might fix `e`: anything but errors that say what the file system is or
/// holds. A sharing violation has no portable kind, so unknown errors count as busy.
fn may_be_busy(e: &io::Error) -> bool {
    use io::ErrorKind::*;
    !matches!(
        e.kind(),
        NotFound
            | AlreadyExists
            | InvalidInput
            | InvalidFilename
            | Unsupported
            | CrossesDevices
            | StorageFull
            | ReadOnlyFilesystem
            | QuotaExceeded
            | FileTooLarge
            | IsADirectory
            | NotADirectory
            | DirectoryNotEmpty
            | TooManyLinks
            | OutOfMemory
    )
}

/// Runs `op` until it succeeds, fails in a way waiting can't fix, or `budget` has passed,
/// sleeping between tries (10 ms, doubling up to 250 ms). Only failures wait.
fn retry_within<T>(budget: Duration, mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let started = Instant::now();
    let mut pause = Duration::from_millis(10);
    loop {
        match op() {
            Err(e) if may_be_busy(&e) && started.elapsed() + pause <= budget => {
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(250));
            }
            r => return r,
        }
    }
}

pub(crate) fn retry_busy<T>(op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    retry_within(BUSY_RETRY, op)
}

/// Deletes `path`, a temporary file this job created; gone already is fine.
pub(crate) fn remove_temp(path: &Path) -> io::Result<()> {
    retry_busy(|| match std::fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    })
}

/// Flushes the directory entry where the platform allows opening a directory as a file
/// (not Windows, where renaming and linking are recorded by the file system's journal).
pub(crate) fn sync_parent(path: &Path) {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty())
        && let Ok(dir) = std::fs::File::open(dir)
    {
        let _ = dir.sync_all();
    }
}

/// Moves the finished temporary file, the one `file` is open on, from `temp` to `output`,
/// and only that file: one put at `temp` in its place after the hold ended is never
/// published ([`ExportFiles::rename`]). Without `overwrite` an existing file at `output` is
/// never replaced, even one that appears at the last moment: the rename itself refuses a
/// taken name, atomically (a file system that can't do that fails the export instead of
/// checking first). With `overwrite` the file replaces what is there, also atomically.
/// Either way it waits a while for a file another program has open ([`BUSY_RETRY`]).
pub(crate) fn publish(
    file: &File,
    temp: &Path,
    output: &Path,
    overwrite: bool,
    files: &ExportFiles,
) -> Result<(), ExportError> {
    let result = retry_busy(|| (files.rename)(file, temp, output, overwrite));
    result.map_err(|source| match source.kind() {
        io::ErrorKind::AlreadyExists => ExportError::OutputExists(output.to_path_buf()),
        _ => ExportError::Io {
            path: output.to_path_buf(),
            source,
        },
    })
}

/// Publishes the finished file of `job` ([`publish`]) and returns where it is: at the job's
/// output, or under the next free name after it if the output can't be had and the job allows
/// that ([`ExportJob::or_next_name`]). A file of the project is never replaced, one that became
/// the output during the export included, nor one [`ExportJob::may_replace`] says no to.
pub(crate) fn publish_job(
    file: &File,
    temp: &Path,
    job: &ExportJob,
    ctx: &ExportContext,
) -> Result<PathBuf, ExportError> {
    let output = &job.output;
    let protected = protected_files(job, ctx);
    let refused = if job.overwrite && protected_at(output, &protected, &ctx.files).is_some() {
        ExportError::WouldOverwriteSource(output.clone())
    } else {
        let replace = job.overwrite && job.may_replace.as_ref().is_none_or(|m| m.ask(output));
        match publish(file, temp, output, replace, &ctx.files) {
            Ok(()) => return Ok(output.clone()),
            // Also one that a player keeps open, so it can't be replaced.
            Err(e) => e,
        }
    };
    if !job.or_next_name {
        return Err(refused);
    }
    for candidate in next_names(output) {
        if protected_at(&candidate, &protected, &ctx.files).is_some() {
            continue;
        }
        match publish(file, temp, &candidate, false, &ctx.files) {
            Ok(()) => return Ok(candidate),
            Err(ExportError::OutputExists(_)) => {}
            // The folder is gone or full: no other name helps, and the first error says more.
            Err(_) => break,
        }
    }
    Err(refused)
}

/// The names after `output`: `film (2).mp4`, `film (3).mp4`... for `film.mp4`, and
/// `film (3).mp4`... for `film (2).mp4`.
fn next_names(output: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    let stem = temp_stem(output).to_string_lossy().into_owned();
    let counted = stem.strip_suffix(')').and_then(|s| s.rsplit_once(" ("));
    let counted = counted.and_then(|(name, n)| Some((name.to_string(), n.parse::<u32>().ok()?)));
    let (name, from) = match counted {
        Some((name, n)) if (2..=9999).contains(&n) => (name, n + 1),
        _ => (stem, 2),
    };
    (from..from + 9999).map(move |n| {
        let mut file = OsString::from(format!("{name} ({n})"));
        if let Some(ext) = output.extension() {
            file.push(".");
            file.push(ext);
        }
        output.with_file_name(file)
    })
}

/// The name of the file at `path`, for messages.
pub(crate) fn file_name(path: &Path) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    name.to_string_lossy().into_owned()
}

/// Whether two names are equal without case, as file systems that ignore case may compare
/// them. Windows compares letter by letter in upper case, where `ſ` and `s`, or `ı` and `i`,
/// are one letter; Rust's lower case keeps those apart, so either case matching counts.
/// A false match only refuses an export.
fn same_text_without_case(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase() || a.to_uppercase() == b.to_uppercase()
}

/// `path` made absolute and normalized, without an extended-length prefix (`\\?\`,
/// `\\?\UNC\`), so both spellings of a Windows path compare equal.
fn plain_absolute(path: &Path) -> Option<String> {
    let s = std::path::absolute(path)
        .ok()?
        .to_string_lossy()
        .into_owned();
    Some(if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s
    })
}

/// Whether two paths name the same place, for files that don't exist (so have no identity
/// to compare): the same name without case, in the same folder. The folders are compared by
/// identity when both exist (which sees through short names, links, mapped drives and
/// extended-length spellings), else by their normalized spelling without case.
fn same_name(a: &Path, b: &Path, files: &ExportFiles) -> bool {
    let (Some(name_a), Some(name_b)) = (a.file_name(), b.file_name()) else {
        return false;
    };
    if !same_text_without_case(&name_a.to_string_lossy(), &name_b.to_string_lossy()) {
        return false;
    }
    let folder = |p: &Path| match p.parent() {
        Some(d) if d.as_os_str().is_empty() => PathBuf::from("."),
        Some(d) => d.to_path_buf(),
        None => PathBuf::new(),
    };
    let (dir_a, dir_b) = (folder(a), folder(b));
    if dir_a.is_dir()
        && dir_b.is_dir()
        && let Ok(same) = (files.same_file)(&dir_a, &dir_b)
    {
        return same;
    }
    match (plain_absolute(&dir_a), plain_absolute(&dir_b)) {
        (Some(a), Some(b)) => same_text_without_case(&a, &b),
        _ => false,
    }
}

/// Every file an export must never replace: the job's inventory (every file of the project)
/// and the files the sequence itself uses.
pub(crate) fn protected_files(job: &ExportJob, ctx: &ExportContext) -> Vec<PathBuf> {
    let mut files = job.protected.clone();
    for f in sequence_files(&job.sequence, ctx) {
        if !files.contains(&f) {
            files.push(f);
        }
    }
    files
}

/// The protected file `output` is, if any. An existing output is compared by identity
/// ([`ExportFiles::same_file`]: volume and file number with the platform's), which sees
/// through case, short names, links, aliases and other spellings; a missing one by name,
/// against protected files that are missing too.
pub(crate) fn protected_at(
    output: &Path,
    protected: &[PathBuf],
    files: &ExportFiles,
) -> Option<PathBuf> {
    if !output.exists() {
        return protected
            .iter()
            .find(|p| !p.exists() && same_name(p, output, files))
            .cloned();
    }
    protected
        .iter()
        .find(|p| {
            p.exists()
                && match (files.same_file)(p, output) {
                    Ok(same) => same,
                    // A file system that can't identify files (some network shares):
                    // compare where links lead.
                    Err(_) => same_resolved(p, output),
                }
        })
        .cloned()
}

/// Whether two existing paths lead to the same place after resolving links.
fn same_resolved(a: &Path, b: &Path) -> bool {
    matches!(
        (std::fs::canonicalize(a), std::fs::canonicalize(b)),
        (Ok(a), Ok(b)) if a == b
    )
}

/// The temporary file this job created: held open while it is written (see
/// [`reserve_temp_with`]) and deleted unless it was published. Declared before the
/// encode thread writing it, so the thread has stopped and closed the file by the time
/// this runs, also when the export thread panics.
pub(crate) struct TempFile {
    pub path: Option<PathBuf>,
    pub held: Option<File>,
}

impl Drop for TempFile {
    fn drop(&mut self) {
        // Our own hold would stop the deletion too.
        self.held = None;
        if let Some(p) = self.path.take() {
            let _ = remove_temp(&p);
        }
    }
}
/// Files of every clip in `seq`, inside the export range or not: each media's original and
/// its preview sources (camera or generated proxies), and the LUTs of clip grades. An export
/// must never replace one.
fn sequence_files(seq: &Sequence, ctx: &ExportContext) -> Vec<PathBuf> {
    let clips = || seq.tracks().flat_map(|t| t.clips());
    let media: HashSet<MediaId> = clips()
        .map(|c| c.media)
        .filter(|&m| m != NO_MEDIA)
        .collect();
    let mut files: Vec<PathBuf> = Vec::new();
    for lut in clips().filter_map(|c| GradeParams::from_operations(&c.operations)?.lut) {
        if !files.contains(&lut) {
            files.push(lut);
        }
    }
    for m in media {
        let sources = [
            ctx.resolver.original(m),
            ctx.resolver.preview(m, PreviewCeiling::ProxyAtViewerSize),
            ctx.resolver
                .preview(m, PreviewCeiling::OriginalsAtViewerSize),
        ];
        // Music and voice-overs have no picture source.
        let sounds = [ctx.resolver.audio(m, true), ctx.resolver.audio(m, false)];
        let paths = sources.into_iter().flatten().map(|s| s.path);
        for path in paths.chain(sounds.into_iter().flatten().map(|s| s.path)) {
            if !files.contains(&path) {
                files.push(path);
            }
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The standard library's file operations, with a held temporary file on Windows the way
    /// the platform adapter holds it: no delete sharing.
    const FILES: ExportFiles = ExportFiles {
        #[cfg(windows)]
        create_held: |path| {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_SHARE_READ_WRITE: u32 = 1 | 2;
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .share_mode(FILE_SHARE_READ_WRITE)
                .open(path)
        },
        maker: || Some(ME),
        ..ExportFiles::PORTABLE
    };

    /// Who makes the files here.
    const ME: u64 = 7;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "framecut-run-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn temp_file_sits_next_to_the_output() {
        let out = Path::new("exports").join("film.mp4");
        let temp = temp_candidate(&out, "1f-0");
        assert_eq!(
            temp,
            Path::new("exports").join("film.framecut-partial-1f-0.mp4")
        );
        assert!(is_partial_of(&temp, &out));
        assert!(!is_partial_of(&out, &out));
        assert!(!is_partial_of(
            &Path::new("elsewhere").join("film.framecut-partial-1f-0.mp4"),
            &out
        ));
        // No trailing dot without an extension (Windows would drop it).
        assert_eq!(
            temp_candidate(Path::new("film"), "2"),
            Path::new("film.framecut-partial-2")
        );
    }

    #[test]
    fn the_next_names_count_on() {
        let names =
            |output: &str| -> Vec<PathBuf> { next_names(Path::new(output)).take(2).collect() };
        let paths = |a: &str, b: &str| [PathBuf::from(a), PathBuf::from(b)];
        assert_eq!(
            names("out/film.mp4"),
            paths("out/film (2).mp4", "out/film (3).mp4")
        );
        assert_eq!(names("film (2).mp4"), paths("film (3).mp4", "film (4).mp4"));
        // Not a count: part of the name.
        assert_eq!(
            names("Rome (2026b)"),
            paths("Rome (2026b) (2)", "Rome (2026b) (3)")
        );
        assert_eq!(names("a (0).mov"), paths("a (0) (2).mov", "a (0) (3).mov"));
        assert_eq!(names("(2).mov"), paths("(2) (2).mov", "(2) (3).mov"));
    }

    #[test]
    fn reserving_never_touches_an_existing_file() {
        let dir = scratch("reserve");
        let out = dir.join("film.mp4");
        // Someone's file sits at the first name, and the old fixed temporary name is taken.
        let taken = temp_candidate(&out, "a");
        std::fs::write(&taken, b"keep me").unwrap();
        let old = dir.join("film.framecut-partial.mp4");
        std::fs::write(&old, b"keep me too").unwrap();
        let (temp, held) =
            reserve_temp_with(&out, ["a".to_string(), "b".to_string()], &FILES).unwrap();
        assert_eq!(temp, temp_candidate(&out, "b"));
        assert_eq!(std::fs::read(&taken).unwrap(), b"keep me");
        assert_eq!(std::fs::read(&old).unwrap(), b"keep me too");
        // Every name taken: an error, still nothing touched.
        assert!(reserve_temp_with(&out, ["a".to_string(), "b".to_string()], &FILES).is_err());
        assert_eq!(std::fs::read(&taken).unwrap(), b"keep me");
        // Held: the writer reaches it by name, nobody can put another file in its place.
        std::fs::write(&temp, b"frames").unwrap();
        if cfg!(windows) {
            assert!(std::fs::remove_file(&temp).is_err());
            assert!(std::fs::rename(&taken, &temp).is_err());
            assert_eq!(std::fs::read(&temp).unwrap(), b"frames");
        }
        drop(held);
        // The real names differ per call.
        let (x, y) = (
            reserve_temp(&out, &FILES).unwrap().0,
            reserve_temp(&out, &FILES).unwrap().0,
        );
        assert_ne!(x, y);
        assert!(is_partial_of(&x, &out) && is_partial_of(&y, &out));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A finished temporary file for `out` with `bytes`, no longer held.
    fn finished(out: &Path, bytes: &[u8]) -> PathBuf {
        let (temp, held) = reserve_temp(out, &FILES).unwrap();
        std::fs::write(&temp, bytes).unwrap();
        drop(held);
        temp
    }

    /// The handle publishing moves the file by, as the export opens it.
    fn opened(temp: &Path) -> File {
        File::open(temp).unwrap()
    }

    #[test]
    fn only_names_an_export_made_are_ours() {
        let out = Path::new("exports").join("My film.v2.mov");
        let files = ExportFiles {
            create_held: |path| {
                let name = path.file_name().unwrap().to_str().unwrap();
                assert!(is_our_name(name, ME), "{name}");
                assert!(!is_our_name(name, 8), "another user or computer");
                // The same name with anything changed isn't.
                assert!(!is_our_name(&name.replacen("My", "Our", 1), ME), "renamed");
                assert!(!is_our_name(&name.replacen("partial-", "partial-1", 1), ME));
                assert!(!is_our_name(&format!("copy of {name}"), ME));
                Err(io::ErrorKind::PermissionDenied.into())
            },
            ..FILES
        };
        assert!(reserve_temp(&out, &files).is_err());
        for name in [
            "film.framecut-partial.mov",
            "film.framecut-partial-1a2b-0.mov",
            "film.framecut-partial-1a2b-0-0123456789abcdef.mov",
            "film.framecut-partial-.mov",
            "film.mov",
        ] {
            assert!(!is_our_name(name, ME), "{name}");
        }
    }

    #[test]
    fn sweeping_removes_only_our_unused_files() {
        let dir = scratch("sweep");
        let out = dir.join("film.mov");
        let left = finished(&out, b"half a film");
        let busy = finished(&dir.join("busy.mov"), b"being written");
        let named = dir.join("film.framecut-partial-1a2b-0.mov");
        std::fs::write(&named, b"someone's").unwrap();
        // A folder with one of our names.
        let folder = finished(&dir.join("folder"), b"");
        std::fs::remove_file(&folder).unwrap();
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("inside.txt"), b"kept").unwrap();

        let files = ExportFiles {
            remove_unused: |path| {
                let name = path.file_name().unwrap().to_string_lossy();
                assert!(
                    name.starts_with("film") || name.starts_with("busy"),
                    "{name}"
                );
                if name.starts_with("busy") {
                    return Ok(false);
                }
                std::fs::remove_file(path).map(|()| true)
            },
            ..FILES
        };
        // Another user or computer, or one that doesn't know who it is, finds nothing.
        let others: [fn() -> Option<u64>; 2] = [|| Some(8), || None];
        for maker in others {
            let others = ExportFiles { maker, ..files };
            assert_eq!(sweep_leftovers(&dir, &others), Vec::<PathBuf>::new());
        }
        assert_eq!(sweep_leftovers(&dir, &files), [left.as_path()]);
        assert!(!left.exists());
        assert_eq!(std::fs::read(&busy).unwrap(), b"being written");
        assert_eq!(std::fs::read(&named).unwrap(), b"someone's");
        assert!(folder.join("inside.txt").exists());
        assert!(sweep_leftovers(&dir.join("missing"), &files).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn publishing_replaces_only_when_asked() {
        let dir = scratch("publish");
        let out = dir.join("film.mp4");
        std::fs::write(&out, b"old").unwrap();
        let temp = finished(&out, b"new");
        let err = publish(&opened(&temp), &temp, &out, false, &FILES).unwrap_err();
        assert!(matches!(err, ExportError::OutputExists(_)), "{err}");
        assert_eq!(std::fs::read(&out).unwrap(), b"old");
        assert_eq!(std::fs::read(&temp).unwrap(), b"new");

        publish(&opened(&temp), &temp, &out, true, &FILES).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"new");
        assert!(!temp.exists());

        // A free name: moved, no second name left behind.
        let free = dir.join("free.mp4");
        let temp = finished(&free, b"fresh");
        publish(&opened(&temp), &temp, &free, false, &FILES).unwrap();
        assert_eq!(std::fs::read(&free).unwrap(), b"fresh");
        assert!(!temp.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn racing_publishers_never_replace_each_other() {
        let dir = scratch("race");
        let out = dir.join("film.mp4");
        for round in 0..20 {
            let temps: Vec<PathBuf> = (0..4)
                .map(|i| finished(&out, format!("{round}-{i}").as_bytes()))
                .collect();
            let wins: Vec<bool> = std::thread::scope(|s| {
                let racers: Vec<_> = temps
                    .iter()
                    .map(|t| s.spawn(|| publish(&opened(t), t, &out, false, &FILES)))
                    .collect();
                racers
                    .into_iter()
                    .map(|r| match r.join().unwrap() {
                        Ok(()) => true,
                        Err(ExportError::OutputExists(_)) => false,
                        Err(e) => panic!("{e}"),
                    })
                    .collect()
            });
            // Exactly one name went to the output; every loser still has its own file.
            assert_eq!(wins.iter().filter(|w| **w).count(), 1, "round {round}");
            let content = std::fs::read(&out).unwrap();
            for (i, (t, won)) in temps.iter().zip(&wins).enumerate() {
                let mine = format!("{round}-{i}").into_bytes();
                if *won {
                    assert_eq!(content, mine);
                    assert!(!t.exists());
                } else {
                    assert_eq!(std::fs::read(t).unwrap(), mine);
                    std::fs::remove_file(t).unwrap();
                }
            }
            std::fs::remove_file(&out).unwrap();
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_errors_waiting_can_fix_are_retried() {
        let budget = Duration::from_secs(5);
        // Busy twice, then free.
        let mut tries = 0;
        let r = retry_within(budget, || {
            tries += 1;
            if tries < 3 {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            } else {
                Ok(tries)
            }
        });
        assert_eq!(r.unwrap(), 3);
        // A sharing violation has no portable kind; it counts as busy.
        assert!(may_be_busy(&io::Error::other("in use")));
        // Answers about the file system are final at once.
        for kind in [io::ErrorKind::AlreadyExists, io::ErrorKind::NotFound] {
            let mut tries = 0;
            let r: io::Result<()> = retry_within(budget, || {
                tries += 1;
                Err(kind.into())
            });
            assert_eq!((r.unwrap_err().kind(), tries), (kind, 1));
        }
        // Busy for good: gives up once the budget is spent, not before.
        let t = Instant::now();
        let r: io::Result<()> = retry_within(Duration::from_millis(100), || {
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert!(r.is_err());
        let spent = t.elapsed();
        assert!(
            spent >= Duration::from_millis(60) && spent < Duration::from_secs(2),
            "{spent:?}"
        );
    }

    /// Opens `path` the way a player or a virus scanner may: reading, without letting
    /// anyone delete or rename it until the handle closes `after` from now.
    #[cfg(windows)]
    fn hold(path: &Path, after: Duration) -> std::thread::JoinHandle<()> {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)
            .unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(after);
            drop(file);
        })
    }

    #[cfg(windows)]
    #[test]
    fn publishing_waits_for_a_program_holding_the_files_for_a_moment() {
        let dir = scratch("busy");
        // Replacing an output a program has open.
        let out = dir.join("film.mp4");
        std::fs::write(&out, b"old").unwrap();
        let temp = finished(&out, b"new");
        let held = hold(&out, Duration::from_millis(400));
        // What the plain rename did before: it fails while the file is held.
        assert!(std::fs::rename(&temp, &out).is_err());
        publish(&opened(&temp), &temp, &out, true, &FILES).unwrap();
        held.join().unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"new");
        assert!(!temp.exists());

        // A temporary file held while it is deleted.
        let temp = finished(&dir.join("free.mp4"), b"stale");
        let held = hold(&temp, Duration::from_millis(400));
        assert!(std::fs::remove_file(&temp).is_err());
        remove_temp(&temp).unwrap();
        held.join().unwrap();
        assert!(!temp.exists());

        // Held longer than the wait: an error, and both files as they were.
        let out = dir.join("held.mp4");
        std::fs::write(&out, b"old").unwrap();
        let temp = finished(&out, b"new");
        let held = hold(&out, Duration::from_millis(800));
        let r = retry_within(Duration::from_millis(100), || std::fs::rename(&temp, &out));
        assert!(r.is_err());
        held.join().unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"old");
        assert_eq!(std::fs::read(&temp).unwrap(), b"new");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn protected_files_are_found_by_identity_not_spelling() {
        let dir = scratch("identity");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let file = dir.join("a.mov");
        std::fs::write(&file, b"x").unwrap();
        let other = dir.join("b.mov");
        std::fs::write(&other, b"y").unwrap();
        let alias = dir.join("alias.mov");
        std::fs::write(&alias, b"x").unwrap();
        let protected = [file.clone()];

        // The platform decides what is the same file (fc-platform compares volume and file
        // numbers); here `alias.mov` stands for another name of `a.mov`.
        let identity = ExportFiles {
            same_file: |a, b| {
                let key = |p: &Path| {
                    let name = p.file_name().unwrap().to_string_lossy().to_lowercase();
                    if name == "alias.mov" {
                        "a.mov".to_string()
                    } else {
                        name
                    }
                };
                Ok(key(a) == key(b))
            },
            ..FILES
        };
        let found = |p: &Path| protected_at(p, &protected, &identity).is_some();
        assert!(found(&file));
        assert!(found(&alias), "another name of a protected file");
        assert!(!found(&other));

        // A file system that can't identify files: links resolved and compared.
        let unknown = ExportFiles {
            same_file: |_, _| Err(io::ErrorKind::Unsupported.into()),
            ..FILES
        };
        let found = |p: &Path| protected_at(p, &protected, &unknown).is_some();
        assert!(found(&dir.join("sub").join("..").join("a.mov")));
        assert!(!found(&other));

        // An output that doesn't exist only matches a missing protected file, by name.
        assert!(protected_at(&dir.join("new.mp4"), &protected, &identity).is_none());
        let missing = dir.join("offline.mov");
        let spelled = dir.join("OFFLINE.MOV");
        assert!(protected_at(&spelled, std::slice::from_ref(&missing), &identity).is_some());
        // In a folder spelled another way: folders are compared by identity.
        let around = dir.join("sub").join("..").join("Offline.mov");
        assert!(protected_at(&around, std::slice::from_ref(&missing), &FILES).is_some());
        assert!(
            protected_at(
                &dir.join("sub").join("offline.mov"),
                std::slice::from_ref(&missing),
                &FILES
            )
            .is_none()
        );
        if cfg!(windows) {
            // An extended-length spelling of a folder that doesn't exist either.
            let gone = dir.join("gone").join("offline.mov");
            let long = PathBuf::from(format!(
                r"\\?\{}",
                dir.join("GONE").join("OFFLINE.MOV").display()
            ));
            assert!(protected_at(&long, std::slice::from_ref(&gone), &FILES).is_some());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn names_without_case_match_the_way_windows_compares_them() {
        assert!(same_text_without_case("Clip.MOV", "clip.mov"));
        // One letter in upper case: the long s and s, the dotless i and i.
        assert!(same_text_without_case("ſtudio.mov", "studio.mov"));
        assert!(same_text_without_case("fıle.mov", "file.mov"));
        assert!(!same_text_without_case("clip.mov", "clap.mov"));
    }
}
