//! Crash dumps through Windows Error Reporting: the per-user `LocalDumps` key for one
//! executable (see [`crate::crash_dumps`]).
//!
//! WER honors a per-user key only as a switch: its `DumpFolder`, `DumpCount` and `DumpType`
//! values are documented as unsupported in `HKEY_CURRENT_USER`, and a GitHub runner confirmed
//! it (with only the per-user key, dumps of an access violation and of a fail-fast landed in
//! `%LOCALAPPDATA%\CrashDumps`, not in the `DumpFolder` given, and a `DumpCount` of 2 still
//! kept 10; the same values under `HKEY_LOCAL_MACHINE`, which needs an administrator, were
//! honored). So this module only creates and removes the key, and reports WER's default
//! folder.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, RegCloseKey,
    RegCreateKeyExW, RegDeleteTreeW, RegOpenKeyExW,
};

/// Where Windows Error Reporting reads per-user dump settings, one subkey per executable.
pub(crate) const LOCAL_DUMPS: &str =
    r"Software\Microsoft\Windows\Windows Error Reporting\LocalDumps";

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}

/// The key of `exe` under `base`. Refuses names that would address another key: an empty
/// name is `base` itself, whose removal would turn off every program's dumps.
fn key_name(base: &str, exe: &str) -> Result<Vec<u16>, String> {
    if exe.is_empty() || exe.contains(['\\', '\0']) {
        return Err(format!("{exe:?} is no executable file name"));
    }
    Ok(wide(format!(r"{base}\{exe}")))
}

/// Creates the key for `exe` under `base` in the current user's hive, which turns dumps on.
pub(crate) fn enable(base: &str, exe: &str) -> Result<(), String> {
    let name = key_name(base, exe)?;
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
    // SAFETY: closes the key opened above.
    unsafe { RegCloseKey(key) };
    Ok(())
}

/// Removes the key for `exe` (with any values an older build wrote). Not having one is fine.
pub(crate) fn disable(base: &str, exe: &str) -> Result<(), String> {
    let name = key_name(base, exe)?;
    // SAFETY: NUL-terminated key name.
    match unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, name.as_ptr()) } {
        ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
        r => Err(format!(
            "can't remove the crash dump setting (Windows error {r})"
        )),
    }
}

/// Whether the key for `exe` exists.
pub(crate) fn enabled(base: &str, exe: &str) -> bool {
    let Ok(name) = key_name(base, exe) else {
        return false;
    };
    let mut key: HKEY = ptr::null_mut();
    // SAFETY: NUL-terminated key name; out-parameter for the opened key.
    let r = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            name.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut key,
        )
    };
    if r != ERROR_SUCCESS {
        return false;
    }
    // SAFETY: closes the key opened above.
    unsafe { RegCloseKey(key) };
    true
}

/// The folder WER writes per-user dumps to: `CrashDumps` in the local application data
/// folder.
pub(crate) fn folder() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty())?;
    Some(Path::new(&local).join("CrashDumps"))
}

/// Whether `file` is one of WER's dumps of `exe`: `<exe>.<process id>.dmp`, matched without
/// regard to case like Windows file names. Other programs' dumps share the folder.
pub(crate) fn is_dump_of(file: &Path, exe: &str) -> bool {
    let Some(name) = file.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let name = name.to_lowercase();
    let Some(rest) = name.strip_prefix(&format!("{}.", exe.to_lowercase())) else {
        return false;
    };
    rest.strip_suffix(".dmp")
        .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Removes a test run's private key, also when an assertion fails.
    struct Cleanup(String);

    impl Drop for Cleanup {
        fn drop(&mut self) {
            // SAFETY: deletes this test run's own key (absent is fine).
            unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(&self.0).as_ptr()) };
        }
    }

    #[test]
    fn the_setting_is_created_and_removed() {
        // Writes to the current user's registry, so only on CI runners (throwaway machines)
        // or when asked: test archives also run on the owner's PC.
        if std::env::var_os("GITHUB_ACTIONS").is_none()
            && std::env::var_os("FRAMECUT_REGISTRY_TESTS").is_none()
        {
            return eprintln!(
                "skipping: writes to the registry (set FRAMECUT_REGISTRY_TESTS=1 to run)"
            );
        }
        // A private key of this test run, so the real WER settings are never touched.
        let base = format!(r"Software\Framecut-test-{}", std::process::id());
        let _cleanup = Cleanup(base.clone());
        let (exe, other) = ("framecut-test.exe", "other-app.exe");
        assert!(!enabled(&base, exe));
        enable(&base, other).unwrap();
        enable(&base, exe).unwrap();
        enable(&base, exe).unwrap();
        assert!(enabled(&base, exe));
        disable(&base, exe).unwrap();
        assert!(!enabled(&base, exe));
        assert!(enabled(&base, other), "another program's setting stays");
        disable(&base, exe).unwrap();
        // Names that would address `base` itself or another key are refused.
        for bad in ["", r"..\x.exe", "a\0b"] {
            assert!(enable(&base, bad).is_err(), "{bad:?}");
            assert!(disable(&base, bad).is_err(), "{bad:?}");
        }
        assert!(enabled(&base, other));
    }

    #[test]
    fn dumps_of_this_executable_are_told_apart() {
        let exe = "framecut.exe";
        assert!(is_dump_of(Path::new(r"C:\d\framecut.exe.1234.dmp"), exe));
        assert!(is_dump_of(Path::new("Framecut.EXE.7.dmp"), exe));
        for other in [
            "framecut.exe.dmp",
            "framecut.exe.12a.dmp",
            "framecut.exe.12.dmp.tmp",
            "framecut-bench.exe.12.dmp",
            "notframecut.exe.12.dmp",
            "chrome.exe.12.dmp",
        ] {
            assert!(!is_dump_of(Path::new(other), exe), "{other}");
        }
    }

    #[test]
    fn dumps_go_to_crash_dumps_in_local_app_data() {
        let Some(local) = std::env::var_os("LOCALAPPDATA") else {
            return;
        };
        assert_eq!(folder(), Some(Path::new(&local).join("CrashDumps")));
    }
}
