//! Diagnostic bundles: one zip the user can save and send.
//!
//! Text goes through a [`Redactor`] unless the user opted in to sharing personal details.
//! Crash dumps are binary and can't be redacted (they hold memory and module paths), so they
//! are included only when [`BundleOptions::include_crash_dumps`] says so; the app should ask.
//!
//! Building a bundle reads files and redacts megabytes of text: run it off the UI thread.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::crash::{DumpFilter, newest_files};
use crate::redact::Redactor;
use crate::time::{Utc, unix_millis};
use crate::zip::ZipWriter;

/// Largest text file taken into a bundle; longer files keep their end.
const MAX_TEXT_FILE: u64 = 16 * 1024 * 1024;

/// What goes into a bundle and how.
#[derive(Debug, Clone)]
pub struct BundleOptions {
    /// Redacts personal paths and names (by default knowing the current user's home and
    /// name, see [`Redactor::for_current_user`]). `None` means the user chose to share them.
    pub redactor: Option<Redactor>,
    /// Adds the newest crash dumps from the registered dump folders.
    pub include_crash_dumps: bool,
    /// How many dumps at most.
    pub max_dumps: usize,
    /// Upper bound for everything in the bundle; files that don't fit are listed as skipped.
    pub max_total_bytes: u64,
}

impl Default for BundleOptions {
    fn default() -> BundleOptions {
        BundleOptions {
            redactor: Some(Redactor::for_current_user()),
            include_crash_dumps: false,
            max_dumps: 3,
            max_total_bytes: 256 * 1024 * 1024,
        }
    }
}

/// One file of a rendered bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleFile {
    /// Path inside the bundle, `/`-separated.
    pub name: String,
    pub data: Vec<u8>,
}

/// What [`Bundle::write_zip`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleReport {
    pub path: PathBuf,
    /// Names inside the zip.
    pub files: Vec<String>,
    /// Items left out, with the reason.
    pub skipped: Vec<String>,
    pub bytes: u64,
    pub redacted: bool,
}

#[derive(Debug, Clone)]
enum Item {
    Text { name: String, text: String },
    TextFile { name: String, path: PathBuf },
}

/// The contents of a diagnostic bundle, collected before anything is read.
#[derive(Debug, Clone, Default)]
pub struct Bundle {
    items: Vec<Item>,
    dump_dirs: Vec<(PathBuf, DumpFilter)>,
    title: String,
}

impl Bundle {
    /// An empty bundle; [`crate::Diagnostics::bundle`] starts one with logs and session
    /// details already in it.
    pub fn new(title: impl Into<String>) -> Bundle {
        Bundle {
            title: title.into(),
            ..Bundle::default()
        }
    }

    /// Adds text, e.g. machine information. Redacted like everything else.
    pub fn add_text(&mut self, name: &str, text: impl Into<String>) -> &mut Bundle {
        self.items.push(Item::Text {
            name: name.to_owned(),
            text: text.into(),
        });
        self
    }

    /// Adds a text file (settings, a trace summary), read when the bundle is written.
    pub fn add_text_file(&mut self, name: &str, path: impl Into<PathBuf>) -> &mut Bundle {
        self.items.push(Item::TextFile {
            name: name.to_owned(),
            path: path.into(),
        });
        self
    }

    /// Adds the newest `n` files of `dir` whose names end with `suffix` (say the bench's
    /// `.summary.json`) under `folder/`.
    pub fn add_newest_text_files(
        &mut self,
        folder: &str,
        dir: &Path,
        suffix: &str,
        n: usize,
    ) -> &mut Bundle {
        let every: DumpFilter = |_| true;
        let matching: Vec<PathBuf> = newest_files(&[(dir.to_owned(), every)], None, usize::MAX)
            .into_iter()
            .filter(|p| {
                p.file_name()
                    .is_some_and(|f| f.to_string_lossy().ends_with(suffix))
            })
            .take(n)
            .collect();
        for path in matching {
            let file = path.file_name().unwrap_or_default().to_string_lossy();
            let name = format!("{folder}/{file}");
            self.add_text_file(&name, path);
        }
        self
    }

    /// A folder native crash dumps are written to (see [`BundleOptions::include_crash_dumps`]),
    /// and the test that picks this program's dumps out of it ([`DumpFilter`]): only files it
    /// accepts are counted or included. Registering a folder again replaces its filter.
    pub fn add_crash_dump_dir(
        &mut self,
        dir: impl Into<PathBuf>,
        is_ours: DumpFilter,
    ) -> &mut Bundle {
        add_dump_dir(&mut self.dump_dirs, dir.into(), is_ours);
        self
    }

