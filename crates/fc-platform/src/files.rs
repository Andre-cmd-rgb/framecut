//! Files a job writes and then publishes under another name, safely beside other programs.
//!
//! - [`create_held`] makes a new file, exclusively, that nobody can delete, rename or replace
//!   while its handle is open (on Windows; other systems have no such lock). Other programs,
//!   and this one by path (a codec library opening it to write), can still open it to read
//!   and write, so they always reach this file and never one put in its place.
//!   [`release_hold`] ends the hold to rename the file, and [`remove_unused`] deletes one a
//!   crashed program left behind, never one still in use.
//! - [`rename_no_replace`] moves a file to a name that must be free, atomically: it never
//!   replaces anything, even a file that appears at the last moment.
//! - [`rename_checked`] moves the file a handle is open on, and only that file: if its name
//!   has been given to another file meanwhile, nothing moves. Publishing a held file means
//!   letting go of the hold first (it keeps out the rename too); this closes that gap.
//! - [`FileId`] tells which file a path names, whatever its spelling: case, 8.3 short names,
//!   hard links, symbolic links and junctions, mapped drives and UNC paths.
//! - [`user_on_machine`] tells this user on this computer from all others, to know one's own
//!   files on a shared folder, where other computers' holds may not be seen.
//! - [`free_space`] says how much a folder's volume still takes, and [`largest_file`] how large
//!   one file there may get, to refuse a job that can't fit before it starts.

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
/// write. Elsewhere nothing prevents that, but an exclusive advisory lock marks the file as in
/// use for [`remove_unused`]. Close the handle before renaming or deleting it yourself, or end
/// the hold with [`release_hold`].
pub fn create_held(path: &Path) -> io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(windows::SHARE_READ_WRITE);
        options.open(path)
    }
    #[cfg(not(windows))]
    {
        let file = options.open(path)?;
        match file.try_lock() {
            // Between creating and locking, `remove_unused` may have taken it for a leftover:
            // still at it, or done and the name gone.
            Err(std::fs::TryLockError::WouldBlock) => Err(io::ErrorKind::AlreadyExists.into()),
            Ok(()) if !names(path, &file) => Err(io::ErrorKind::AlreadyExists.into()),
            // A file system without locks: `remove_unused` can't lock there either and leaves
            // the file alone.
            Ok(()) | Err(std::fs::TryLockError::Error(_)) => Ok(file),
        }
    }
}

