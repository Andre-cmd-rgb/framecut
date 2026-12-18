//! `manifest.txt`: every installed file with its size and SHA-256. The launcher checks the
//! app's files against it before every start (sizes only, cheap); repair and `--verify` check
//! the hashes; uninstall removes exactly the files it names.
//!
//! ```text
//! # Framecut 0.1.0: every installed file, its size in bytes and SHA-256.
//! # Check one with: Get-FileHash -Algorithm SHA256 <file>
//! framecut-manifest 1
//! version 0.1.0
//! 3f1c…  94535680  app\avcodec-63.dll
//! ```

use std::collections::HashSet;
use std::fmt::{self, Write as _};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};

use crate::layout::{self, RelPath};

pub const FORMAT: &str = "framecut-manifest 1";

/// A SHA-256 digest.
pub type Digest = [u8; 32];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: RelPath,
    pub size: u64,
    pub sha256: Digest,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub version: String,
    pub entries: Vec<Entry>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("manifest line {line}: {message}")]
    Parse { line: usize, message: String },
}

/// How thoroughly [`Manifest::check`] looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
    /// Existence and size: a few metadata reads, done before every start.
    Sizes,
    /// Also the SHA-256 of every file.
    Contents,
}

/// What is wrong with one installed file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    Missing(RelPath),
    WrongSize {
        path: RelPath,
        expected: u64,
        found: u64,
    },
    WrongContent(RelPath),
    Unreadable {
        path: RelPath,
        error: String,
    },
}

impl Problem {
    pub fn path(&self) -> &RelPath {
        match self {
            Problem::Missing(p) | Problem::WrongContent(p) => p,
            Problem::WrongSize { path, .. } | Problem::Unreadable { path, .. } => path,
        }
    }

    pub fn is_missing(&self) -> bool {
        matches!(self, Problem::Missing(_))
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::Missing(p) => write!(f, "{p} is missing"),
            Problem::WrongSize {
                path,
                expected,
                found,
            } => {
                write!(
                    f,
                    "{path} differs from the installed version ({found} bytes instead of {expected})"
                )
            }
            Problem::WrongContent(p) => write!(f, "{p} differs from the installed version"),
            Problem::Unreadable { path, error } => write!(f, "{path} can't be read: {error}"),
        }
    }
}

impl Manifest {
    pub fn parse(text: &str) -> Result<Manifest, Error> {
        let mut lines = text
            .lines()
            .enumerate()
            .map(|(i, l)| (i + 1, l.trim_end_matches('\r')))
            .filter(|(_, l)| !l.is_empty() && !l.starts_with('#'));
        let err = |line: usize, message: &str| Error::Parse {
            line,
            message: message.to_string(),
        };
        match lines.next() {
            Some((_, l)) if l == FORMAT => {}
            Some((n, _)) => return Err(err(n, "not a Framecut manifest (or a newer format)")),
            None => return Err(err(0, "empty")),
        }
        let version = match lines.next() {
            Some((n, l)) => match l.strip_prefix("version ") {
                Some(v) => v.trim().to_string(),
                None => return Err(err(n, "expected `version <version>`")),
            },
            None => return Err(err(0, "no version line")),
        };
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        for (n, line) in lines {
            // Columns are separated by runs of spaces; the path is the rest of the line.
            let (hash, rest) = token(line);
            let (size, path) = token(rest);
            if hash.is_empty() || size.is_empty() || path.is_empty() {
                return Err(err(n, "expected `<sha256> <size> <path>`"));
            }
            let sha256 = parse_hex(hash).ok_or_else(|| err(n, "bad SHA-256"))?;
            let size = size.parse().map_err(|_| err(n, "bad size"))?;
            let path = RelPath::new(path).map_err(|e| err(n, &e.to_string()))?;
            if !seen.insert(path.key()) {
                return Err(err(n, "file listed twice"));
            }
            entries.push(Entry { path, size, sha256 });
        }
        Ok(Manifest { version, entries })
    }

    pub fn to_text(&self) -> String {
        let mut out = format!(
            "# {} {}: every installed file, its size in bytes and SHA-256.\r\n\
             # Check one with: Get-FileHash -Algorithm SHA256 <file>\r\n\
             {FORMAT}\r\nversion {}\r\n",
            layout::PRODUCT,
            self.version,
            self.version
        );
        for e in &self.entries {
            let _ = write!(out, "{}  {:>10}  {}\r\n", hex(&e.sha256), e.size, e.path);
        }
        out
    }

