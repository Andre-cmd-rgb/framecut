//! Platform adapters.
//!
//! This is the only crate (with GPU and decode import adapters later) that calls OS APIs or
//! uses `cfg(target_os)`. Each platform lives in its own module and implements the engine's
//! interfaces. Porting Framecut to a new OS means adding a module here, not editing the engine.
//!
//! | Platform | Power monitor | Machine info |
//! |---|---|---|
//! | Windows | Power-setting and effective-power-mode callbacks; memory pressure from resource notifications (no polling) | Physical cores from the OS |
//! | macOS (todo) | `IOPSNotificationCreateRunLoopSource`, `NSProcessInfo` low power mode | `sysctl hw.physicalcpu` |
//! | Linux (todo) | UPower over D-Bus, or `/sys/class/power_supply` with udev events | `/sys/devices/system/cpu` topology |
//!
//! Until a platform has an adapter, it gets [`fc_power::FixedMonitor`], which reports a
//! plugged-in machine. That is safe: the plugged-in profile is efficient too.

use fc_power::{MachineInfo, PowerMonitor};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod windows_battery;
#[cfg(windows)]
mod windows_memory;

/// The power monitor for this platform.
pub fn power_monitor() -> Box<dyn PowerMonitor> {
    #[cfg(windows)]
    {
        match windows::WindowsPowerMonitor::new() {
            Ok(m) => return Box::new(m),
            Err(e) => {
                eprintln!("framecut: power notifications unavailable ({e}); assuming plugged in")
            }
        }
    }
    Box::new(fc_power::FixedMonitor(None))
}

/// CPU topology for budget scaling.
pub fn machine_info() -> MachineInfo {
    #[cfg(windows)]
    {
        if let Some(info) = windows::machine_info() {
            return info;
        }
    }
    MachineInfo::detect()
}