    /// Reads and redacts everything. Returns the files and what was skipped.
    pub fn render(&self, options: &BundleOptions) -> (Vec<BundleFile>, Vec<String>) {
        let redact = |s: &str| match &options.redactor {
            Some(r) => r.redact(s),
            None => s.to_owned(),
        };
        let mut files: Vec<BundleFile> = Vec::new();
        let mut skipped = Vec::new();
        let total = std::cell::Cell::new(0u64);
        let fits = |len: u64| total.get().saturating_add(len) <= options.max_total_bytes;
        let mut push = |name: String, data: Vec<u8>, skipped: &mut Vec<String>| {
            if !fits(data.len() as u64) {
                skipped.push(format!("{name}: over the bundle's size limit"));
            } else {
                // Two sources can give one name (dumps from two folders, two redacted names
                // that collide); a zip with duplicates loses one of them when unpacked.
                let name = unique_name(name, |n| files.iter().any(|f| f.name == n));
                total.set(total.get() + data.len() as u64);
                files.push(BundleFile { name, data });
            }
        };
        for item in &self.items {
            match item {
                Item::Text { name, text } => {
                    push(
                        entry_name(&redact(name)),
                        redact(text).into_bytes(),
                        &mut skipped,
                    );
                }
                Item::TextFile { name, path } => match read_tail(path) {
                    Ok(text) => push(
                        entry_name(&redact(name)),
                        redact(&text).into_bytes(),
                        &mut skipped,
                    ),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => skipped.push(format!("{}: {e}", redact(name))),
                },
            }
        }
        let dumps = newest_files(&self.dump_dirs, None, options.max_dumps);
        if options.include_crash_dumps {
            for path in dumps {
                let file = path.file_name().unwrap_or_default().to_string_lossy();
                let name = entry_name(&format!("crash-dumps/{}", redact(&file)));
                // A full-memory dump can be gigabytes: check its size before reading it.
                let len = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                if !fits(len) {
                    skipped.push(format!("{name}: over the bundle's size limit"));
                    continue;
                }
                match fs::read(&path) {
                    Ok(data) => push(name, data, &mut skipped),
                    Err(e) => skipped.push(format!("{name}: {e}")),
                }
            }
        } else if !dumps.is_empty() {
            skipped.push(format!(
                "{} crash dump(s): not included (they can contain personal data)",
                dumps.len()
            ));
        }
        let readme = self.readme(options, &files, &skipped);
        files.insert(
            0,
            BundleFile {
                name: "README.txt".into(),
                data: readme.into_bytes(),
            },
        );
        (files, skipped)
    }

    fn readme(&self, options: &BundleOptions, files: &[BundleFile], skipped: &[String]) -> String {
        let mut s = format!(
            "{}\nCreated {} (build {}).\n\n",
            self.title,
            Utc::of(SystemTime::now()).iso(),
            crate::build_id()
        );
        if options.redactor.is_some() {
            s.push_str(
                "Personal details are redacted: the home folder reads <home>, the user name \
                 <user>, and folder and file names read <name-…> (the same name gives the \
                 same placeholder within this report).\n\n",
            );
        } else {
            s.push_str("Not redacted: the user chose to include paths and file names.\n\n");
        }
        s.push_str("Contents:\n");
        for f in files {
            s.push_str(&format!("  {} ({} bytes)\n", f.name, f.data.len()));
        }
        if !skipped.is_empty() {
            s.push_str("\nLeft out:\n");
            for k in skipped {
                s.push_str(&format!("  {k}\n"));
            }
        }
        s
    }

    /// Writes the bundle to `dest` as a zip, through a temporary file next to it, so a
    /// failed write never leaves a half zip under the chosen name.
    pub fn write_zip(&self, dest: &Path, options: &BundleOptions) -> io::Result<BundleReport> {
        let (files, skipped) = self.render(options);
        let mut tmp_name = dest.file_name().unwrap_or_default().to_os_string();
        tmp_name.push(".partial");
        let tmp = dest.with_file_name(tmp_name);
        let result = (|| {
            let out = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)?;
            let mut zip = ZipWriter::new(BufWriter::new(out), unix_millis(SystemTime::now()));
            for f in &files {
                zip.add(&f.name, &f.data)?;
            }
            let out = zip.finish()?;
            out.into_inner().map_err(|e| e.into_error())?.sync_all()?;
            fs::rename(&tmp, dest)
        })();
        if let Err(e) = result {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(BundleReport {
            path: dest.to_owned(),
            bytes: fs::metadata(dest).map(|m| m.len()).unwrap_or(0),
            files: files.into_iter().map(|f| f.name).collect(),
            skipped,
            redacted: options.redactor.is_some(),
        })
    }
}