/// Whether `path` itself (not where a link there leads) is the file `file` is open on.
#[cfg(not(windows))]
fn names(path: &Path, file: &File) -> bool {
    let named = std::fs::symlink_metadata(path).and_then(|m| FileId::of_metadata(&m));
    match (named, FileId::of_file(file)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Ends the hold `held` from [`create_held`] keeps on the file at `path`, so it can be
/// renamed, and returns a handle on the same file for [`rename_checked`]. To
/// [`remove_unused`] the file stays in use throughout.
pub fn release_hold(held: File, path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    {
        // Opened while the hold still keeps the name ours. It shares everything, so it keeps
        // nobody from renaming, but it is open.
        let file = File::open(path)?;
        drop(held);
        Ok(file)
    }
    #[cfg(not(windows))]
    {
        // The handle keeps nobody from renaming here, and closing it would drop the lock.
        let _ = path;
        Ok(held)
    }
}

/// Deletes `path`, a file a program made with [`create_held`], unless it is still in use:
/// returns false, and leaves it, when any handle on it is open (Windows) or its maker still
/// holds it (elsewhere, by its lock). A program that ended, however it ended, holds nothing.
/// Links and folders stay too.
pub fn remove_unused(path: &Path) -> io::Result<bool> {
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Ok(false);
    }
    #[cfg(windows)]
    {
        windows::delete_unshared(path)
    }
    #[cfg(not(windows))]
    {
        let file = File::open(path)?;
        if file.try_lock().is_err() || !names(path, &file) {
            return Ok(false);
        }
        std::fs::remove_file(path)?;
        Ok(true)
    }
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

/// Moves the file `file` is open on from `from` to `to`, and only that file: if `from` names
/// another file by now (ours was moved away and another put in its place), nothing moves and
/// it fails with [`io::ErrorKind::NotFound`]. A file at `to` is replaced only with `replace`;
/// without it a taken `to` fails with [`io::ErrorKind::AlreadyExists`] and nothing moves,
/// atomically, as with [`rename_no_replace`]. Both must be on one volume.
///
/// `file` must not keep others from renaming the file: open it with every sharing mode
/// (`File::open` does). A [`create_held`] handle can't be it; open this one while the hold
/// still keeps the name yours, then close the hold.
///
/// Windows opens `from` itself (a link there, not where it leads), keeping everyone else from
/// writing, renaming or deleting it, compares it with `file` and renames through that handle,
/// so nothing can come between the check and the move. Elsewhere the check and the move are
/// two steps, as nothing there keeps other programs out, and a move without replacing links
/// the new name, then removes the old one: if that removal fails, the move still succeeded
/// and `from` remains a second name of the file. On file systems that report no file numbers
/// (some network shares) the check is skipped.
pub fn rename_checked(file: &File, from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    let expected = match FileId::of_file(file) {
        Ok(id) => Some(id),
        Err(e) if e.kind() == io::ErrorKind::Unsupported => None,
        Err(e) => return Err(e),
    };
    let swapped = || {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "{} is no longer the file to move: another file was put in its place",
                from.display()
            ),
        )
    };
    #[cfg(windows)]
    {
        let source = windows::open_to_rename(from)?;
        if let Some(expected) = expected
            && FileId::of_file(&source)? != expected
        {
            return Err(swapped());
        }
        windows::rename_handle(&source, to, replace)
    }
    #[cfg(not(windows))]
    {
        if let Some(expected) = expected
            && FileId::of_metadata(&std::fs::symlink_metadata(from)?)? != expected
        {
            return Err(swapped());
        }
        if replace {
            return std::fs::rename(from, to);
        }
        std::fs::hard_link(from, to)?;
        // The file is at `to` now: that is the move done, whatever happens to the old name.
        // If it can't be removed it stays a second name of the file, for the caller to see
        // (`from` still exists) and remove; failing now would report a move that happened as
        // one that didn't.
        let _ = std::fs::remove_file(from);
        Ok(())
    }
}

/// A number for this user on this computer: the same in every program and after a restart, and
/// another for other users and other computers. `None` when the system doesn't tell. It is 64
/// bits of a hash, to compare and nothing else.
pub fn user_on_machine() -> Option<u64> {
    #[cfg(windows)]
    let parts = windows::user_on_machine()?;
    #[cfg(unix)]
    let parts = {
        // SAFETY: has no arguments and always succeeds.
        let user = unsafe { libc::geteuid() };
        [machine()?, user.to_le_bytes().to_vec()]
    };
    #[cfg(not(any(unix, windows)))]
    let parts: [Vec<u8>; 0] = return None;
    // FNV-1a, each part closed off by its length.
    let bytes = parts
        .iter()
        .flat_map(|p| p.iter().copied().chain((p.len() as u64).to_le_bytes()));
    Some(bytes.fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    }))
}

/// What the system calls this computer and no other.
#[cfg(unix)]
fn machine() -> Option<Vec<u8>> {
    #[cfg(target_vendor = "apple")]
    {
        let mut id = [0u8; 16];
        let now = libc::timespec {
            tv_sec: 1,
            tv_nsec: 0,
        };
        // SAFETY: room for the 16 bytes of a UUID, and a timeout that outlives the call.
        let ok = unsafe { libc::gethostuuid(id.as_mut_ptr(), &now) } == 0;
        (ok && id != [0; 16]).then(|| id.to_vec())
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        // Written once when the system is installed; images meant for copying leave it empty.
        let id = std::fs::read("/etc/machine-id").ok()?;
        let id = id.trim_ascii();
        (id.len() == 32 && id.iter().all(u8::is_ascii_hexdigit)).then(|| id.to_vec())
    }
}

