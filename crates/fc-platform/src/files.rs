//! Files a job writes and then publishes under another name, safely beside other programs.
//!
//! - [`create_held`] makes a new file, exclusively, that nobody can delete, rename or replace
//!   while its handle is open (on Windows; other systems have no such lock). Other programs,
//!   and this one by path (a codec library opening it to write), can still open it to read
//!   and write, so they always reach this file and never one put in its place.
//! - [`rename_no_replace`] moves a file to a name that must be free, atomically: it never
//!   replaces anything, even a file that appears at the last moment.
//! - [`FileId`] tells which file a path names, whatever its spelling: case, 8.3 short names,
//!   hard links, symbolic links and junctions, mapped drives and UNC paths.

use std::fs::File;
use std::io;
use std::path::Path;

/// Which file a path names: the volume and the file's number on it. Two paths name the same
/// file exactly when their ids are equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileId {
    volume: u64,
    file: u128,
}

impl FileId {
    /// The file `path` names, after following links. Fails if it doesn't exist, or if the
    /// file system can't tell files apart (some network shares report no file numbers).
    pub fn of_path(path: &Path) -> io::Result<FileId> {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // No access to the contents, every sharing mode, and folders too: this disturbs
            // nobody, whatever they have open.
            let file = std::fs::OpenOptions::new()
                .access_mode(0)
                .share_mode(windows::SHARE_ALL)
                .custom_flags(windows::FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)?;
            FileId::of_file(&file)
        }
        #[cfg(not(windows))]
        {
            FileId::of_metadata(&std::fs::metadata(path)?)
        }
    }

    /// The file behind an open handle.
    pub fn of_file(file: &File) -> io::Result<FileId> {
        #[cfg(windows)]
        {
            windows::file_id(file)
        }
        #[cfg(not(windows))]
        {
            FileId::of_metadata(&file.metadata()?)
        }
    }

    #[cfg(unix)]
    fn of_metadata(m: &std::fs::Metadata) -> io::Result<FileId> {
        use std::os::unix::fs::MetadataExt;
        Ok(FileId {
            volume: m.dev(),
            file: u128::from(m.ino()),
        })
    }

    #[cfg(not(any(unix, windows)))]
    fn of_metadata(_: &std::fs::Metadata) -> io::Result<FileId> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Creates `path` as a new file, failing with [`io::ErrorKind::AlreadyExists`] if anything is
/// there, and returns it open for reading and writing. While the handle is open nobody can
/// delete, rename or replace the file on Windows; it can still be opened by path to read and
/// write. Close the handle before renaming or deleting it yourself.
pub fn create_held(path: &Path) -> io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(windows::SHARE_READ_WRITE);
    }
    options.open(path)
}