    /// Reads `root\manifest.txt`.
    pub fn read(root: &Path) -> Result<Manifest, Error> {
        let path = layout::fixed(layout::MANIFEST).under(root);
        let text = fs::read_to_string(&path).map_err(|source| Error::Io { path, source })?;
        Manifest::parse(&text)
    }

    /// Lists and hashes every file under `root` except the manifest itself, sorted by path.
    pub fn scan(root: &Path, version: &str) -> Result<Manifest, Error> {
        let mut files = Vec::new();
        collect_files(root, root, &mut files)?;
        files.sort_by_key(|p| p.key());
        let skip = layout::fixed(layout::MANIFEST).key();
        let mut entries = Vec::new();
        for path in files.into_iter().filter(|p| p.key() != skip) {
            let full = path.under(root);
            let (size, sha256) =
                hash_file(&full).map_err(|source| Error::Io { path: full, source })?;
            entries.push(Entry { path, size, sha256 });
        }
        Ok(Manifest {
            version: version.to_string(),
            entries,
        })
    }

    /// What a setup carries for the folder `root`: the files `root\manifest.txt` names (checked
    /// against the disk, hashes included) plus the manifest itself, so the installation gets
    /// it too.
    pub fn packing_list(root: &Path) -> Result<Manifest, Error> {
        let mut manifest = Manifest::read(root)?;
        let problems = manifest.check(root, Depth::Contents, |_| true);
        if let Some(p) = problems.first() {
            return Err(Error::Parse {
                line: 0,
                message: format!("{p} (run `framecut-pack manifest` again)"),
            });
        }
        let path = layout::fixed(layout::MANIFEST);
        let mut on_disk = Vec::new();
        collect_files(root, root, &mut on_disk)?;
        if let Some(extra) = on_disk
            .iter()
            .find(|p| p.key() != path.key() && manifest.get(p).is_none())
        {
            return Err(Error::Parse {
                line: 0,
                message: format!(
                    "{extra} isn't in the manifest (run `framecut-pack manifest` again)"
                ),
            });
        }
        let full = path.under(root);
        let (size, sha256) = hash_file(&full).map_err(|source| Error::Io { path: full, source })?;
        manifest.entries.push(Entry { path, size, sha256 });
        Ok(manifest)
    }

    pub fn get(&self, path: &RelPath) -> Option<&Entry> {
        let key = path.key();
        self.entries.iter().find(|e| e.path.key() == key)
    }

    /// Checks the entries `filter` accepts against the files under `root`.
    pub fn check(
        &self,
        root: &Path,
        depth: Depth,
        filter: impl Fn(&Entry) -> bool,
    ) -> Vec<Problem> {
        self.entries
            .iter()
            .filter(|e| filter(e))
            .filter_map(|e| check_entry(root, e, depth))
            .collect()
    }

    pub fn total_size(&self) -> u64 {
        self.entries.iter().map(|e| e.size).sum()
    }
}

/// The first space-separated token and the rest, without leading spaces.
fn token(s: &str) -> (&str, &str) {
    let s = s.trim_start_matches(' ');
    match s.find(' ') {
        Some(i) => (&s[..i], s[i..].trim_start_matches(' ')),
        None => (s, ""),
    }
}

fn check_entry(root: &Path, e: &Entry, depth: Depth) -> Option<Problem> {
    let full = e.path.under(root);
    let meta = match fs::metadata(&full) {
        Ok(m) if m.is_file() => m,
        Ok(_) => return Some(Problem::Missing(e.path.clone())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Some(Problem::Missing(e.path.clone()));
        }
        Err(err) => {
            return Some(Problem::Unreadable {
                path: e.path.clone(),
                error: err.to_string(),
            });
        }
    };
    if meta.len() != e.size {
        return Some(Problem::WrongSize {
            path: e.path.clone(),
            expected: e.size,
            found: meta.len(),
        });
    }
    if depth == Depth::Contents {
        match hash_file(&full) {
            Ok((_, digest)) if digest == e.sha256 => {}
            Ok(_) => return Some(Problem::WrongContent(e.path.clone())),
            Err(err) => {
                return Some(Problem::Unreadable {
                    path: e.path.clone(),
                    error: err.to_string(),
                });
            }
        }
    }
    None
}

/// Whether the file at `path` exists with exactly this size and SHA-256.
pub fn file_matches(path: &Path, size: u64, sha256: &Digest) -> bool {
    match fs::metadata(path) {
        Ok(m) if m.is_file() && m.len() == size => {
            matches!(hash_file(path), Ok((_, d)) if &d == sha256)
        }
        _ => false,
    }
}

