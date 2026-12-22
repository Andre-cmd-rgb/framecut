//! The setup's program files, appended to `framecut-setup.exe` after its image (see
//! [`crate::pe`]). One file, so users download and run a single executable; signing it later
//! covers the payload too, because Authenticode hashes everything before the signature.
//!
//! ```text
//! bare setup image
//! "FCSETUP1"  index offset (u64 LE)  index length (u64 LE)  reserved (u64)   ← overlay start
//! zlib stream of every file, back to back
//! index (UTF-8 lines):
//!   framecut-payload 1
//!   version 0.1.0
//!   file <offset> <packed length> <sha256> <size> <path>
//! zero padding to 8 bytes (Authenticode appends the signature after it)
//! ```
//!
//! Offsets are relative to the overlay start. Extraction checks every file's size and SHA-256.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use sha2::{Digest as _, Sha256};

use crate::layout::RelPath;
use crate::manifest::{self, Entry, Manifest, hex, parse_hex};
use crate::pe;

pub const MAGIC: &[u8; 8] = b"FCSETUP1";
pub const FORMAT: &str = "framecut-payload 1";
const HEADER_LEN: u64 = 32;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("{0}")]
    Pe(#[from] pe::Error),
    #[error("the setup is damaged ({0}); download it again")]
    Damaged(String),
    #[error("{0}")]
    Manifest(#[from] manifest::Error),
}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> Error + '_ {
    move |source| Error::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// One packed file.
#[derive(Clone, Debug)]
pub struct PackedFile {
    pub entry: Entry,
    offset: u64,
    packed: u64,
}

/// The program files inside a setup executable.
#[derive(Debug)]
pub struct Payload {
    path: PathBuf,
    file: File,
    base: u64,
    pub version: String,
    pub files: Vec<PackedFile>,
}

impl Payload {
    /// Reads the payload of the setup at `path`; `None` when the executable carries none (the
    /// installed `uninstall.exe`, or a freshly built `framecut-setup.exe`).
    pub fn open(path: &Path) -> Result<Option<Payload>, Error> {
        let mut file = File::open(path).map_err(io_err(path))?;
        let headers = pe::Headers::read(&mut file)?;
        let base = headers.image_end;
        let len = file.metadata().map_err(io_err(path))?.len();
        if len < base + HEADER_LEN {
            return Ok(None);
        }
        let mut header = [0u8; HEADER_LEN as usize];
        file.seek(SeekFrom::Start(base)).map_err(io_err(path))?;
        file.read_exact(&mut header).map_err(io_err(path))?;
        if &header[..8] != MAGIC {
            return Ok(None);
        }
        let index_at = u64::from_le_bytes(header[8..16].try_into().expect("8 bytes"));
        let index_len = u64::from_le_bytes(header[16..24].try_into().expect("8 bytes"));
        let index_end = base
            .checked_add(index_at)
            .and_then(|at| at.checked_add(index_len));
        if index_len > 16 << 20 || index_end.is_none_or(|end| end > len) {
            return Err(Error::Damaged("index out of range".into()));
        }
        let mut index = vec![0u8; index_len as usize];
        file.seek(SeekFrom::Start(base + index_at))
            .map_err(io_err(path))?;
        file.read_exact(&mut index).map_err(io_err(path))?;
        let index =
            String::from_utf8(index).map_err(|_| Error::Damaged("index isn't UTF-8".into()))?;
        let (version, files) = parse_index(&index, index_at)?;
        Ok(Some(Payload {
            path: path.to_path_buf(),
            file,
            base,
            version,
            files,
        }))
    }

    /// The setup executable this payload is in.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The manifest of the files this payload installs.
    pub fn manifest(&self) -> Manifest {
        Manifest {
            version: self.version.clone(),
            entries: self.files.iter().map(|f| f.entry.clone()).collect(),
        }
    }

    /// Unpacks one file to `dest` (replacing it), checking its size and SHA-256. `progress`
    /// receives the number of bytes written since its last call.
    pub fn extract(
        &self,
        packed: &PackedFile,
        dest: &Path,
        progress: &mut dyn FnMut(u64),
    ) -> Result<(), Error> {
        let mut source = &self.file;
        source
            .seek(SeekFrom::Start(self.base + packed.offset))
            .map_err(io_err(&self.path))?;
        let mut inflate = ZlibDecoder::new(source.take(packed.packed));
        let out = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(dest)
            .map_err(io_err(dest))?;
        let mut out = BufWriter::with_capacity(1 << 20, out);
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        let mut size = 0u64;
        loop {
            let n = inflate.read(&mut buf).map_err(|e| {
                Error::Damaged(format!("{} can't be unpacked: {e}", packed.entry.path))
            })?;
            if n == 0 {
                break;
            }
            size += n as u64;
            if size > packed.entry.size {
                break;
            }
            hasher.update(&buf[..n]);
            out.write_all(&buf[..n]).map_err(io_err(dest))?;
            progress(n as u64);
        }
        out.into_inner()
            .map_err(|e| io_err(dest)(e.into_error()))?
            .sync_all()
            .map_err(io_err(dest))?;
        if size != packed.entry.size || manifest::finish(hasher) != packed.entry.sha256 {
            return Err(Error::Damaged(format!(
                "{} doesn't match its checksum",
                packed.entry.path
            )));
        }
        Ok(())
    }

    /// Unpacks and checks every file without writing anything: `framecut-pack verify`.
    pub fn verify(&self) -> Result<(), Error> {
        for packed in &self.files {
            let mut source = &self.file;
            source
                .seek(SeekFrom::Start(self.base + packed.offset))
                .map_err(io_err(&self.path))?;
            let mut inflate =
                ZlibDecoder::new(source.take(packed.packed)).take(packed.entry.size + 1);
            let mut hasher = Sha256::new();
            let size = io::copy(&mut inflate, &mut HashWriter(&mut hasher))
                .map_err(|e| Error::Damaged(format!("{}: {e}", packed.entry.path)))?;
            if size != packed.entry.size || manifest::finish(hasher) != packed.entry.sha256 {
                return Err(Error::Damaged(format!(
                    "{} doesn't match its checksum",
                    packed.entry.path
                )));
            }
        }
        Ok(())
    }
}

struct HashWriter<'a>(&'a mut Sha256);

