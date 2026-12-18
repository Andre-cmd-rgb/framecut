//! Crash dumps through Windows Error Reporting: the per-user `LocalDumps` setting for one
//! executable (see [`crate::crash_dumps`]).

use std::ffi::OsStr;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_DWORD, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE,
    RRF_NOEXPAND, RRF_RT_REG_DWORD, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteTreeW, RegGetValueW, RegSetValueExW,
};

/// Where Windows Error Reporting reads per-user dump settings, one subkey per executable.
pub(crate) const LOCAL_DUMPS: &str =
    r"Software\Microsoft\Windows\Windows Error Reporting\LocalDumps";

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}

fn key_name(base: &str, exe: &str) -> Vec<u16> {
    wide(format!(r"{base}\{exe}"))
}

/// Writes `DumpFolder` and `DumpCount` for `exe` under `base` in the current user's hive.
pub(crate) fn enable(base: &str, exe: &str, folder: &Path, keep: u32) -> Result<(), String> {
    let name = key_name(base, exe);
    let mut key: HKEY = ptr::null_mut();
    // SAFETY: NUL-terminated key name; out-parameter for the opened key.
    let r = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            name.as_ptr(),
            0,
            ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            ptr::null(),
            &mut key,
            ptr::null_mut(),
        )
    };
    if r != ERROR_SUCCESS {
        return Err(format!(
            "can't create the crash dump setting (Windows error {r})"
        ));
    }
    let folder = wide(folder.as_os_str());
    let count = keep.max(1).to_le_bytes();
    let (folder_value, count_value) = (wide("DumpFolder"), wide("DumpCount"));
    // SAFETY: an open key; each value's data and byte length match (the string includes its
    // terminating NUL).
    let results = unsafe {
        [
            RegSetValueExW(
                key,
                folder_value.as_ptr(),
                0,
                REG_EXPAND_SZ,
                folder.as_ptr().cast(),
                (folder.len() * 2) as u32,
            ),
            RegSetValueExW(key, count_value.as_ptr(), 0, REG_DWORD, count.as_ptr(), 4),
        ]
    };
    // SAFETY: closes the key opened above.
    unsafe { RegCloseKey(key) };
    match results.into_iter().find(|&r| r != ERROR_SUCCESS) {
        Some(r) => Err(format!(
            "can't write the crash dump setting (Windows error {r})"
        )),
        None => Ok(()),
    }
}

/// Removes the setting for `exe`. Not having one is fine.
pub(crate) fn disable(base: &str, exe: &str) -> Result<(), String> {
    let name = key_name(base, exe);
    // SAFETY: NUL-terminated key name.
    match unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, name.as_ptr()) } {
        ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
        r => Err(format!(
            "can't remove the crash dump setting (Windows error {r})"
        )),
    }
}

/// The dump folder and count set for `exe`, if any.
pub(crate) fn current(base: &str, exe: &str) -> Option<(PathBuf, u32)> {
    let name = key_name(base, exe);
    let (folder_value, count_value) = (wide("DumpFolder"), wide("DumpCount"));
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
    let mut bytes = 0u32;
    // SAFETY: a size query (null data pointer) with NUL-terminated names.
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            name.as_ptr(),
            folder_value.as_ptr(),
            flags,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut bytes,
        )
    };
    if r != ERROR_SUCCESS || bytes == 0 {
        return None;
    }
    let mut text = vec![0u16; (bytes as usize).div_ceil(2)];
    // SAFETY: the buffer holds `bytes` bytes.
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            name.as_ptr(),
            folder_value.as_ptr(),
            flags,
            ptr::null_mut(),
            text.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if r != ERROR_SUCCESS {
        return None;
    }
    let len = text.iter().position(|&c| c == 0).unwrap_or(text.len());
    let folder = PathBuf::from(std::ffi::OsString::from_wide(&text[..len]));
    let mut count = 0u32;
    let mut size = 4u32;
    // SAFETY: a DWORD-sized buffer.
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            name.as_ptr(),
            count_value.as_ptr(),
            RRF_RT_REG_DWORD,
            ptr::null_mut(),
            (&mut count as *mut u32).cast(),
            &mut size,
        )
    };
    // WER keeps 10 dumps when no count is set.
    Some((folder, if r == ERROR_SUCCESS { count } else { 10 }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_setting_is_written_read_and_removed() {
        // A private key of this test run, so the real WER settings are never touched.
        let base = format!(r"Software\Framecut-test-{}", std::process::id());
        let exe = "framecut-test.exe";
        let folder = std::env::temp_dir().join("framecut crash dumps test");
        assert_eq!(current(&base, exe), None);
        enable(&base, exe, &folder, 3).unwrap();
        assert_eq!(current(&base, exe), Some((folder.clone(), 3)));
        enable(&base, exe, &folder, 0).unwrap();
        assert_eq!(
            current(&base, exe),
            Some((folder, 1)),
            "at least one dump is kept"
        );
        disable(&base, exe).unwrap();
        assert_eq!(current(&base, exe), None);
        disable(&base, exe).unwrap();
        // SAFETY: deletes this test run's own key.
        let r = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(&base).as_ptr()) };
        assert_eq!(r, ERROR_SUCCESS);
    }
}
