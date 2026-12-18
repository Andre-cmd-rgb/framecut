//! A small wrapper over `HKEY_CURRENT_USER`. Framecut never writes anywhere else (it only
//! reads `HKEY_CLASSES_ROOT`, to see whether a file type's owner still exists).

use std::io;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS, WIN32_ERROR,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_DWORD, REG_EXPAND_SZ,
    REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW,
    RegOpenKeyExW, RegQueryInfoKeyW, RegQueryValueExW, RegSetValueExW,
};

use super::wide;

fn check(code: WIN32_ERROR) -> io::Result<()> {
    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

/// An open key under `HKEY_CURRENT_USER`.
#[derive(Debug)]
pub struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the handle came from RegCreateKeyExW/RegOpenKeyExW and is closed once.
        unsafe { RegCloseKey(self.0) };
    }
}

impl Key {
    /// Opens or creates `HKCU\<path>`.
    pub fn create(path: &str) -> io::Result<Key> {
        let mut key = null_mut();
        // SAFETY: valid wide string, out pointer to a local.
        let code = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                wide(path).as_ptr(),
                0,
                null(),
                REG_OPTION_NON_VOLATILE,
                KEY_READ | KEY_WRITE,
                null(),
                &mut key,
                null_mut(),
            )
        };
        check(code)?;
        Ok(Key(key))
    }

    /// Opens `HKCU\<path>` if it exists.
    pub fn open(path: &str) -> io::Result<Option<Key>> {
        let mut key = null_mut();
        // SAFETY: valid wide string, out pointer to a local.
        let code = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                wide(path).as_ptr(),
                0,
                KEY_READ | KEY_WRITE,
                &mut key,
            )
        };
        if code == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        check(code)?;
        Ok(Some(Key(key)))
    }

    /// Sets a string value; `""` is the key's default value.
    pub fn set(&self, name: &str, value: &str) -> io::Result<()> {
        let data = wide(value);
        // SAFETY: `data` outlives the call; the size includes the terminating NUL.
        let code = unsafe {
            RegSetValueExW(
                self.0,
                wide(name).as_ptr(),
                0,
                REG_SZ,
                data.as_ptr().cast(),
                (data.len() * 2) as u32,
            )
        };
        check(code)
    }

    pub fn set_dword(&self, name: &str, value: u32) -> io::Result<()> {
        let data = value.to_le_bytes();
        // SAFETY: four bytes of data.
        let code =
            unsafe { RegSetValueExW(self.0, wide(name).as_ptr(), 0, REG_DWORD, data.as_ptr(), 4) };
        check(code)
    }

    /// A string value (`REG_SZ` or unexpanded `REG_EXPAND_SZ`), if present.
    pub fn get(&self, name: &str) -> io::Result<Option<String>> {
        let name = wide(name);
        let mut buf: Vec<u16> = vec![0; 256];
        loop {
            let mut kind = 0;
            let mut bytes = (buf.len() * 2) as u32;
            // SAFETY: `bytes` holds the buffer size in bytes.
            let code = unsafe {
                RegQueryValueExW(
                    self.0,
                    name.as_ptr(),
                    null(),
                    &mut kind,
                    buf.as_mut_ptr().cast(),
                    &mut bytes,
                )
            };
            match code {
                ERROR_FILE_NOT_FOUND => return Ok(None),
                ERROR_MORE_DATA => buf.resize(bytes as usize / 2 + 1, 0),
                ERROR_SUCCESS if kind == REG_SZ || kind == REG_EXPAND_SZ => {
                    let mut units = &buf[..(bytes as usize / 2).min(buf.len())];
                    while let [rest @ .., 0] = units {
                        units = rest;
                    }
                    return Ok(Some(String::from_utf16_lossy(units)));
                }
                ERROR_SUCCESS => return Ok(None),
                other => return Err(io::Error::from_raw_os_error(other as i32)),
            }
        }
    }

    /// Deletes a value; a missing one is fine.
    pub fn delete_value(&self, name: &str) -> io::Result<()> {
        // SAFETY: valid wide string.
        let code = unsafe { RegDeleteValueW(self.0, wide(name).as_ptr()) };
        if code == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            check(code)
        }
    }

    /// Whether the key has no values and no subkeys.
    pub fn is_empty(&self) -> bool {
        let (mut subkeys, mut values) = (0u32, 0u32);
        // SAFETY: only the two counts are requested.
        let code = unsafe {
            RegQueryInfoKeyW(
                self.0,
                null_mut(),
                null_mut(),
                null(),
                &mut subkeys,
                null_mut(),
                null_mut(),
                &mut values,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
            )
        };
        code == ERROR_SUCCESS && subkeys == 0 && values == 0
    }
}

/// Whether `HKEY_CLASSES_ROOT\<name>` exists (the user's and the machine's file types merged).
/// Read only.
pub fn class_exists(name: &str) -> bool {
    let mut key = null_mut();
    // SAFETY: valid wide string, out pointer to a local; the key is closed below.
    let code = unsafe {
        RegOpenKeyExW(
            HKEY_CLASSES_ROOT,
            wide(name).as_ptr(),
            0,
            KEY_READ,
            &mut key,
        )
    };
    if code == ERROR_SUCCESS {
        drop(Key(key));
        true
    } else {
        false
    }
}

/// Deletes `HKCU\<path>` with all its subkeys and values; a missing key is fine.
pub fn delete_tree(path: &str) -> io::Result<()> {
    // SAFETY: valid wide string.
    let code = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(path).as_ptr()) };
    if code == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        check(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deletes the test key even when an assertion fails.
    struct Cleanup(String);

    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = delete_tree(&self.0);
        }
    }

    #[test]
    fn writes_reads_and_deletes_under_hkcu() {
        let path = format!(r"Software\Framecut-installer-test-{}", std::process::id());
        let _cleanup = Cleanup(path.clone());
        let key = Key::create(&path).unwrap();
        key.set("", "default").unwrap();
        key.set("Name", "Ünïcødé 测试").unwrap();
        key.set("Long", &"x".repeat(1000)).unwrap();
        key.set_dword("Number", 7).unwrap();
        assert_eq!(key.get("").unwrap().as_deref(), Some("default"));
        assert_eq!(key.get("Name").unwrap().as_deref(), Some("Ünïcødé 测试"));
        assert_eq!(key.get("Long").unwrap().map(|s| s.len()), Some(1000));
        assert_eq!(key.get("Missing").unwrap(), None);
        assert_eq!(key.get("Number").unwrap(), None, "not a string");
        key.delete_value("Name").unwrap();
        key.delete_value("Name").unwrap();
        assert!(!key.is_empty());
        Key::create(&format!(r"{path}\Sub")).unwrap();
        drop(key);
        delete_tree(&path).unwrap();
        assert!(Key::open(&path).unwrap().is_none());
        delete_tree(&path).unwrap();
    }
}