/// Bytes this user can still write on the volume that holds `folder`, which must exist (quotas
/// and space reserved for the system count as taken).
pub fn free_space(folder: &Path) -> io::Result<u64> {
    #[cfg(windows)]
    {
        windows::free_space(folder)
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(folder.as_os_str().as_bytes())?;
        // `statfs` counts blocks in 64 bits on macOS, where `statvfs` has only 32.
        #[cfg(target_vendor = "apple")]
        {
            let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
            // SAFETY: a NUL-terminated path and room for the result.
            if unsafe { libc::statfs(path.as_ptr(), info.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: filled in by the call, which succeeded.
            let info = unsafe { info.assume_init() };
            Ok(info.f_bavail.saturating_mul(u64::from(info.f_bsize)))
        }
        #[cfg(not(target_vendor = "apple"))]
        #[allow(
            clippy::useless_conversion,
            reason = "the fields' widths differ per system"
        )]
        {
            let mut info = std::mem::MaybeUninit::<libc::statvfs>::uninit();
            // SAFETY: a NUL-terminated path and room for the result.
            if unsafe { libc::statvfs(path.as_ptr(), info.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: filled in by the call, which succeeded.
            let info = unsafe { info.assume_init() };
            Ok(u64::from(info.f_bavail).saturating_mul(u64::from(info.f_frsize)))
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = folder;
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// The most bytes one file can have on a FAT volume (FAT12 to FAT32, not exFAT).
const FAT_LARGEST: u64 = u32::MAX as u64;

/// The most bytes one file in `folder`, which must exist, can have, where the volume's file
/// system sets a limit that films reach: FAT32, on many USB sticks and memory cards, stops
/// just below 4 GiB. `None` where there is no such limit. A share may not tell what is behind
/// it, and then counts as unlimited.
pub fn largest_file(folder: &Path) -> io::Result<Option<u64>> {
    #[cfg(windows)]
    let fat = is_fat(&windows::file_system(folder)?);
    #[cfg(unix)]
    let fat = {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(folder.as_os_str().as_bytes())?;
        #[cfg(any(target_vendor = "apple", target_os = "linux"))]
        {
            let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
            // SAFETY: a NUL-terminated path and room for the result.
            if unsafe { libc::statfs(path.as_ptr(), info.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: filled in by the call, which succeeded.
            let info = unsafe { info.assume_init() };
            #[cfg(target_os = "linux")]
            {
                info.f_type == libc::MSDOS_SUPER_MAGIC
            }
            #[cfg(target_vendor = "apple")]
            {
                let name = info.f_fstypename.map(|c| c as u8);
                is_fat(&String::from_utf8_lossy(
                    name.split(|b| *b == 0).next().unwrap_or_default(),
                ))
            }
        }
        #[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
        {
            let _ = path;
            return Err(io::ErrorKind::Unsupported.into());
        }
    };
    #[cfg(not(any(unix, windows)))]
    let fat = {
        let _ = folder;
        return Err(io::ErrorKind::Unsupported.into());
    };
    Ok(fat.then_some(FAT_LARGEST))
}

/// Whether a file system of this name is FAT: `FAT`, `FAT32` on Windows, `msdos` on macOS.
/// `exFAT` has no limit that matters.
#[cfg(any(windows, target_vendor = "apple", test))]
fn is_fat(name: &str) -> bool {
    ["FAT", "FAT12", "FAT16", "FAT32", "msdos"]
        .iter()
        .any(|fat| name.eq_ignore_ascii_case(fat))
}

#[cfg(windows)]
mod windows {
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::Path;

    use windows_sys::Win32::Foundation::{
        ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
        ERROR_SHARING_VIOLATION, ERROR_SUCCESS,
    };
    use windows_sys::Win32::Security::{
        GetLengthSid, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, DELETE, FILE_FLAG_DELETE_ON_CLOSE,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_INFO_BY_HANDLE_CLASS,
        FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_RENAME_INFO_0, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdInfo, FileRenameInfo, FileRenameInfoEx,
        GetDiskFreeSpaceExW, GetFileInformationByHandle, GetFileInformationByHandleEx,
        GetVolumeInformationByHandleW, MoveFileExW, SYNCHRONIZE, SetFileInformationByHandle,
    };
    use windows_sys::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY, RegGetValueW,
    };
    use windows_sys::Win32::System::SystemInformation::{
        ComputerNamePhysicalNetBIOS, GetComputerNameExW,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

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

    /// This installation of Windows (`MachineGuid`, with the computer's name, since copied disks
    /// share the first), and the account.
    pub fn user_on_machine() -> Option<[Vec<u8>; 3]> {
        Some([machine_guid()?, computer_name()?, account()?])
    }

    fn machine_guid() -> Option<Vec<u8>> {
        let utf16 = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let key = utf16(r"SOFTWARE\Microsoft\Cryptography");
        let value = utf16("MachineGuid");
        let mut text = [0u8; 256];
        let mut len = text.len() as u32;
        // SAFETY: NUL-terminated names, and a buffer with its length in bytes.
        let r = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
                std::ptr::null_mut(),
                text.as_mut_ptr().cast(),
                &mut len,
            )
        };
        // At least a character and the terminator, both of two bytes.
        (r == ERROR_SUCCESS && len > 2).then(|| text[..len as usize].to_vec())
    }

    fn computer_name() -> Option<Vec<u8>> {
        let mut name = [0u16; 256];
        let mut len = name.len() as u32;
        // SAFETY: a buffer with its length in characters.
        let ok =
            unsafe { GetComputerNameExW(ComputerNamePhysicalNetBIOS, name.as_mut_ptr(), &mut len) };
        let name = name
            .get(..len as usize)
            .filter(|n| ok != 0 && !n.is_empty())?;
        Some(name.iter().flat_map(|c| c.to_le_bytes()).collect())
    }

    /// The security identifier of the account this process runs as.
    fn account() -> Option<Vec<u8>> {
        let mut token = std::ptr::null_mut();
        // SAFETY: the current process' own pseudo handle and an out-parameter.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return None;
        }
        // SAFETY: opened above and owned by nobody else; closed when dropped.
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        // Aligned for TOKEN_USER; an identifier is at most 68 bytes.
        let mut user = [0u64; 32];
        let mut len = 0;
        // SAFETY: a buffer with its length in bytes.
        let ok = unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                user.as_mut_ptr().cast(),
                size_of_val(&user) as u32,
                &mut len,
            )
        };
        if ok == 0 {
            return None;
        }
        // SAFETY: the call filled in a TOKEN_USER, whose identifier lies in the same buffer.
        unsafe {
            let sid = (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid;
            let len = GetLengthSid(sid) as usize;
            Some(std::slice::from_raw_parts(sid.cast::<u8>(), len).to_vec())
        }
    }

    pub fn free_space(folder: &Path) -> io::Result<u64> {
        let mut path = wide(folder)?;
        // A share's root needs its trailing backslash here; other folders may have one.
        let slash = u16::from(b'\\');
        let end = path.len() - 1;
        if end > 0 && path[end - 1] != slash {
            path.insert(end, slash);
        }
        let mut free = 0u64;
        // SAFETY: a NUL-terminated path and one output; the others may be null.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                path.as_ptr(),
                &mut free,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(free)
    }

    /// The name of the file system `folder` is on, such as `NTFS`. Asked of the folder itself,
    /// so a volume mounted in a folder answers for what is in it.
    pub fn file_system(folder: &Path) -> io::Result<String> {
        let folder = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(SHARE_ALL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(folder)?;
        // Room for MAX_PATH and the NUL, the longest name there is.
        let mut name = [0u16; 261];
        // SAFETY: a valid handle and a buffer of the length passed; the others may be null.
        let ok = unsafe {
            GetVolumeInformationByHandleW(
                folder.as_raw_handle(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                name.as_mut_ptr(),
                name.len() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let len = name.iter().position(|c| *c == 0).unwrap_or(name.len());
        Ok(String::from_utf16_lossy(&name[..len]))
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

    /// Opens `path` itself (not where a link there leads) to rename it, letting others only
    /// read it meanwhile: nobody can write, rename or delete it until the handle closes.
    /// Handles others have open must share deleting (a sharing violation otherwise, which
    /// passes when they let go).
    pub fn open_to_rename(path: &Path) -> io::Result<File> {
        std::fs::OpenOptions::new()
            .access_mode(DELETE | SYNCHRONIZE | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
    }

    /// Deletes the file `path` itself names, not where a link there leads, if nobody has it
    /// open: opening it without sharing anything fails while any handle is open, and keeps
    /// everyone out until it is gone.
    pub fn delete_unshared(path: &Path) -> io::Result<bool> {
        let opened = std::fs::OpenOptions::new()
            .access_mode(DELETE | FILE_READ_ATTRIBUTES)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_DELETE_ON_CLOSE)
            .open(path);
        match opened {
            Ok(file) => {
                drop(file);
                Ok(true)
            }
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Renames the file `file` is open on (with delete access) to `to`, replacing a file there
    /// only with `replace`. The same file system request MoveFileExW makes, so it works where
    /// that does (FAT, exFAT, ReFS and shares included), atomically. Replacing asks for POSIX
    /// semantics first, as the standard library's rename does, so a file others have open
    /// with delete sharing (a player, a preview) can still be replaced; file systems without
    /// it take the classic request.
    pub fn rename_handle(file: &File, to: &Path, replace: bool) -> io::Result<()> {
        // FILE_RENAME_FLAG_REPLACE_IF_EXISTS and FILE_RENAME_FLAG_POSIX_SEMANTICS.
        const REPLACE_IF_EXISTS: u32 = 1;
        const POSIX_SEMANTICS: u32 = 2;
        if replace {
            match set_rename_info(
                file,
                to,
                FileRenameInfoEx,
                REPLACE_IF_EXISTS | POSIX_SEMANTICS,
            ) {
                Err(e)
                    if [
                        ERROR_INVALID_PARAMETER,
                        ERROR_NOT_SUPPORTED,
                        ERROR_INVALID_FUNCTION,
                    ]
                    .iter()
                    .any(|&code| e.raw_os_error() == Some(code as i32)) => {}
                r => return r,
            }
        }
        // With FileRenameInfo the union is read as the BOOLEAN ReplaceIfExists: the low byte
        // of `Flags` (little-endian on every Windows target).
        set_rename_info(file, to, FileRenameInfo, u32::from(replace))
    }

    fn set_rename_info(
        file: &File,
        to: &Path,
        class: FILE_INFO_BY_HANDLE_CLASS,
        flags: u32,
    ) -> io::Result<()> {
        let name = wide(to)?;
        let name_bytes = u32::try_from((name.len() - 1) * 2)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidFilename, "name too long"))?;
        let offset = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
        let size = offset + name.len() * 2;
        // Zeroed and 8-byte aligned: `RootDirectory` stays null, so `FileName` is a full path.
        let mut buf = vec![0u64; size.div_ceil(8)];
        let info = buf.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        // SAFETY: `buf` holds `size` bytes, enough for the header and the NUL-terminated name
        // written after `offset`.
        unsafe {
            (&raw mut (*info).Anonymous).write(FILE_RENAME_INFO_0 { Flags: flags });
            (&raw mut (*info).FileNameLength).write(name_bytes);
            std::ptr::copy_nonoverlapping(
                name.as_ptr(),
                info.cast::<u8>().add(offset).cast::<u16>(),
                name.len(),
            );
        }
        // SAFETY: a valid handle and a buffer of the size given.
        let ok = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                class,
                buf.as_ptr().cast(),
                size as u32,
            )
        };
        if ok == 0 {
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
    fn only_files_nobody_uses_are_removed() {
        let dir = scratch("unused");
        let path = dir.join("partial.mov");
        let held = create_held(&path).unwrap();
        std::fs::write(&path, b"frames").unwrap();
        assert!(!remove_unused(&path).unwrap(), "held");
        // Still in use while it is being published, and under its new name.
        let ours = release_hold(held, &path).unwrap();
        assert!(!remove_unused(&path).unwrap(), "released to rename");
        let out = dir.join("film.mov");
        rename_checked(&ours, &path, &out, false).unwrap();
        assert!(!remove_unused(&out).unwrap(), "just published");
        assert_eq!(std::fs::read(&out).unwrap(), b"frames");
        drop(ours);

        // Its maker is gone, however it ended: a leftover.
        drop(create_held(&path).unwrap());
        assert!(remove_unused(&path).unwrap());
        assert!(!path.exists());
        assert!(remove_unused(&path).is_err(), "nothing there");
        // The name is free again.
        drop(create_held(&path).unwrap());
        assert!(out.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn links_are_not_leftovers() {
        let dir = scratch("unused-link");
        let (file, link) = (dir.join("film.mov"), dir.join("partial.mov"));
        std::fs::write(&file, b"kept").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(!remove_unused(&link).unwrap());
        assert!(link.exists() && file.exists());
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
    fn a_checked_rename_moves_only_the_file_it_was_given() {
        let dir = scratch("checked");
        let from = dir.join("partial.mov");
        let held = create_held(&from).unwrap();
        std::fs::write(&from, b"ours").unwrap();
        // Opened while the hold keeps the name ours; then the hold goes.
        let ours = File::open(&from).unwrap();
        drop(held);

        // A taken name: refused without replacing, both files as they were.
        let taken = dir.join("taken.mov");
        std::fs::write(&taken, b"someone's").unwrap();
        let err = rename_checked(&ours, &from, &taken, false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert_eq!(std::fs::read(&taken).unwrap(), b"someone's");
        assert_eq!(std::fs::read(&from).unwrap(), b"ours");

        // Replacing when asked, also a file someone has open with delete sharing (a player);
        // the handle follows the file to its new name.
        let viewer = File::open(&taken).unwrap();
        rename_checked(&ours, &from, &taken, true).unwrap();
        drop(viewer);
        assert_eq!(std::fs::read(&taken).unwrap(), b"ours");
        assert!(!from.exists());
        assert_eq!(
            FileId::of_file(&ours).unwrap(),
            FileId::of_path(&taken).unwrap()
        );

        // Moved away and another file put in its place: nothing moves.
        let out = dir.join("film.mov");
        std::fs::rename(&taken, &from).unwrap();
        std::fs::rename(&from, dir.join("elsewhere.mov")).unwrap();
        std::fs::write(&from, b"impostor").unwrap();
        let err = rename_checked(&ours, &from, &out, false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound, "{err}");
        assert!(err.to_string().contains("another file"), "{err}");
        assert!(!out.exists());
        assert_eq!(std::fs::read(&from).unwrap(), b"impostor");
        drop(ours);

        // Names longer than the old 260-character limit.
        let deep = dir.join("d".repeat(120)).join("e".repeat(120));
        std::fs::create_dir_all(&deep).unwrap();
        let (long_from, long_to) = (deep.join("partial.mov"), deep.join("film.mov"));
        std::fs::write(&long_from, b"long").unwrap();
        let file = File::open(&long_from).unwrap();
        rename_checked(&file, &long_from, &long_to, false).unwrap();
        assert_eq!(std::fs::read(&long_to).unwrap(), b"long");
        drop(file);
        rename_no_replace(&long_to, &long_from).unwrap();
        assert!(long_from.exists() && !long_to.exists());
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

    #[test]
    fn this_user_here_keeps_one_number() {
        // Only where the system has an identity: a container may not.
        let me = user_on_machine();
        assert_eq!(me, user_on_machine());
        if cfg!(any(windows, target_vendor = "apple")) {
            assert!(me.is_some());
        }
    }

    #[test]
    fn free_space_is_told_for_folders_that_exist() {
        let dir = scratch("space");
        let free = free_space(&dir).unwrap();
        assert!(free > 0);
        // The same volume by another spelling: other programs may write meanwhile, so the two
        // are only close.
        let again = free_space(&dir.join(".")).unwrap();
        assert!(
            free.abs_diff(again) < free / 2 + (1 << 30),
            "{free} {again}"
        );
        assert!(free_space(&dir.join("missing")).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_fat_limits_how_large_a_file_gets() {
        for (name, fat) in [
            ("FAT32", true),
            ("FAT", true),
            ("msdos", true),
            ("exFAT", false),
            ("NTFS", false),
            ("ReFS", false),
            ("apfs", false),
        ] {
            assert_eq!(is_fat(name), fat, "{name}");
        }
        // Where tests run is no memory card.
        let dir = scratch("largest");
        assert_eq!(largest_file(&dir).unwrap(), None);
        assert!(largest_file(&dir.join("missing")).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
}
