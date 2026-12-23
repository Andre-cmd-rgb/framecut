//! Windows glue: known folders, the registry, the Start menu shortcut, task dialogs, and a few
//! process helpers. Everything here works for the current user only; nothing writes to
//! `HKEY_LOCAL_MACHINE` or system folders.

pub mod dialog;
pub mod register;
pub mod registry;
pub mod shortcut;

use std::ffi::{OsStr, OsString, c_void};
use std::fs::OpenOptions;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_SHARING_VIOLATION, GetLastError,
    HANDLE, SYSTEMTIME,
};
use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree};
use windows_sys::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};
use windows_sys::Win32::System::SystemInformation::{GetLocalTime, GetSystemDirectoryW};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_LocalAppData,
    FOLDERID_Music, FOLDERID_Pictures, FOLDERID_Profile, FOLDERID_ProgramFiles,
    FOLDERID_ProgramFilesX86, FOLDERID_Programs, FOLDERID_Public, FOLDERID_RoamingAppData,
    FOLDERID_SkyDrive, FOLDERID_StartMenu, FOLDERID_UserProfiles, FOLDERID_UserProgramFiles,
    FOLDERID_Videos, FOLDERID_Windows, SHGetKnownFolderPath,
};
use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
use windows_sys::core::GUID;

use crate::files::patiently;
use crate::layout;

/// A NUL-terminated UTF-16 copy of `s`.
pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

/// Process setup shared by the setup and the launcher: DLLs load from System32 only (no
/// planting next to a downloaded setup), and COM is ready for the shortcut and dialogs.
pub fn init_process() {
    // SAFETY: plain calls with constant arguments; failure leaves the defaults in place.
    unsafe {
        SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
        CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
    }
}

/// `SHGetKnownFolderPath` without checking that the folder exists.
fn known_folder(id: &GUID) -> io::Result<PathBuf> {
    const KF_FLAG_DONT_VERIFY: u32 = 0x4000;
    let mut raw = null_mut();
    // SAFETY: `raw` receives a CoTaskMem string we free below, success or not.
    let hr = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY, null_mut(), &mut raw) };
    let result = if hr >= 0 && !raw.is_null() {
        // SAFETY: on success `raw` is a NUL-terminated wide string.
        let len = (0..).take_while(|&i| unsafe { *raw.add(i) } != 0).count();
        let units = unsafe { std::slice::from_raw_parts(raw, len) };
        Ok(PathBuf::from(OsString::from_wide(units)))
    } else {
        Err(io::Error::from_raw_os_error(hr))
    };
    // SAFETY: freeing the string the call allocated (null is allowed).
    unsafe { CoTaskMemFree(raw as *const c_void) };
    result
}

/// `%LOCALAPPDATA%\Programs\Framecut`: the per-user program files folder.
pub fn default_install_dir() -> io::Result<PathBuf> {
    Ok(known_folder(&FOLDERID_UserProgramFiles)?.join(layout::DEFAULT_DIR_NAME))
}

/// The current user's Start menu `Programs` folder.
pub fn start_menu_programs() -> io::Result<PathBuf> {
    known_folder(&FOLDERID_Programs)
}

/// Where Framecut keeps projects' autosaves, settings and caches (`%LOCALAPPDATA%\Framecut`,
/// `%APPDATA%\Framecut`). An installation must never be inside one of them.
pub fn data_dirs() -> Vec<PathBuf> {
    [FOLDERID_LocalAppData, FOLDERID_RoamingAppData]
        .iter()
        .filter_map(|id| known_folder(id).ok())
        .map(|d| d.join(layout::PRODUCT))
        .collect()
}

/// Folders that hold other things and must never be an installation folder themselves: the
/// user's own folders and Windows' places for programs. Uninstall removes an installation
/// folder once it is empty, so Framecut gets a folder of its own (inside one of these is fine).
pub fn shared_dirs() -> Vec<PathBuf> {
    [
        FOLDERID_Profile,
        FOLDERID_UserProfiles,
        FOLDERID_Desktop,
        FOLDERID_Documents,
        FOLDERID_Downloads,
        FOLDERID_Music,
        FOLDERID_Pictures,
        FOLDERID_Videos,
        FOLDERID_Public,
        FOLDERID_SkyDrive,
        FOLDERID_LocalAppData,
        FOLDERID_RoamingAppData,
        FOLDERID_UserProgramFiles,
        FOLDERID_ProgramFiles,
        FOLDERID_ProgramFilesX86,
        FOLDERID_StartMenu,
        FOLDERID_Programs,
        FOLDERID_Windows,
    ]
    .iter()
    .filter_map(|id| known_folder(id).ok())
    .collect()
}

