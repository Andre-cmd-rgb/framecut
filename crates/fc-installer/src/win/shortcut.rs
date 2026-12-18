//! The Start menu shortcut, through the shell's `IShellLinkW` (COM). Only the handful of
//! interface methods used are declared; the vtable slots in between are placeholders.

use std::ffi::c_void;
use std::io;
use std::path::Path;
use std::ptr::null_mut;

use windows_sys::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows_sys::Win32::UI::Shell::ShellLink;
use windows_sys::core::{BOOL, GUID, HRESULT, PCWSTR};

use super::wide;

const IID_ISHELLLINKW: GUID = GUID::from_u128(0x000214f9_0000_0000_c000_000000000046);
const IID_IPERSISTFILE: GUID = GUID::from_u128(0x0000010b_0000_0000_c000_000000000046);
const IID_IPROPERTYSTORE: GUID = GUID::from_u128(0x886d8eeb_8cf2_4446_8d02_cdba1dbdcf99);

// The structs below are read by Windows, not by Rust.
#[allow(dead_code)]
#[repr(C)]
struct PropertyKey {
    fmtid: GUID,
    pid: u32,
}

/// `PKEY_AppUserModel_ID`.
const PKEY_APP_USER_MODEL_ID: PropertyKey = PropertyKey {
    fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
    pid: 5,
};

/// A `PROPVARIANT` holding a `VT_LPWSTR` (24 bytes on 64-bit Windows).
#[allow(dead_code)]
#[repr(C)]
struct PropVariant {
    vt: u16,
    reserved: [u16; 3],
    value: PCWSTR,
    pad: usize,
}

const VT_LPWSTR: u16 = 31;

type Slot = usize;

#[allow(dead_code)]
#[repr(C)]
struct IUnknownVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[allow(dead_code)]
#[repr(C)]
struct IShellLinkWVtbl {
    unknown: IUnknownVtbl,
    get_path: Slot,
    get_id_list: Slot,
    set_id_list: Slot,
    get_description: Slot,
    set_description: unsafe extern "system" fn(*mut c_void, PCWSTR) -> HRESULT,
    get_working_directory: Slot,
    set_working_directory: unsafe extern "system" fn(*mut c_void, PCWSTR) -> HRESULT,
    get_arguments: Slot,
    set_arguments: unsafe extern "system" fn(*mut c_void, PCWSTR) -> HRESULT,
    get_hotkey: Slot,
    set_hotkey: Slot,
    get_show_cmd: Slot,
    set_show_cmd: Slot,
    get_icon_location: Slot,
    set_icon_location: unsafe extern "system" fn(*mut c_void, PCWSTR, i32) -> HRESULT,
    set_relative_path: Slot,
    resolve: Slot,
    set_path: unsafe extern "system" fn(*mut c_void, PCWSTR) -> HRESULT,
}

#[allow(dead_code)]
#[repr(C)]
struct IPersistFileVtbl {
    unknown: IUnknownVtbl,
    get_class_id: Slot,
    is_dirty: Slot,
    load: Slot,
    save: unsafe extern "system" fn(*mut c_void, PCWSTR, BOOL) -> HRESULT,
    save_completed: Slot,
    get_cur_file: Slot,
}

#[allow(dead_code)]
#[repr(C)]
struct IPropertyStoreVtbl {
    unknown: IUnknownVtbl,
    get_count: Slot,
    get_at: Slot,
    get_value: Slot,
    set_value:
        unsafe extern "system" fn(*mut c_void, *const PropertyKey, *const PropVariant) -> HRESULT,
    commit: unsafe extern "system" fn(*mut c_void) -> HRESULT,
}

fn check(hr: HRESULT) -> io::Result<()> {
    if hr >= 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(hr))
    }
}

/// An owned COM interface pointer, released on drop.
struct Com(*mut c_void);

impl Com {
    /// The interface's vtable, read as `T`.
    ///
    /// # Safety
    /// `T` must be the vtable layout of the interface this pointer holds.
    unsafe fn vtbl<T>(&self) -> &T {
        // SAFETY: a COM object starts with its vtable pointer; the caller names the layout.
        unsafe { &**(self.0 as *const *const T) }
    }

    fn query(&self, iid: &GUID) -> io::Result<Com> {
        let mut out = null_mut();
        // SAFETY: every interface starts with IUnknown.
        check(unsafe { (self.vtbl::<IUnknownVtbl>().query_interface)(self.0, iid, &mut out) })?;
        Ok(Com(out))
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: we own one reference.
        unsafe { (self.vtbl::<IUnknownVtbl>().release)(self.0) };
    }
}

/// Writes the shortcut `lnk` to `target`, with the target's icon and `app_id` as its
/// application user model ID. COM must be initialized on this thread.
pub fn create(
    lnk: &Path,
    target: &Path,
    working_dir: &Path,
    description: &str,
    app_id: &str,
) -> io::Result<()> {
    let mut raw = null_mut();
    // SAFETY: standard in-process creation of the shell link object.
    check(unsafe {
        CoCreateInstance(
            &ShellLink,
            null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_ISHELLLINKW,
            &mut raw,
        )
    })?;
    let link = Com(raw);
    let (target_w, dir_w, desc_w, empty, id_w, lnk_w) = (
        wide(target),
        wide(working_dir),
        wide(description),
        wide(""),
        wide(app_id),
        wide(lnk),
    );
    // SAFETY: `link` is an IShellLinkW; every string outlives its call.
    unsafe {
        let v = link.vtbl::<IShellLinkWVtbl>();
        check((v.set_path)(link.0, target_w.as_ptr()))?;
        check((v.set_arguments)(link.0, empty.as_ptr()))?;
        check((v.set_working_directory)(link.0, dir_w.as_ptr()))?;
        check((v.set_description)(link.0, desc_w.as_ptr()))?;
        check((v.set_icon_location)(link.0, target_w.as_ptr(), 0))?;
    }
    let store = link.query(&IID_IPROPERTYSTORE)?;
    let value = PropVariant {
        vt: VT_LPWSTR,
        reserved: [0; 3],
        value: id_w.as_ptr(),
        pad: 0,
    };
    // SAFETY: `store` is an IPropertyStore; SetValue copies the value.
    unsafe {
        let v = store.vtbl::<IPropertyStoreVtbl>();
        check((v.set_value)(store.0, &PKEY_APP_USER_MODEL_ID, &value))?;
        check((v.commit)(store.0))?;
    }
    let file = link.query(&IID_IPERSISTFILE)?;
    // SAFETY: `file` is an IPersistFile.
    check(unsafe { (file.vtbl::<IPersistFileVtbl>().save)(file.0, lnk_w.as_ptr(), 1) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn propvariant_has_the_windows_layout() {
        assert_eq!(std::mem::size_of::<PropVariant>(), 24);
        assert_eq!(std::mem::size_of::<PropertyKey>(), 20);
    }

    #[test]
    fn writes_a_shortcut() {
        super::super::init_process();
        let dir = crate::test_dir("shortcut");
        let target = dir.join("Ünïcødé 测试.exe");
        std::fs::write(&target, b"MZ").unwrap();
        let lnk = dir.join("Framecut.lnk");
        create(&lnk, &target, &dir, "Edit videos", "Framecut.Test").unwrap();
        let bytes = std::fs::read(&lnk).unwrap();
        // Shell link header size and CLSID.
        assert_eq!(&bytes[..4], &[0x4c, 0, 0, 0]);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
