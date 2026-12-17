//! Battery energy through the battery class driver (`IOCTL_BATTERY_QUERY_STATUS`).
//!
//! Gives remaining capacity in mWh and the charge/discharge rate in mW, which is what energy
//! measurements need. `GetSystemPowerStatus` only reports percentages.

use std::ffi::c_void;

use fc_power::BatteryReading;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, GUID_DEVCLASS_BATTERY, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces,
    SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
};
use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Power::{
    BATTERY_POWER_ON_LINE, BATTERY_STATUS, BATTERY_UNKNOWN_CAPACITY, BATTERY_UNKNOWN_RATE, BATTERY_WAIT_STATUS,
    IOCTL_BATTERY_QUERY_STATUS, IOCTL_BATTERY_QUERY_TAG,
};

/// Device paths of all batteries, as NUL-terminated UTF-16.
fn battery_paths() -> Vec<Vec<u16>> {
    let mut paths = Vec::new();
    // SAFETY: SetupAPI enumeration with properly sized structures; the list is destroyed.
    unsafe {
        let set = SetupDiGetClassDevsW(&GUID_DEVCLASS_BATTERY, std::ptr::null(), std::ptr::null_mut(), DIGCF_PRESENT | DIGCF_DEVICEINTERFACE);
        if set == INVALID_HANDLE_VALUE as isize || set == -1 {
            return paths;
        }
        for index in 0..8 {
            let mut iface = SP_DEVICE_INTERFACE_DATA { cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32, ..Default::default() };
            if SetupDiEnumDeviceInterfaces(set, std::ptr::null(), &GUID_DEVCLASS_BATTERY, index, &mut iface) == 0 {
                break;
            }
            let mut needed = 0u32;
            SetupDiGetDeviceInterfaceDetailW(set, &iface, std::ptr::null_mut(), 0, &mut needed, std::ptr::null_mut());
            if needed == 0 {
                continue;
            }
            // u64 storage keeps the detail struct aligned.
            let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
            let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*detail).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(set, &iface, detail, needed, std::ptr::null_mut(), std::ptr::null_mut()) == 0 {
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

fn query(path: &[u16]) -> Option<BATTERY_STATUS> {
    // SAFETY: opening the battery device and two IOCTLs with correctly sized buffers.
    unsafe {
        let h = CreateFileW(
            path.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        );
        if h == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut wait = 0u32;
        let mut tag = 0u32;
        let mut got = 0u32;
        let ok = DeviceIoControl(
            h,
            IOCTL_BATTERY_QUERY_TAG,
            &wait as *const u32 as *const c_void,
            4,
            &mut tag as *mut u32 as *mut c_void,
            4,
            &mut got,
            std::ptr::null_mut(),
        );
        wait = 0;
        let _ = wait;
        let mut status: BATTERY_STATUS = std::mem::zeroed();
        let result = if ok != 0 && tag != 0 {
            let request = BATTERY_WAIT_STATUS { BatteryTag: tag, Timeout: 0, PowerState: 0, LowCapacity: 0, HighCapacity: 0 };
            let ok = DeviceIoControl(
                h,
                IOCTL_BATTERY_QUERY_STATUS,
                &request as *const BATTERY_WAIT_STATUS as *const c_void,
                std::mem::size_of::<BATTERY_WAIT_STATUS>() as u32,
                &mut status as *mut BATTERY_STATUS as *mut c_void,
                std::mem::size_of::<BATTERY_STATUS>() as u32,
                &mut got,
                std::ptr::null_mut(),
            );
            (ok != 0).then_some(status)
        } else {
            None
        };
        CloseHandle(h);
        result
    }
}

/// Sum over all batteries. `None` when there is no battery or capacity isn't reported.
pub fn read() -> Option<BatteryReading> {
    let mut capacity = 0u32;
    let mut rate: Option<i32> = None;
    let mut on_ac = false;
    let mut any = false;
    for path in battery_paths() {
        let Some(s) = query(&path) else { continue };
        if s.Capacity == BATTERY_UNKNOWN_CAPACITY {
            continue;
        }
        any = true;
        capacity = capacity.saturating_add(s.Capacity);
        if s.Rate as u32 != BATTERY_UNKNOWN_RATE {
            rate = Some(rate.unwrap_or(0) + s.Rate);
        }
        on_ac |= s.PowerState & BATTERY_POWER_ON_LINE != 0;
    }
    any.then_some(BatteryReading { capacity_mwh: capacity, rate_mw: rate, on_ac })
}