/// Size and SHA-256 of a file, read in 1 MiB blocks.
pub fn hash_file(path: &Path) -> io::Result<(u64, Digest)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut size = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    Ok((size, finish(hasher)))
}

pub(crate) fn finish(hasher: Sha256) -> Digest {
    let mut out = [0u8; 32];
    out.copy_from_slice(&hasher.finalize());
    out
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<RelPath>) -> Result<(), Error> {
    let io_err = |path: &Path| {
        let path = path.to_path_buf();
        move |source| Error::Io { path, source }
    };
    for item in fs::read_dir(dir).map_err(io_err(dir))? {
        let item = item.map_err(io_err(dir))?;
        let path = item.path();
        let kind = item.file_type().map_err(io_err(&path))?;
        if kind.is_dir() {
            collect_files(root, &path, out)?;
        } else if kind.is_file() {
            let rel = path.strip_prefix(root).expect("walked from root");
            let rel = rel.to_str().ok_or_else(|| Error::Io {
                path: path.clone(),
                source: io::Error::new(io::ErrorKind::InvalidData, "file name isn't valid Unicode"),
            })?;
            let rel = RelPath::new(rel).map_err(|e| Error::Io {
                path: path.clone(),
                source: io::Error::new(io::ErrorKind::InvalidInput, e.to_string()),
            })?;
            out.push(rel);
        }
    }
    Ok(())
}

pub fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

pub fn parse_hex(s: &str) -> Option<Digest> {
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_of_known_input() {
        let dir = crate::test_dir("sha");
        fs::write(dir.join("abc"), b"abc").unwrap();
        let (size, digest) = hash_file(&dir.join("abc")).unwrap();
        assert_eq!(size, 3);
        assert_eq!(
            hex(&digest),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(parse_hex(&hex(&digest)), Some(digest));
        assert_eq!(parse_hex("zz"), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn scan_round_trips_and_checks() {
        let dir = crate::test_dir("scan");
        fs::create_dir_all(dir.join("app")).unwrap();
        fs::write(dir.join("app").join("lib.dll"), b"library").unwrap();
        fs::write(dir.join("Framecut.exe"), b"launcher").unwrap();
        fs::write(dir.join("Ünïcødé 测试.txt"), b"x").unwrap();
        fs::write(dir.join(layout::MANIFEST), b"ignored").unwrap();
        let m = Manifest::scan(&dir, "1.2.3").unwrap();
        let names: Vec<_> = m.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(names, ["app/lib.dll", "Framecut.exe", "Ünïcødé 测试.txt"]);
        let parsed = Manifest::parse(&m.to_text()).unwrap();
        assert_eq!(parsed, m);
        assert!(m.check(&dir, Depth::Contents, |_| true).is_empty());

        // Same size, different bytes: only the full check notices.
        fs::write(dir.join("app").join("lib.dll"), b"LIBRARY").unwrap();
        fs::remove_file(dir.join("Framecut.exe")).unwrap();
        assert_eq!(
            m.check(&dir, Depth::Sizes, |_| true),
            [Problem::Missing(layout::fixed("Framecut.exe"))]
        );
        let full = m.check(&dir, Depth::Contents, |e| e.path.is_inside("app"));
        assert_eq!(full, [Problem::WrongContent(layout::fixed("app/lib.dll"))]);
        fs::write(dir.join("app").join("lib.dll"), b"lib").unwrap();
        assert!(matches!(
            m.check(&dir, Depth::Sizes, |e| e.path.is_inside("app"))[..],
            [Problem::WrongSize {
                expected: 7,
                found: 3,
                ..
            }]
        ));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_bad_manifests() {
        assert!(Manifest::parse("").is_err());
        assert!(Manifest::parse("framecut-manifest 2\nversion 1\n").is_err());
        let line = format!("{FORMAT}\nversion 1\n{} 3 ../evil\n", "00".repeat(32));
        assert!(Manifest::parse(&line).is_err());
        let twice = format!(
            "{FORMAT}\nversion 1\n{h} 3 a.txt\n{h} 3 A.TXT\n",
            h = "00".repeat(32)
        );
        assert!(Manifest::parse(&twice).is_err());
        let ok = format!(
            "# comment\r\n{FORMAT}\r\nversion 1\r\n{}     3  dir\\a b.txt\r\n",
            "00".repeat(32)
        );
        let m = Manifest::parse(&ok).unwrap();
        assert_eq!(m.entries[0].path.as_str(), "dir/a b.txt");
    }
}