/// `path` as Windows will actually reach it: the part that exists with links, junctions and
/// 8.3 short names resolved, the rest appended unchanged. Used to compare a folder with the
/// ones setup must not use, however it was spelled.
pub fn resolve(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut rest = Vec::new();
    loop {
        if let Ok(real) = std::fs::canonicalize(&existing) {
            let mut out = strip_verbatim(&real);
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (
            existing.file_name().map(OsStr::to_os_string),
            existing.parent(),
        ) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                existing = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// `\\?\C:\x` → `C:\x`, `\\?\UNC\server\share` → `\\server\share`.
fn strip_verbatim(path: &Path) -> PathBuf {
    let s = path.as_os_str().to_string_lossy();
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    match s.strip_prefix(r"\\?\") {
        Some(local) if path.to_str().is_some() => PathBuf::from(local),
        _ => path.to_path_buf(),
    }
}

/// Whether files under `path` would live on another computer: a UNC path or a mapped network
/// drive.
pub fn is_network(path: &Path) -> bool {
    let s = path.as_os_str().to_string_lossy().replace('/', "\\");
    if s.starts_with(r"\\") {
        return true;
    }
    let b = s.as_bytes();
    if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
        const DRIVE_REMOTE: u32 = 4;
        let root = wide(format!("{}:\\", b[0] as char));
        // SAFETY: a NUL-terminated root path.
        return unsafe { GetDriveTypeW(root.as_ptr()) } == DRIVE_REMOTE;
    }
    false
}

/// Whether nothing is at `path` any more: it was deleted, or its drive isn't connected. Not when
/// Windows only refuses to show it.
pub fn is_gone(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|e| e.kind() != io::ErrorKind::PermissionDenied)
}

/// Whether the drive `path` is on isn't there, such as a USB disk that isn't plugged in.
pub fn is_drive_missing(path: &Path) -> bool {
    path.ancestors().last().is_some_and(is_gone)
}

/// Whether `a` and `b` name the same folder (see [`is_within`]).
pub fn same_path(a: &Path, b: &Path) -> bool {
    is_within(a, b) && is_within(b, a)
}

/// `C:\Windows\System32`.
pub fn system_dir() -> PathBuf {
    let mut buf = [0u16; 260];
    // SAFETY: the buffer length is passed; the result is the number of units written.
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    PathBuf::from(OsString::from_wide(&buf[..n.min(buf.len())]))
}

/// Whether a running process holds the file (an executable or DLL that is loaded). Opening it to
/// write fails then. (To read it, even without sharing, does not: the program's file is mapped,
/// not open.) Waits about a second for it to end: a virus scanner reading the file, or the
/// launcher that just started a repair, is gone by then.
pub fn is_in_use(path: &Path) -> bool {
    match patiently(|| OpenOptions::new().write(true).share_mode(0).open(path)) {
        Ok(_) => false,
        Err(e) => e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32),
    }
}

/// Kept by the one setup or uninstaller at work in this Windows session, until it is dropped or
/// the process ends. Two at once would delete each other's unpacked and replaced files.
#[derive(Debug)]
pub struct OnlyOne(HANDLE);

impl OnlyOne {
    /// `None` while another process (or another part of this one) has it.
    pub fn claim() -> Option<OnlyOne> {
        OnlyOne::claim_as(r"Local\Framecut-Setup")
    }

    fn claim_as(name: &str) -> Option<OnlyOne> {
        let name = wide(name);
        // SAFETY: a NUL-terminated name; the last error is read right after the call.
        let (handle, error) = unsafe { (CreateMutexW(null(), 0, name.as_ptr()), GetLastError()) };
        // Its existence is the claim: whoever opens it first has it. One that may not even be
        // opened exists too: it belongs to a setup started as administrator. Should Windows not
        // create it at all, setup works without.
        let claim = OnlyOne(handle);
        let taken = if handle.is_null() {
            error == ERROR_ACCESS_DENIED
        } else {
            error == ERROR_ALREADY_EXISTS
        };
        (!taken).then_some(claim)
    }
}