/// Adds `dir` with its filter, or replaces the filter of a folder already there.
pub(crate) fn add_dump_dir(
    dirs: &mut Vec<(PathBuf, DumpFilter)>,
    dir: PathBuf,
    is_ours: DumpFilter,
) {
    match dirs.iter_mut().find(|(d, _)| *d == dir) {
        Some((_, keep)) => *keep = is_ours,
        None => dirs.push((dir, is_ours)),
    }
}

/// A safe name inside the zip: `/` separators, no absolute or parent parts.
fn entry_name(name: &str) -> String {
    let parts: Vec<&str> = name
        .split(['/', '\\'])
        .filter(|p| !p.is_empty() && *p != "." && *p != ".." && !p.contains(':'))
        .collect();
    if parts.is_empty() {
        "unnamed".into()
    } else {
        parts.join("/")
    }
}

/// `name`, or `name-2.ext`, `name-3.ext` … when `taken` says it is in use.
fn unique_name(name: String, taken: impl Fn(&str) -> bool) -> String {
    if !taken(&name) {
        return name;
    }
    let slash = name.rfind('/').map_or(0, |s| s + 1);
    let (stem, ext) = match name[slash..].rfind('.') {
        Some(dot) if dot > 0 => name.split_at(slash + dot),
        _ => (name.as_str(), ""),
    };
    (2u32..)
        .map(|n| format!("{stem}-{n}{ext}"))
        .find(|n| !taken(n))
        .expect("some suffix is free")
}