impl Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn parse_index(index: &str, index_at: u64) -> Result<(String, Vec<PackedFile>), Error> {
    let damaged = |what: &str| Error::Damaged(format!("bad index: {what}"));
    let mut lines = index.lines();
    if lines.next() != Some(FORMAT) {
        return Err(damaged("unknown format (made by a newer packer?)"));
    }
    let version = lines
        .next()
        .and_then(|l| l.strip_prefix("version "))
        .ok_or_else(|| damaged("no version"))?
        .to_string();
    let mut files = Vec::new();
    for line in lines.filter(|l| !l.is_empty()) {
        let mut parts = line.splitn(6, ' ');
        let (Some("file"), Some(offset), Some(packed), Some(hash), Some(size), Some(path)) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return Err(damaged(line));
        };
        let offset: u64 = offset.parse().map_err(|_| damaged(line))?;
        let packed: u64 = packed.parse().map_err(|_| damaged(line))?;
        if offset < HEADER_LEN || offset.checked_add(packed).is_none_or(|end| end > index_at) {
            return Err(damaged(line));
        }
        let entry = Entry {
            path: RelPath::new(path).map_err(|_| damaged(line))?,
            size: size.parse().map_err(|_| damaged(line))?,
            sha256: parse_hex(hash).ok_or_else(|| damaged(line))?,
        };
        files.push(PackedFile {
            entry,
            offset,
            packed,
        });
    }
    Ok((version, files))
}

/// Writes a setup: the bare image of `stub` (any payload or signature removed), then every file
/// of `manifest` read from `root`, compressed. The manifest's sizes and hashes must match the
/// files (they are checked while packing).
pub fn write_setup(
    stub: &[u8],
    root: &Path,
    manifest: &Manifest,
    out: &Path,
    level: u32,
) -> Result<(), Error> {
    let image = pe::bare_image(stub)?;
    let file = File::create(out).map_err(io_err(out))?;
    let mut w = BufWriter::with_capacity(1 << 20, file);
    w.write_all(&image).map_err(io_err(out))?;
    w.write_all(&[0u8; HEADER_LEN as usize])
        .map_err(io_err(out))?;
    let mut offset = HEADER_LEN;
    let mut index = format!("{FORMAT}\nversion {}\n", manifest.version);
    for entry in &manifest.entries {
        let src = entry.path.under(root);
        let mut input = File::open(&src).map_err(io_err(&src))?;
        let mut counter = CountingWriter {
            inner: &mut w,
            count: 0,
        };
        let mut encoder = ZlibEncoder::new(&mut counter, Compression::new(level));
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        let mut size = 0u64;
        loop {
            let n = input.read(&mut buf).map_err(io_err(&src))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            encoder.write_all(&buf[..n]).map_err(io_err(out))?;
            size += n as u64;
        }
        encoder.finish().map_err(io_err(out))?;
        let packed = counter.count;
        if size != entry.size || manifest::finish(hasher) != entry.sha256 {
            return Err(Error::Io {
                path: src,
                source: io::Error::new(
                    io::ErrorKind::InvalidData,
                    "changed since the manifest was written",
                ),
            });
        }
        index.push_str(&format!(
            "file {offset} {packed} {} {} {}\n",
            hex(&entry.sha256),
            entry.size,
            entry.path.as_str()
        ));
        offset += packed;
    }
    let index_at = offset;
    w.write_all(index.as_bytes()).map_err(io_err(out))?;
    let end = image.len() as u64 + index_at + index.len() as u64;
    let pad = (8 - end % 8) % 8;
    w.write_all(&[0u8; 8][..pad as usize])
        .map_err(io_err(out))?;
    let mut file = w.into_inner().map_err(|e| io_err(out)(e.into_error()))?;
    let mut header = Vec::with_capacity(HEADER_LEN as usize);
    header.extend_from_slice(MAGIC);
    header.extend_from_slice(&index_at.to_le_bytes());
    header.extend_from_slice(&(index.len() as u64).to_le_bytes());
    header.extend_from_slice(&0u64.to_le_bytes());
    file.seek(SeekFrom::Start(image.len() as u64))
        .map_err(io_err(out))?;
    file.write_all(&header).map_err(io_err(out))?;
    file.sync_all().map_err(io_err(out))?;
    Ok(())
}

