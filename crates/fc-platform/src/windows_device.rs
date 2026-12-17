//! Device interface enumeration and `DeviceIoControl` helpers shared by the battery and
//! energy meter readers.

use std::ffi::c_void;

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces,
    SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::core::GUID;

/// Device paths of the present interfaces of class `guid`, as NUL-terminated UTF-16. At most
/// `max` of them.
pub fn interface_paths(guid: &GUID, max: u32) -> Vec<Vec<u16>> {
    let mut paths = Vec::new();
    // SAFETY: SetupAPI enumeration with properly sized structures; the list is destroyed.
    unsafe {
        let set = SetupDiGetClassDevsW(
            guid,
            std::ptr::null(),
            std::ptr::null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        );
        if set == INVALID_HANDLE_VALUE as isize {
            return paths;
        }
        for index in 0..max {
            let mut iface = SP_DEVICE_INTERFACE_DATA {
                cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiEnumDeviceInterfaces(set, std::ptr::null(), guid, index, &mut iface) == 0 {
                break;
            }
            let mut needed = 0u32;
            SetupDiGetDeviceInterfaceDetailW(
                set,
                &iface,
                std::ptr::null_mut(),
                0,
                &mut needed,
                std::ptr::null_mut(),
            );
            if needed == 0 {
                continue;
            }
            // u64 storage keeps the detail struct aligned.
            let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
            let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*detail).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(
                set,
                &iface,
                detail,
                needed,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            ) == 0
            {
                continue;
            }
            let start = std::ptr::addr_of!((*detail).DevicePath) as *const u16;
            let mut len = 0;
            while *start.add(len) != 0 {
                len += 1;
            }
            let mut path = std::slice::from_raw_parts(start, len).to_vec();
            path.push(0);
            paths.push(path);
        }
        SetupDiDestroyDeviceInfoList(set);
    }
    paths
}

/// An open device handle, closed on drop.
#[derive(Debug)]
pub struct Device(HANDLE);

// SAFETY: a device handle may be used and closed from any thread; `DeviceIoControl` on one
// handle from several threads is allowed (each call has its own buffers).
unsafe impl Send for Device {}
unsafe impl Sync for Device {}

impl Device {
    /// Opens `path` (NUL-terminated) with `access` rights for synchronous I/O.
    pub fn open(path: &[u16], access: u32) -> Option<Device> {
        debug_assert_eq!(path.last(), Some(&0));
        // SAFETY: `path` is NUL-terminated; the handle is owned by the returned value.
        let h = unsafe {
            CreateFileW(
                path.as_ptr(),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        (h != INVALID_HANDLE_VALUE).then_some(Device(h))
    }

    /// `DeviceIoControl` with a typed input and output, for IOCTLs that take an `I` and fill
    /// an `O`. Returns whether the call succeeded.
    ///
    /// # Safety
    /// `code` must be an IOCTL whose input and output buffers have exactly these layouts.
    pub unsafe fn ioctl<I, O>(&self, code: u32, input: &I, output: &mut O) -> bool {
        let mut got = 0u32;
        // SAFETY: both buffers are valid for their sizes for the duration of the call.
        unsafe {
            DeviceIoControl(
                self.0,
                code,
                input as *const I as *const c_void,
                std::mem::size_of::<I>() as u32,
                output as *mut O as *mut c_void,
                std::mem::size_of::<O>() as u32,
                &mut got,
                std::ptr::null_mut(),
            ) != 0
        }
    }

    /// `DeviceIoControl` without input that fills a byte buffer. Returns the bytes written.
    pub fn ioctl_bytes(&self, code: u32, output: &mut [u8]) -> Option<usize> {
        let mut got = 0u32;
        // SAFETY: no input; `output` is valid for its length for the duration of the call.
        let ok = unsafe {
            DeviceIoControl(
                self.0,
                code,
                std::ptr::null(),
                0,
                output.as_mut_ptr() as *mut c_void,
                output.len() as u32,
                &mut got,
                std::ptr::null_mut(),
            )
        };
        (ok != 0).then_some(got as usize)
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: the handle came from `CreateFileW` and is closed once.
        unsafe { CloseHandle(self.0) };
    }
}