impl Drop for OnlyOne {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: a handle this value owns.
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// Today as `YYYYMMDD` (Add/Remove Programs' install date).
pub fn today() -> String {
    // SAFETY: GetLocalTime fills the struct.
    let t = unsafe {
        let mut t: SYSTEMTIME = std::mem::zeroed();
        GetLocalTime(&mut t);
        t
    };
    format!("{:04}{:02}{:02}", t.wYear, t.wMonth, t.wDay)
}

/// Starts a program and lets its first window come to the front.
pub fn start(exe: &Path, args: &[&OsStr], dir: &Path) -> io::Result<Child> {
    let child = Command::new(exe).args(args).current_dir(dir).spawn()?;
    // SAFETY: plain call; failing only means the window may open behind others.
    unsafe { AllowSetForegroundWindow(child.id()) };
    Ok(child)
}

/// Whether `a` is `b` or inside it, comparing paths the way Windows does (case-insensitively,
/// either separator).
pub fn is_within(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        let s = p
            .as_os_str()
            .to_string_lossy()
            .replace('/', "\\")
            .to_lowercase();
        let s = s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s);
        s.trim_end_matches('\\').to_string()
    };
    let (a, b) = (norm(a), norm(b));
    a == b || (a.starts_with(&b) && a[b.len()..].starts_with('\\'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_what_exists_and_keeps_the_rest() {
        let dir = crate::test_dir("resolve");
        let real = dir.join("Real Folder");
        std::fs::create_dir_all(&real).unwrap();
        let spelled = dir
            .join("REAL FOLDER")
            .join(".")
            .join("Sub")
            .join("..")
            .join("New");
        let resolved = resolve(&std::path::absolute(&spelled).unwrap());
        // The temporary folder itself may be spelled with an 8.3 name (RUNNER~1).
        let expected = strip_verbatim(&std::fs::canonicalize(&real).unwrap()).join("New");
        assert!(same_path(&resolved, &expected), "{}", resolved.display());
        assert!(!resolved.as_os_str().to_string_lossy().starts_with(r"\\?\"));
        assert!(!same_path(&real, &dir.join("Real")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_running_program_is_in_use() {
        let dir = crate::test_dir("in-use");
        let running = std::env::current_exe().unwrap();
        assert!(is_in_use(&running));
        let copy = dir.join("copy.exe");
        std::fs::copy(&running, &copy).unwrap();
        assert!(!is_in_use(&copy));
        assert!(!is_in_use(&dir.join("missing.exe")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_one_setup_at_a_time() {
        let name = format!(r"Local\fc-installer-test-{}", std::process::id());
        let first = OnlyOne::claim_as(&name).expect("nobody has it");
        assert!(OnlyOne::claim_as(&name).is_none());
        assert!(
            OnlyOne::claim_as(&name).is_none(),
            "a refused claim leaves it"
        );
        drop(first);
        assert!(OnlyOne::claim_as(&name).is_some());
    }

    /// A setup started as administrator makes a mutex this one may not open.
    #[test]
    fn a_setup_out_of_reach_counts_too() {
        use windows_sys::Win32::Security::{
            ACL, ACL_REVISION, InitializeAcl, InitializeSecurityDescriptor, SECURITY_ATTRIBUTES,
            SECURITY_DESCRIPTOR, SetSecurityDescriptorDacl,
        };
        let name = format!(r"Local\fc-installer-test-admin-{}", std::process::id());
        // SAFETY: the structures are filled as documented and outlive the calls. The access list
        // is empty: nobody may open the mutex.
        let theirs = unsafe {
            let mut acl: ACL = std::mem::zeroed();
            assert_ne!(
                InitializeAcl(&mut acl, size_of::<ACL>() as u32, ACL_REVISION),
                0
            );
            let mut descriptor: SECURITY_DESCRIPTOR = std::mem::zeroed();
            let d = (&raw mut descriptor).cast();
            assert_ne!(InitializeSecurityDescriptor(d, 1), 0);
            assert_ne!(SetSecurityDescriptorDacl(d, 1, &acl, 0), 0);
            let attributes = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: d,
                bInheritHandle: 0,
            };
            CreateMutexW(&attributes, 0, wide(&name).as_ptr())
        };
        assert!(!theirs.is_null());
        assert!(OnlyOne::claim_as(&name).is_none());
        // SAFETY: the handle created above.
        unsafe { CloseHandle(theirs) };
        assert!(OnlyOne::claim_as(&name).is_some());
    }

    #[test]
    fn network_paths() {
        assert!(is_network(Path::new(r"\\server\share\Framecut")));
        assert!(is_network(Path::new(r"\\?\UNC\server\share")));
        let system = system_dir();
        assert!(!is_network(&system));
        assert_eq!(
            strip_verbatim(Path::new(r"\\?\UNC\server\share\x")),
            PathBuf::from(r"\\server\share\x")
        );
        assert_eq!(
            strip_verbatim(Path::new(r"\\?\C:\x")),
            PathBuf::from(r"C:\x")
        );
    }

    #[test]
    fn shared_folders_include_the_users_own() {
        let shared = shared_dirs();
        let docs = known_folder(&FOLDERID_Documents).unwrap();
        assert!(shared.iter().any(|d| same_path(d, &docs)));
        assert!(!shared.iter().any(|d| same_path(d, &docs.join("Framecut"))));
    }
}