/// Copies the bare image of the setup at `from` (no payload, no signature) to `to`.
pub fn write_bare(from: &Path, to: &Path) -> Result<(), Error> {
    let bytes = fs::read(from).map_err(io_err(from))?;
    let image = pe::bare_image(&bytes)?;
    fs::write(to, image).map_err(io_err(to))
}

struct CountingWriter<'a, W: Write> {
    inner: &'a mut W,
    count: u64,
}

impl<W: Write> Write for CountingWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.count += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pe::tests::tiny_image;

    #[test]
    fn packs_and_extracts() {
        let dir = crate::test_dir("payload");
        let root = dir.join("files");
        fs::create_dir_all(root.join("app")).unwrap();
        let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(root.join("app").join("big.dll"), &big).unwrap();
        fs::write(root.join("Framecut.exe"), b"launcher").unwrap();
        fs::write(root.join("empty.txt"), b"").unwrap();
        let manifest = Manifest::scan(&root, "2.0.0").unwrap();

        // A signed stub with an old payload: both are dropped.
        let mut stub = tiny_image();
        stub.extend_from_slice(b"old overlay");
        let setup = dir.join("setup.exe");
        write_setup(&stub, &root, &manifest, &setup, 6).unwrap();
        assert!(fs::metadata(&setup).unwrap().len().is_multiple_of(8));
        assert!(
            fs::metadata(&setup).unwrap().len() < 1_000_000,
            "compressed"
        );

        let payload = Payload::open(&setup).unwrap().expect("has a payload");
        assert_eq!(payload.version, "2.0.0");
        assert_eq!(payload.manifest(), manifest);
        payload.verify().unwrap();
        let out = dir.join("out");
        fs::create_dir_all(&out).unwrap();
        let mut written = 0;
        for f in &payload.files {
            payload
                .extract(f, &out.join(f.entry.path.file_name()), &mut |n| {
                    written += n
                })
                .unwrap();
        }
        assert_eq!(written, manifest.total_size());
        assert_eq!(fs::read(out.join("big.dll")).unwrap(), big);

        // The bare setup has no payload; a stub never had one.
        let bare = dir.join("bare.exe");
        write_bare(&setup, &bare).unwrap();
        assert_eq!(
            fs::read(&bare).unwrap(),
            pe::bare_image(&tiny_image()).unwrap()
        );
        assert!(Payload::open(&bare).unwrap().is_none());
        drop(payload);

        // An index said to be anywhere, even where adding it up overflows, is damage.
        let bytes = fs::read(&setup).unwrap();
        let broken = dir.join("broken.exe");
        for index_at in [u64::MAX, u64::MAX - 40, bytes.len() as u64] {
            let mut bytes = bytes.clone();
            let field = tiny_image().len() + 8;
            bytes[field..field + 8].copy_from_slice(&index_at.to_le_bytes());
            fs::write(&broken, &bytes).unwrap();
            assert!(
                matches!(Payload::open(&broken), Err(Error::Damaged(_))),
                "{index_at}"
            );
        }

        // A flipped byte inside a stream is caught.
        let mut bytes = fs::read(&setup).unwrap();
        let at = tiny_image().len() + HEADER_LEN as usize + 100;
        bytes[at] ^= 0xff;
        fs::write(&broken, &bytes).unwrap();
        let payload = Payload::open(&broken).unwrap().unwrap();
        assert!(matches!(payload.verify(), Err(Error::Damaged(_))));
        let f = payload
            .files
            .iter()
            .find(|f| f.entry.path.as_str() == "app/big.dll")
            .unwrap();
        assert!(payload.extract(f, &out.join("x"), &mut |_| {}).is_err());
        drop(payload);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuses_files_changed_after_the_manifest() {
        let dir = crate::test_dir("payload-changed");
        fs::write(dir.join("a.txt"), b"one").unwrap();
        let manifest = Manifest::scan(&dir, "1").unwrap();
        fs::write(dir.join("a.txt"), b"two").unwrap();
        assert!(write_setup(&tiny_image(), &dir, &manifest, &dir.join("s.exe"), 1).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
