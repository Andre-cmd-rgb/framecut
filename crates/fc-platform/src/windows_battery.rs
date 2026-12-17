//! Battery energy through the battery class driver (`IOCTL_BATTERY_QUERY_STATUS`).
//!
//! Gives remaining capacity in mWh and the charge/discharge rate in mW, which is what energy
//! measurements need. `GetSystemPowerStatus` only reports percentages. Batteries that report
//! relative units instead (`BATTERY_CAPACITY_RELATIVE`) are left out of the sum.

use std::ffi::c_void;

use fc_power::BatteryReading;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, GUID_DEVCLASS_BATTERY, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces,
    SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Power::{
    BATTERY_CAPACITY_RELATIVE, BATTERY_INFORMATION, BATTERY_POWER_ON_LINE,
    BATTERY_QUERY_INFORMATION, BATTERY_STATUS, BATTERY_UNKNOWN_CAPACITY, BATTERY_UNKNOWN_RATE,
    BATTERY_WAIT_STATUS, BatteryInformation, IOCTL_BATTERY_QUERY_INFORMATION,
    IOCTL_BATTERY_QUERY_STATUS, IOCTL_BATTERY_QUERY_TAG,
};

/// Device paths of all batteries, as NUL-terminated UTF-16.
fn battery_paths() -> Vec<Vec<u16>> {
    let mut paths = Vec::new();
    // SAFETY: SetupAPI enumeration with properly sized structures; the list is destroyed.
    unsafe {
        let set = SetupDiGetClassDevsW(
            &GUID_DEVCLASS_BATTERY,
            std::ptr::null(),
            std::ptr::null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        );
        if set == INVALID_HANDLE_VALUE as isize {
            return paths;
        }
        for index in 0..8 {
            let mut iface = SP_DEVICE_INTERFACE_DATA {
                cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiEnumDeviceInterfaces(
                set,
                std::ptr::null(),
                &GUID_DEVCLASS_BATTERY,
                index,
                &mut iface,
            ) == 0
            {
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

/// One battery's status. `relative` batteries report capacity and rate in vendor units
/// instead of mWh and mW (`BATTERY_CAPACITY_RELATIVE`).
struct Battery {
    status: BATTERY_STATUS,
    relative: bool,
}

/// `DeviceIoControl` with typed input and output buffers.
///
/// # Safety
/// `h` is an open device handle and `ioctl` takes an `I` and fills an `O`.
unsafe fn ioctl<I, O>(h: HANDLE, ioctl: u32, input: &I, output: &mut O) -> bool {
    let mut got = 0u32;
    // SAFETY: both buffers are valid for their sizes for the duration of the call.
    unsafe {
        DeviceIoControl(
            h,
            ioctl,
            input as *const I as *const c_void,
            std::mem::size_of::<I>() as u32,
            output as *mut O as *mut c_void,
            std::mem::size_of::<O>() as u32,
            &mut got,
            std::ptr::null_mut(),
        ) != 0
    }
}

fn query(path: &[u16]) -> Option<Battery> {
    // SAFETY: `path` is NUL-terminated; the handle is closed below.
    let h = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return None;
    }
    let query = || {
        // A zero timeout returns the current tag without waiting for a battery to appear.
        let mut tag = 0u32;
        // SAFETY: `h` is a battery device; the IOCTLs take and fill these structures.
        unsafe {
            if !ioctl(h, IOCTL_BATTERY_QUERY_TAG, &0u32, &mut tag) || tag == 0 {
                return None;
            }
            let request = BATTERY_QUERY_INFORMATION {
                BatteryTag: tag,
                InformationLevel: BatteryInformation,
                AtRate: 0,
            };
            let mut info: BATTERY_INFORMATION = std::mem::zeroed();
            if !ioctl(h, IOCTL_BATTERY_QUERY_INFORMATION, &request, &mut info) {
                return None;
            }
            let request = BATTERY_WAIT_STATUS {
                BatteryTag: tag,
                Timeout: 0,
                PowerState: 0,
                LowCapacity: 0,
                HighCapacity: 0,
            };
            let mut status: BATTERY_STATUS = std::mem::zeroed();
            if !ioctl(h, IOCTL_BATTERY_QUERY_STATUS, &request, &mut status) {
                return None;
            }
            Some(Battery {
                status,
                relative: info.Capabilities & BATTERY_CAPACITY_RELATIVE != 0,
            })
        }
    };
    let battery = query();
    // SAFETY: closing the handle opened above, once.
    unsafe { CloseHandle(h) };
    battery
}

/// Sum over all batteries that report in mWh. `None` when there is none.
pub fn read() -> Option<BatteryReading> {
    sum(battery_paths().iter().filter_map(|p| query(p)))
}

fn sum(batteries: impl IntoIterator<Item = Battery>) -> Option<BatteryReading> {
    let mut capacity = 0u32;
    let mut rate: Option<i32> = None;
    let mut on_ac = false;
    let mut any = false;
    for b in batteries {
        let s = &b.status;
        on_ac |= s.PowerState & BATTERY_POWER_ON_LINE != 0;
        if b.relative || s.Capacity == BATTERY_UNKNOWN_CAPACITY {
            continue;
        }
        any = true;
        capacity = capacity.saturating_add(s.Capacity);
        if s.Rate as u32 != BATTERY_UNKNOWN_RATE {
            rate = Some(rate.unwrap_or(0).saturating_add(s.Rate));
        }
    }
    any.then_some(BatteryReading {
        capacity_mwh: capacity,
        rate_mw: rate,
        on_ac,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn battery(capacity: u32, rate: i32, on_line: bool, relative: bool) -> Battery {
        Battery {
            status: BATTERY_STATUS {
                PowerState: if on_line { BATTERY_POWER_ON_LINE } else { 0 },
                Capacity: capacity,
                Voltage: 0,
                Rate: rate,
            },
            relative,
        }
    }

    #[test]
    fn sums_batteries_in_mwh_only() {
        let r = sum([
            battery(30_000, -5_000, false, false),
            battery(20_000, -2_000, false, false),
        ])
        .unwrap();
        assert_eq!(
            (r.capacity_mwh, r.rate_mw, r.on_ac),
            (50_000, Some(-7_000), false)
        );
        // Relative units (some VMs and firmware) are not milliwatt-hours.
        assert_eq!(sum([battery(80, -1, true, true)]), None);
        let r = sum([
            battery(80, -1, true, true),
            battery(10_000, BATTERY_UNKNOWN_RATE as i32, false, false),
        ])
        .unwrap();
        assert_eq!((r.capacity_mwh, r.rate_mw, r.on_ac), (10_000, None, true));
        assert_eq!(
            sum([battery(BATTERY_UNKNOWN_CAPACITY, 0, false, false)]),
            None
        );
        assert_eq!(sum([]), None);
    }

    #[test]
    fn reads_this_machine_without_failing() {
        // `None` on desktops; on laptops a plausible reading.
        if let Some(r) = read() {
            assert!(r.capacity_mwh > 0, "{r:?}");
        }
    }
}
