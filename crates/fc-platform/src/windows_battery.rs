//! Battery energy through the battery class driver (`IOCTL_BATTERY_QUERY_STATUS`).
//!
//! Gives remaining capacity in mWh and the charge/discharge rate in mW, which is what energy
//! measurements need. `GetSystemPowerStatus` only reports percentages. Batteries that report
//! relative units instead (`BATTERY_CAPACITY_RELATIVE`) are left out of the sum.

use fc_power::BatteryReading;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::GUID_DEVCLASS_BATTERY;
use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
use windows_sys::Win32::System::Power::{
    BATTERY_CAPACITY_RELATIVE, BATTERY_INFORMATION, BATTERY_POWER_ON_LINE,
    BATTERY_QUERY_INFORMATION, BATTERY_STATUS, BATTERY_UNKNOWN_CAPACITY, BATTERY_UNKNOWN_RATE,
    BATTERY_WAIT_STATUS, BatteryInformation, IOCTL_BATTERY_QUERY_INFORMATION,
    IOCTL_BATTERY_QUERY_STATUS, IOCTL_BATTERY_QUERY_TAG,
};

use crate::windows_device::{Device, interface_paths};

/// One battery's status. `relative` batteries report capacity and rate in vendor units
/// instead of mWh and mW (`BATTERY_CAPACITY_RELATIVE`).
struct Battery {
    status: BATTERY_STATUS,
    relative: bool,
}

fn query(path: &[u16]) -> Option<Battery> {
    let device = Device::open(path, GENERIC_READ | GENERIC_WRITE)?;
    // A zero timeout returns the current tag without waiting for a battery to appear.
    let mut tag = 0u32;
    // SAFETY: `device` is a battery; the IOCTLs take and fill these structures.
    unsafe {
        if !device.ioctl(IOCTL_BATTERY_QUERY_TAG, &0u32, &mut tag) || tag == 0 {
            return None;
        }
        let request = BATTERY_QUERY_INFORMATION {
            BatteryTag: tag,
            InformationLevel: BatteryInformation,
            AtRate: 0,
        };
        let mut info: BATTERY_INFORMATION = std::mem::zeroed();
        if !device.ioctl(IOCTL_BATTERY_QUERY_INFORMATION, &request, &mut info) {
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
        if !device.ioctl(IOCTL_BATTERY_QUERY_STATUS, &request, &mut status) {
            return None;
        }
        Some(Battery {
            status,
            relative: info.Capabilities & BATTERY_CAPACITY_RELATIVE != 0,
        })
    }
}

/// Sum over all batteries that report in mWh. `None` when there is none.
pub fn read() -> Option<BatteryReading> {
    sum(interface_paths(&GUID_DEVCLASS_BATTERY, 8)
        .iter()
        .filter_map(|p| query(p)))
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