/// Reads a text file; one too large keeps its last [`MAX_TEXT_FILE`] bytes.
fn read_tail(path: &Path) -> io::Result<String> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    if len > MAX_TEXT_FILE {
        use std::io::{Seek, SeekFrom};
        f.seek(SeekFrom::Start(len - MAX_TEXT_FILE))?;
    }
    let mut bytes = Vec::new();
    f.take(MAX_TEXT_FILE).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TestDir;

    /// Dumps named like this program's, as WER names them (`<exe>.<pid>.dmp`).
    fn framecut_dump(path: &Path) -> bool {
        path.file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("framecut"))
    }

    #[test]
    fn writes_a_redacted_zip() {
        let dir = TestDir::new("bundle");
        let settings = dir.path().join("settings.json");
        fs::write(
            &settings,
            r#"{"last":"C:\\Users\\andre\\Videos\\Beach.mov"}"#,
        )
        .unwrap();
        let traces = dir.path().join("traces");
        fs::create_dir_all(&traces).unwrap();
        fs::write(traces.join("a.summary.json"), "{\"dropped\":0}").unwrap();
        fs::write(traces.join("a.jsonl"), "big").unwrap();
        let dumps = dir.path().join("dumps");
        fs::create_dir_all(&dumps).unwrap();
        fs::write(dumps.join("framecut-1.dmp"), [0u8, 1, 2, 3]).unwrap();
        // Another program's dump in the same (shared) folder.
        fs::write(dumps.join("Mail.exe.4242.dmp"), [9u8; 4]).unwrap();

        let mut b = Bundle::new("Framecut diagnostic report");
        b.add_text("machine.txt", "host ANDRE-PC\nGPU: Example GPU")
            .add_text_file("settings/settings.json", settings.as_path())
            .add_text_file("missing.txt", dir.path().join("nope.txt"))
            .add_newest_text_files("traces", &traces, ".summary.json", 3)
            .add_crash_dump_dir(dumps.as_path(), framecut_dump);
        let options = BundleOptions {
            redactor: Some(Redactor::new().secret("ANDRE-PC", "<host>")),
            ..BundleOptions::default()
        };
        let dest = dir.path().join("report.zip");
        let report = b.write_zip(&dest, &options).unwrap();
        assert!(report.redacted);
        assert!(!dir.path().join("report.zip.partial").exists());
        let bytes = fs::read(&dest).unwrap();
        let files = crate::zip::read(&bytes);
        let names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            [
                "README.txt",
                "machine.txt",
                "settings/settings.json",
                "traces/a.summary.json"
            ]
        );
        let all: String = files
            .iter()
            .map(|(_, d)| String::from_utf8_lossy(d).into_owned())
            .collect();
        assert!(!all.contains("andre") && !all.contains("ANDRE") && !all.contains("Beach"));
        assert!(all.contains("<host>") && all.contains("<user>"));
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.starts_with("1 crash dump(s)")),
            "only ours are counted: {:?}",
            report.skipped
        );

        // Opting in to dumps and personal details.
        let options = BundleOptions {
            redactor: None,
            include_crash_dumps: true,
            ..BundleOptions::default()
        };
        let report = b.write_zip(&dest, &options).unwrap();
        assert!(!report.redacted);
        let files = crate::zip::read(&fs::read(&dest).unwrap());
        let dump = files
            .iter()
            .find(|(n, _)| n == "crash-dumps/framecut-1.dmp");
        assert_eq!(dump.unwrap().1, [0, 1, 2, 3]);
        assert!(
            !files.iter().any(|(n, _)| n.contains("Mail")),
            "another program's dump"
        );
        let settings = files.iter().find(|(n, _)| n == "settings/settings.json");
        assert!(String::from_utf8_lossy(&settings.unwrap().1).contains("Beach"));
    }

    #[test]
    fn size_limit_skips_what_does_not_fit() {
        let mut b = Bundle::new("t");
        b.add_text("a.txt", "x".repeat(100))
            .add_text("b.txt", "y".repeat(100));
        let options = BundleOptions {
            max_total_bytes: 150,
            ..BundleOptions::default()
        };
        let (files, skipped) = b.render(&options);
        assert_eq!(files.len(), 2); // README and a.txt
        assert_eq!(skipped.len(), 1);
    }

    #[test]
    fn same_names_get_distinct_entries_and_big_dumps_are_not_read() {
        let dir = TestDir::new("dupes");
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("framecut.dmp"), b"one").unwrap();
        fs::write(b.join("framecut.dmp"), b"two").unwrap();
        fs::write(b.join("huge.dmp"), vec![0u8; 4096]).unwrap();
        let mut bundle = Bundle::new("t");
        bundle
            .add_text("notes.txt", "1")
            .add_text("notes.txt", "2")
            .add_crash_dump_dir(a.as_path(), |_| true)
            .add_crash_dump_dir(b.as_path(), |_| true);
        let options = BundleOptions {
            redactor: None,
            include_crash_dumps: true,
            max_total_bytes: 1024,
            ..BundleOptions::default()
        };
        let (files, skipped) = bundle.render(&options);
        let mut names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "README.txt",
                "crash-dumps/framecut-2.dmp",
                "crash-dumps/framecut.dmp",
                "notes-2.txt",
                "notes.txt"
            ]
        );
        assert!(
            skipped.iter().any(|s| s.contains("huge.dmp")),
            "{skipped:?}"
        );
        // And the zip of it reads back with every entry.
        let dest = dir.path().join("r.zip");
        bundle.write_zip(&dest, &options).unwrap();
        assert_eq!(crate::zip::read(&fs::read(&dest).unwrap()).len(), 5);
        assert_eq!(unique_name("x".into(), |n| n == "x"), "x-2");
        assert_eq!(unique_name("d.v/x".into(), |n| n == "d.v/x"), "d.v/x-2");
    }

    /// A shared folder: other programs' dumps are never taken, even when they are newer, and
    /// a folder registered with a filter that knows nothing gives nothing.
    #[test]
    fn only_this_programs_dumps_leave_a_shared_folder() {
        let dir = TestDir::new("shared-dumps");
        let shared = dir.path().join("CrashDumps");
        fs::create_dir_all(&shared).unwrap();
        fs::write(shared.join("framecut.exe.100.dmp"), b"ours").unwrap();
        let old = SystemTime::now() - std::time::Duration::from_secs(60);
        File::options()
            .write(true)
            .open(shared.join("framecut.exe.100.dmp"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        fs::write(shared.join("Browser.exe.200.dmp"), b"theirs").unwrap();
        fs::write(shared.join("Game.exe.300.dmp"), b"theirs").unwrap();
        let options = BundleOptions {
            redactor: None,
            include_crash_dumps: true,
            max_dumps: 1,
            ..BundleOptions::default()
        };
        let dumps = |b: &Bundle| -> Vec<String> {
            let (files, _) = b.render(&options);
            files
                .into_iter()
                .filter(|f| f.name.starts_with("crash-dumps/"))
                .map(|f| f.name)
                .collect()
        };
        let mut b = Bundle::new("t");
        b.add_crash_dump_dir(shared.as_path(), framecut_dump);
        assert_eq!(dumps(&b), ["crash-dumps/framecut.exe.100.dmp"]);
        // Registering the folder again replaces its filter.
        b.add_crash_dump_dir(shared.as_path(), |_| false);
        assert!(dumps(&b).is_empty());
        let (_, skipped) = b.render(&BundleOptions {
            include_crash_dumps: false,
            ..options.clone()
        });
        assert!(
            skipped.is_empty(),
            "nothing of ours to mention: {skipped:?}"
        );
    }

    #[test]
    fn entry_names_stay_inside_the_zip() {
        assert_eq!(entry_name("../../etc/passwd"), "etc/passwd");
        assert_eq!(entry_name(r"C:\x\y.txt"), "x/y.txt");
        assert_eq!(entry_name(""), "unnamed");
    }
}
