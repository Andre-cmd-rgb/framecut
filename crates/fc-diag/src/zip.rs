//! A minimal zip writer: stored (uncompressed) entries with UTF-8 names, no zip64.
//!
//! Diagnostic bundles are small text files plus a few dumps, far below 4 GiB, and every
//! system can open a stored zip. No compression keeps this free of dependencies.

use std::io::{self, Write};

use crate::time::Utc;

/// Every offset and size in a zip without zip64 must fit in 32 bits, and the count in 16.
const MAX_ZIP: u64 = u32::MAX as u64 - 1; // all ones means "see zip64"
const MAX_ENTRIES: usize = u16::MAX as usize - 1;
/// The extended timestamp extra field: id, size, flags, modification time.
const EXTRA_LEN: usize = 9;

fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    for (i, e) in t.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
        *e = c;
    }
    t
}

/// CRC-32 (IEEE), as zip uses it.
pub(crate) fn crc32(data: &[u8]) -> u32 {
    let t = crc_table();
    !data.iter().fold(!0u32, |c, &b| {
        t[((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8)
    })
}

struct Central {
    name: String,
    crc: u32,
    size: u32,
    offset: u32,
}

/// Writes entries one after another, then the central directory on [`ZipWriter::finish`].
pub(crate) struct ZipWriter<W: Write> {
    out: W,
    offset: u64,
    entries: Vec<Central>,
    /// Bytes the central directory will take.
    central: u64,
    date: u16,
    time: u16,
    /// The same time as UTC Unix seconds (extended timestamp field, 0x5455): DOS times are
    /// local time to readers, and this crate doesn't know the time zone.
    extra: [u8; EXTRA_LEN],
}

impl<W: Write> ZipWriter<W> {
    pub fn new(out: W, unix_ms: u64) -> ZipWriter<W> {
        let (date, time) = Utc::from_unix_millis(unix_ms).dos();
        let secs = u32::try_from(unix_ms / 1000).unwrap_or(u32::MAX);
        let mut extra = [0u8; EXTRA_LEN];
        extra[..2].copy_from_slice(&0x5455u16.to_le_bytes());
        extra[2..4].copy_from_slice(&5u16.to_le_bytes());
        extra[4] = 1; // modification time present
        extra[5..].copy_from_slice(&secs.to_le_bytes());
        ZipWriter {
            out,
            offset: 0,
            entries: Vec::new(),
            central: 0,
            date,
            time,
            extra,
        }
    }

    fn put(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.out.write_all(bytes)?;
        self.offset += bytes.len() as u64;
        Ok(())
    }

    pub fn add(&mut self, name: &str, data: &[u8]) -> io::Result<()> {
        let too_big = || io::Error::other("diagnostic bundle too large for a zip");
        // Refuse (no zip64) unless this entry, the whole central directory and its end
        // record still fit: a zip past 4 GiB or 65535 entries would be unreadable.
        let name_len = name.len() as u64;
        let entry = name_len + EXTRA_LEN as u64;
        let end = self.offset + 30 + entry + data.len() as u64 + self.central + 46 + entry + 22;
        if end > MAX_ZIP || name.len() > u16::MAX as usize || self.entries.len() >= MAX_ENTRIES {
            return Err(too_big());
        }
        let crc = crc32(data);
        let size = data.len() as u32;
        let offset = self.offset as u32;
        let mut h = Vec::with_capacity(30 + name.len());
        h.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        h.extend_from_slice(&20u16.to_le_bytes()); // version needed
        h.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 names
        h.extend_from_slice(&0u16.to_le_bytes()); // stored
        h.extend_from_slice(&self.time.to_le_bytes());
        h.extend_from_slice(&self.date.to_le_bytes());
        h.extend_from_slice(&crc.to_le_bytes());
        h.extend_from_slice(&size.to_le_bytes());
        h.extend_from_slice(&size.to_le_bytes());
        h.extend_from_slice(&(name.len() as u16).to_le_bytes());
        h.extend_from_slice(&(EXTRA_LEN as u16).to_le_bytes());
        h.extend_from_slice(name.as_bytes());
        h.extend_from_slice(&self.extra);
        self.put(&h)?;
        self.put(data)?;
        self.entries.push(Central {
            name: name.to_owned(),
            crc,
            size,
            offset,
        });
        self.central += 46 + entry;
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<W> {
        let start = self.offset;
        let entries = std::mem::take(&mut self.entries);
        for e in &entries {
            let mut h = Vec::with_capacity(46 + e.name.len());
            h.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            h.extend_from_slice(&20u16.to_le_bytes()); // made by
            h.extend_from_slice(&20u16.to_le_bytes()); // needed
            h.extend_from_slice(&0x0800u16.to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes());
            h.extend_from_slice(&self.time.to_le_bytes());
            h.extend_from_slice(&self.date.to_le_bytes());
            h.extend_from_slice(&e.crc.to_le_bytes());
            h.extend_from_slice(&e.size.to_le_bytes());
            h.extend_from_slice(&e.size.to_le_bytes());
            h.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
            h.extend_from_slice(&(EXTRA_LEN as u16).to_le_bytes());
            h.extend_from_slice(&[0; 10]); // comment, disk, internal and external attributes
            h.extend_from_slice(&e.offset.to_le_bytes());
            h.extend_from_slice(e.name.as_bytes());
            h.extend_from_slice(&self.extra);
            self.put(&h)?;
        }
        let size = (self.offset - start) as u32;
        let count = u16::try_from(entries.len()).map_err(|_| io::Error::other("too many files"))?;
        let mut end = Vec::with_capacity(22);
        end.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        end.extend_from_slice(&[0; 4]); // disk numbers
        end.extend_from_slice(&count.to_le_bytes());
        end.extend_from_slice(&count.to_le_bytes());
        end.extend_from_slice(&size.to_le_bytes());
        end.extend_from_slice(&(start as u32).to_le_bytes());
        end.extend_from_slice(&0u16.to_le_bytes());
        self.put(&end)?;
        self.out.flush()?;
        Ok(self.out)
    }
}

/// Reads a stored zip back into `(name, data)` pairs, checking every CRC. For tests.
#[cfg(test)]
pub(crate) fn read(zip: &[u8]) -> Vec<(String, Vec<u8>)> {
    let u16_at = |p: usize| u16::from_le_bytes([zip[p], zip[p + 1]]) as usize;
    let u32_at = |p: usize| u32::from_le_bytes(zip[p..p + 4].try_into().unwrap()) as usize;
    let end = zip.len() - 22;
    assert_eq!(u32_at(end), 0x0605_4b50);
    let count = u16_at(end + 10);
    let mut p = u32_at(end + 16);
    let mut out = Vec::new();
    for _ in 0..count {
        assert_eq!(u32_at(p), 0x0201_4b50);
        let crc = u32_at(p + 16) as u32;
        let size = u32_at(p + 20);
        let name_len = u16_at(p + 28);
        let local = u32_at(p + 42);
        let name = String::from_utf8(zip[p + 46..p + 46 + name_len].to_vec()).unwrap();
        assert_eq!(u32_at(local), 0x0403_4b50);
        let data_at = local + 30 + u16_at(local + 26) + u16_at(local + 28);
        let data = zip[data_at..data_at + size].to_vec();
        assert_eq!(crc32(&data), crc, "{name}");
        out.push((name, data));
        p += 46 + name_len + u16_at(p + 30) + u16_at(p + 32);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_matches_the_reference_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn round_trip() {
        let mut z = ZipWriter::new(Vec::new(), 1_797_589_353_123);
        z.add("README.txt", b"hello").unwrap();
        z.add("logs/día.log", "ünïcode".as_bytes()).unwrap();
        z.add("empty", b"").unwrap();
        let bytes = z.finish().unwrap();
        let files = read(&bytes);
        assert_eq!(files.len(), 3);
        assert_eq!(files[0], ("README.txt".to_owned(), b"hello".to_vec()));
        assert_eq!(files[1].0, "logs/día.log");
        assert_eq!(files[1].1, "ünïcode".as_bytes());
        assert!(files[2].1.is_empty());
        // The first local header carries the UTC time as an extended timestamp.
        let extra = &bytes[30 + "README.txt".len()..][..EXTRA_LEN];
        assert_eq!(
            u16::from_le_bytes([bytes[28], bytes[29]]) as usize,
            EXTRA_LEN
        );
        assert_eq!(extra[..5], [0x55, 0x54, 5, 0, 1]);
        assert_eq!(
            u32::from_le_bytes(extra[5..].try_into().unwrap()),
            1_797_589_353
        );
    }

    #[test]
    fn refuses_what_needs_zip64() {
        let mut z = ZipWriter::new(io::sink(), 0);
        z.add("a", b"x").unwrap();
        // Pretend 4 GiB were written: the next entry, its central record and the end record
        // must still fit in 32-bit offsets.
        z.offset = MAX_ZIP - 200;
        assert!(z.add("b", &[0; 100]).is_err());
        z.offset = MAX_ZIP - 400;
        z.add("b", &[0; 100]).unwrap();
        z.finish().unwrap();
    }

    /// With `FC_DIAG_ZIP_OUT` set, writes a sample zip there for other readers to check
    /// (`Expand-Archive`, `tar -tvf`, `unzip -t`). Otherwise does nothing.
    #[test]
    fn sample_zip_for_other_readers() {
        let Some(dest) = std::env::var_os("FC_DIAG_ZIP_OUT") else {
            return;
        };
        let out = std::fs::File::create(dest).unwrap();
        let when = crate::time::unix_millis(std::time::SystemTime::now());
        let mut z = ZipWriter::new(io::BufWriter::new(out), when);
        z.add("README.txt", b"hello\r\n").unwrap();
        z.add("logs/día 1 映画.log", "ünïcode\n".as_bytes())
            .unwrap();
        z.add("empty.txt", b"").unwrap();
        let binary: Vec<u8> = (0..=255u8).cycle().take(300_001).collect();
        z.add("crash-dumps/x.dmp", &binary).unwrap();
        z.finish().unwrap();
    }
}