/// Moves the file at `from` to `to`, which must not exist: fails with
/// [`io::ErrorKind::AlreadyExists`] if it does, atomically, so a file that appears there
/// meanwhile is never replaced. Both must be on one volume.
///
/// Windows renames without replacing, on every file system. Elsewhere the file is linked to
/// its new name and the old name removed; a file system without hard links fails with the
/// system's error rather than risk replacing anything.
pub fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        windows::move_no_replace(from, to)
    }
    #[cfg(not(windows))]
    {
        std::fs::hard_link(from, to)?;
        match std::fs::remove_file(from) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ID_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FileIdInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
        MoveFileExW,
    };

    use super::FileId;

    pub const SHARE_READ_WRITE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;
    pub const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    pub const FILE_FLAG_BACKUP_SEMANTICS: u32 =
        windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;

    pub fn file_id(file: &File) -> io::Result<FileId> {
        let handle = file.as_raw_handle();
        let mut info = FILE_ID_INFO::default();
        // SAFETY: a valid handle and a buffer of the size given.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileIdInfo,
                (&raw mut info).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        };
        let id = if ok != 0 {
            FileId {
                volume: info.VolumeSerialNumber,
                file: u128::from_le_bytes(info.FileId.Identifier),
            }
        } else {
            // File systems without 128-bit ids (FAT, exFAT, older shares): the 64-bit index.
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            // SAFETY: a valid handle and an output struct.
            if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
                return Err(io::Error::last_os_error());
            }
            FileId {
                volume: u64::from(info.dwVolumeSerialNumber),
                file: (u128::from(info.nFileIndexHigh) << 32) | u128::from(info.nFileIndexLow),
            }
        };
        if id.file == 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the file system reports no file numbers",
            ));
        }
        Ok(id)
    }

    /// `path` as a NUL-terminated extended-length path (`\\?\`), so long paths work without
    /// the system-wide long path setting. Made absolute first, which also normalizes it, as
    /// extended-length paths must be.
    fn wide(path: &Path) -> io::Result<Vec<u16>> {
        let absolute: Vec<u16> = std::path::absolute(path)?
            .as_os_str()
            .encode_wide()
            .collect();
        let utf16 = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        let mut out =
            if absolute.starts_with(&utf16(r"\\?\")) || absolute.starts_with(&utf16(r"\\.\")) {
                absolute
            } else if absolute.starts_with(&utf16(r"\\")) {
                let mut out = utf16(r"\\?\UNC\");
                out.extend_from_slice(&absolute[2..]);
                out
            } else {
                let mut out = utf16(r"\\?\");
                out.extend(absolute);
                out
            };
        out.push(0);
        Ok(out)
    }

    pub fn move_no_replace(from: &Path, to: &Path) -> io::Result<()> {
        let (from, to) = (wide(from)?, wide(to)?);
        // SAFETY: NUL-terminated paths. Without MOVEFILE_REPLACE_EXISTING an existing target
        // fails the call (ERROR_ALREADY_EXISTS) and nothing moves.
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("fc-platform-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_held_file_is_new_and_stays_where_it_is() {
        let dir = scratch("held");
        let path = dir.join("partial.mov");
        let held = create_held(&path).unwrap();
        assert_eq!(held.metadata().unwrap().len(), 0);
        // Exclusive: a second creation fails and leaves it alone.
        assert_eq!(
            create_held(&path).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        // Others reach it by path to write (truncating, as a codec library does) and read.
        std::fs::write(&path, b"frames").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"frames");
        assert_eq!(
            FileId::of_path(&path).unwrap(),
            FileId::of_file(&held).unwrap()
        );
        if cfg!(windows) {
            // Nobody can delete, rename or replace it meanwhile.
            assert!(std::fs::remove_file(&path).is_err());
            assert!(std::fs::rename(&path, dir.join("elsewhere.mov")).is_err());
            let other = dir.join("other.mov");
            std::fs::write(&other, b"other").unwrap();
            assert!(std::fs::rename(&other, &path).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), b"frames");
        }
        drop(held);
        std::fs::remove_file(&path).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn renaming_never_replaces() {
        let dir = scratch("rename");
        let (from, to) = (dir.join("new.mov"), dir.join("taken.mov"));
        std::fs::write(&from, b"new").unwrap();
        std::fs::write(&to, b"someone's").unwrap();
        let err = rename_no_replace(&from, &to).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert_eq!(std::fs::read(&from).unwrap(), b"new");
        assert_eq!(std::fs::read(&to).unwrap(), b"someone's");

        let free = dir.join("free.mov");
        rename_no_replace(&from, &free).unwrap();
        assert_eq!(std::fs::read(&free).unwrap(), b"new");
        assert!(!from.exists());
        // A spelling with `.` and forward slashes (normalized for the extended-length form).
        let odd = PathBuf::from(format!("{}/./back.mov", dir.display()));
        rename_no_replace(&free, &odd).unwrap();
        assert_eq!(std::fs::read(dir.join("back.mov")).unwrap(), b"new");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn file_ids_see_through_spellings() {
        let dir = scratch("ids");
        let a = dir.join("clip.mov");
        let b = dir.join("other.mov");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let id = FileId::of_path(&a).unwrap();
        assert_ne!(id, FileId::of_path(&b).unwrap());
        assert_eq!(
            id,
            FileId::of_path(&dir.join(".").join("clip.mov")).unwrap()
        );
        // A hard link is the same file under another name.
        let link = dir.join("alias.mov");
        if std::fs::hard_link(&a, &link).is_ok() {
            assert_eq!(id, FileId::of_path(&link).unwrap());
        }
        if cfg!(windows) {
            // Names are case-insensitive there.
            assert_eq!(id, FileId::of_path(&dir.join("CLIP.MOV")).unwrap());
        }
        assert!(FileId::of_path(&dir.join("missing.mov")).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
}
