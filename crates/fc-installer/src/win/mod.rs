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
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{ERROR_SHARING_VIOLATION, SYSTEMTIME};
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree};
use windows_sys::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};
use windows_sys::Win32::System::SystemInformation::{GetLocalTime, GetSystemDirectoryW};
use windows_sys::Win32::UI::Shell::{
    FOLDERID_LocalAppData, FOLDERID_Programs, FOLDERID_RoamingAppData, FOLDERID_UserProgramFiles,
    SHGetKnownFolderPath,
};
use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
use windows_sys::core::GUID;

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

/// `C:\Windows\System32`.
pub fn system_dir() -> PathBuf {
    let mut buf = [0u16; 260];
    // SAFETY: the buffer length is passed; the result is the number of units written.
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    PathBuf::from(OsString::from_wide(&buf[..n.min(buf.len())]))
}

/// Whether a running process holds the file (an executable or DLL that is loaded). Opening it
/// without sharing fails then.
pub fn is_in_use(path: &Path) -> bool {
    match OpenOptions::new().read(true).share_mode(0).open(path) {
        Ok(_) => false,
        Err(e) => e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32),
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
