//! The little of the Windows executable format (PE) the installer needs: where the image ends
//! (the setup's program files are appended after it), removing an appended payload and
//! signature to get the bare setup back, and the DLLs a module imports (the launcher's
//! diagnosis after Windows refused to start the app).

use std::io::{self, Read, Seek, SeekFrom};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("not a Windows executable: {0}")]
    Format(&'static str),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Bytes read for the headers. Section tables end well before this in every real image.
const HEADER_READ: usize = 64 * 1024;
const DIR_IMPORT: usize = 1;
const DIR_SECURITY: usize = 4;

#[derive(Clone, Copy, Debug)]
struct Section {
    va: u32,
    virtual_size: u32,
    raw_ptr: u32,
    raw_size: u32,
}

/// The parsed headers of a PE image.
#[derive(Clone, Debug)]
pub struct Headers {
    pub machine: u16,
    /// File offset where the image (headers and sections) ends: anything after it is an
    /// overlay (an appended payload, then an Authenticode signature).
    pub image_end: u64,
    /// File offset of the security (signature) data directory entry, when there is one.
    security_entry: Option<usize>,
    import_dir: (u32, u32),
    sections: Vec<Section>,
}

pub const MACHINE_AMD64: u16 = 0x8664;

fn u16_at(b: &[u8], at: usize) -> Result<u16, Error> {
    b.get(at..at + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
        .ok_or(Error::Format("truncated headers"))
}

fn u32_at(b: &[u8], at: usize) -> Result<u32, Error> {
    b.get(at..at + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or(Error::Format("truncated headers"))
}

impl Headers {
    /// Parses the headers from the start of an image (at least its first few KiB).
    pub fn parse(head: &[u8]) -> Result<Headers, Error> {
        if head.get(..2) != Some(b"MZ") {
            return Err(Error::Format("no MZ header"));
        }
        let pe = u32_at(head, 0x3c)? as usize;
        if head.get(pe..pe + 4) != Some(b"PE\0\0") {
            return Err(Error::Format("no PE signature"));
        }
        let coff = pe + 4;
        let machine = u16_at(head, coff)?;
        let section_count = u16_at(head, coff + 2)? as usize;
        let optional_size = u16_at(head, coff + 16)? as usize;
        let opt = coff + 20;
        let (dirs, count_at) = match u16_at(head, opt)? {
            0x20b => (opt + 112, opt + 108),
            0x10b => (opt + 96, opt + 92),
            _ => return Err(Error::Format("unknown optional header")),
        };
        let dir_count = u32_at(head, count_at)? as usize;
        let dir = |i: usize| -> Result<Option<(usize, u32, u32)>, Error> {
            if i >= dir_count || dirs + 8 * i + 8 > opt + optional_size {
                return Ok(None);
            }
            let at = dirs + 8 * i;
            Ok(Some((at, u32_at(head, at)?, u32_at(head, at + 4)?)))
        };
        let import_dir = dir(DIR_IMPORT)?
            .map(|(_, rva, size)| (rva, size))
            .unwrap_or((0, 0));
        let security_entry = dir(DIR_SECURITY)?.map(|(at, _, _)| at);

        let table = opt + optional_size;
        let mut sections = Vec::with_capacity(section_count);
        let mut image_end = u64::from(u32_at(head, opt + 60)?); // SizeOfHeaders
        for i in 0..section_count {
            let s = table + 40 * i;
            let section = Section {
                virtual_size: u32_at(head, s + 8)?,
                va: u32_at(head, s + 12)?,
                raw_size: u32_at(head, s + 16)?,
                raw_ptr: u32_at(head, s + 20)?,
            };
            if section.raw_size > 0 {
                image_end = image_end.max(u64::from(section.raw_ptr) + u64::from(section.raw_size));
            }
            sections.push(section);
        }
        Ok(Headers {
            machine,
            image_end,
            security_entry,
            import_dir,
            sections,
        })
    }

    /// Reads and parses the headers of the file.
    pub fn read(file: &mut (impl Read + Seek)) -> Result<Headers, Error> {
        file.seek(SeekFrom::Start(0))?;
        let mut head = Vec::with_capacity(HEADER_READ);
        file.take(HEADER_READ as u64).read_to_end(&mut head)?;
        Headers::parse(&head)
    }

    fn rva_to_offset(&self, rva: u32) -> Option<u64> {
        self.sections.iter().find_map(|s| {
            let span = s.virtual_size.max(s.raw_size);
            let delta = rva.checked_sub(s.va)?;
            (delta < span && delta < s.raw_size).then_some(u64::from(s.raw_ptr) + u64::from(delta))
        })
    }
}

/// The bare image of an executable: everything up to the end of its last section, with the
/// signature directory entry cleared. Removes an appended setup payload and an Authenticode
/// signature, so the result can be signed (or have a payload appended) again.
pub fn bare_image(bytes: &[u8]) -> Result<Vec<u8>, Error> {
    let headers = Headers::parse(bytes)?;
    let end = usize::try_from(headers.image_end).map_err(|_| Error::Format("image too large"))?;
    let mut out = bytes
        .get(..end)
        .ok_or(Error::Format("sections past the end of the file"))?
        .to_vec();
    if let Some(at) = headers.security_entry {
        out[at..at + 8].fill(0);
    }
    Ok(out)
}

/// The names of the DLLs a module imports directly (not delay-loaded ones), in table order.
pub fn imports(file: &mut (impl Read + Seek)) -> Result<Vec<String>, Error> {
    let headers = Headers::read(file)?;
    let (rva, size) = headers.import_dir;
    if rva == 0 || size == 0 {
        return Ok(Vec::new());
    }
    let mut at = headers
        .rva_to_offset(rva)
        .ok_or(Error::Format("import table outside the sections"))?;
    let mut names = Vec::new();
    // A descriptor is 20 bytes; the table ends with an all-zero one. Bound the walk anyway.
    for _ in 0..4096 {
        let mut desc = [0u8; 20];
        file.seek(SeekFrom::Start(at))?;
        file.read_exact(&mut desc)?;
        let name_rva = u32_at(&desc, 12)?;
        if name_rva == 0 {
            return Ok(names);
        }
        let name_at = headers
            .rva_to_offset(name_rva)
            .ok_or(Error::Format("import name outside the sections"))?;
        file.seek(SeekFrom::Start(name_at))?;
        let mut name = Vec::new();
        file.by_ref().take(260).read_to_end(&mut name)?;
        let len = name
            .iter()
            .position(|&b| b == 0)
            .ok_or(Error::Format("unterminated import name"))?;
        names.push(String::from_utf8_lossy(&name[..len]).into_owned());
        at += 20;
    }
    Err(Error::Format("import table too long"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Cursor;

    /// A minimal PE32+ image: headers in the first 0x200 bytes, one `.idata` section of 0x200
    /// bytes at file offset 0x200 (RVA 0x1000) importing `KERNEL32.dll` and `avcodec-63.dll`.
    pub(crate) fn tiny_image() -> Vec<u8> {
        let mut b = vec![0u8; 0x400];
        b[0..2].copy_from_slice(b"MZ");
        b[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        b[0x80..0x84].copy_from_slice(b"PE\0\0");
        let coff = 0x84;
        b[coff..coff + 2].copy_from_slice(&MACHINE_AMD64.to_le_bytes());
        b[coff + 2..coff + 4].copy_from_slice(&1u16.to_le_bytes());
        let opt_size = 240u16;
        b[coff + 16..coff + 18].copy_from_slice(&opt_size.to_le_bytes());
        let opt = coff + 20;
        b[opt..opt + 2].copy_from_slice(&0x20bu16.to_le_bytes());
        b[opt + 60..opt + 64].copy_from_slice(&0x200u32.to_le_bytes()); // SizeOfHeaders
        b[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes());
        let dirs = opt + 112;
        b[dirs + 8..dirs + 12].copy_from_slice(&0x1000u32.to_le_bytes()); // import RVA
        b[dirs + 12..dirs + 16].copy_from_slice(&60u32.to_le_bytes());
        b[dirs + 32..dirs + 36].copy_from_slice(&0x400u32.to_le_bytes()); // "signature"
        b[dirs + 36..dirs + 40].copy_from_slice(&0x10u32.to_le_bytes());
        let sec = opt + opt_size as usize;
        b[sec..sec + 6].copy_from_slice(b".idata");
        b[sec + 8..sec + 12].copy_from_slice(&0x200u32.to_le_bytes());
        b[sec + 12..sec + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        b[sec + 16..sec + 20].copy_from_slice(&0x200u32.to_le_bytes());
        b[sec + 20..sec + 24].copy_from_slice(&0x200u32.to_le_bytes());
        // Two descriptors and a zero one at 0x200; names at 0x300 and 0x320.
        b[0x200 + 12..0x200 + 16].copy_from_slice(&0x1100u32.to_le_bytes());
        b[0x214 + 12..0x214 + 16].copy_from_slice(&0x1120u32.to_le_bytes());
        b[0x300..0x30c].copy_from_slice(b"KERNEL32.dll");
        b[0x320..0x32e].copy_from_slice(b"avcodec-63.dll");
        b
    }

    #[test]
    fn reads_headers_and_imports() {
        let image = tiny_image();
        let h = Headers::parse(&image).unwrap();
        assert_eq!(h.machine, MACHINE_AMD64);
        assert_eq!(h.image_end, 0x400);
        assert_eq!(
            imports(&mut Cursor::new(&image)).unwrap(),
            ["KERNEL32.dll", "avcodec-63.dll"]
        );
    }

    #[test]
    fn bare_image_drops_overlay_and_signature() {
        let mut signed = tiny_image();
        signed.extend_from_slice(b"payload and signature");
        let bare = bare_image(&signed).unwrap();
        assert_eq!(bare.len(), 0x400);
        let h = Headers::parse(&bare).unwrap();
        let at = h.security_entry.unwrap();
        assert_eq!(&bare[at..at + 8], &[0; 8]);
        assert_eq!(bare[..at], signed[..at]);
    }

    #[test]
    fn rejects_other_files() {
        assert!(Headers::parse(b"not an exe").is_err());
        let mut b = tiny_image();
        b[0x80] = b'X';
        assert!(Headers::parse(&b).is_err());
        assert!(Headers::parse(&tiny_image()[..0x90]).is_err());
    }
}
