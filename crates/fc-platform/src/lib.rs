//! Platform adapters.
//!
//! This is the only crate (with GPU and decode import adapters later) that calls OS APIs or
//! uses `cfg(target_os)`. Each platform lives in its own module and implements the engine's
//! interfaces. Porting Framecut to a new OS means adding a module here, not editing the engine.
//!
//! | Platform | Power monitor | Pressure | Machine info | Energy meter |
//! |---|---|---|---|---|
//! | Windows | Power-setting and effective-power-mode callbacks | Memory: resource notifications. Thermal: none without polling (see `windows.rs`) | Physical cores from the OS | EMI (RAPL package and cores), battery |
//! | Linux | `/sys/class/power_supply` with kernel uevents over netlink; `platform_profile` with sysfs notification | None yet | `/sys/devices/system/cpu` topology | Readable powercap zones, battery |
//! | macOS | IOKit power sources on a run-loop thread; low power mode | Thermal: the OS thermal pressure level | `sysctl hw.physicalcpu` | Battery (`AppleSmartBattery`) |
//!
//! Every adapter waits for the OS to report a change; none polls. The Linux and macOS
//! adapters are compile-checked from Windows. Each platform's parsing and mapping
//! (`windows_map`, `linux_sysfs`, `macos_map`) is plain code whose tests run on every
//! platform.
//!
//! Elsewhere, or when an adapter fails to start, the monitor is [`fc_power::FixedMonitor`],
//! which reports a plugged-in machine. That is safe: the plugged-in profile is efficient too.
//!
//! Files a job writes and then publishes ([`create_held`], [`rename_no_replace`], [`FileId`])
//! live here too: holding a file against renames, renaming without replacing and telling
//! files apart all need the OS.

use fc_power::{MachineInfo, PowerMonitor};

mod energy;
mod files;

pub use energy::{EnergyChannel, EnergyMeter, EnergyReading, EnergyUse, Rail};
pub use files::{FileId, create_held, rename_no_replace};

#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod linux_sysfs;
#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod macos_map;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod windows_map;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod windows_battery;
#[cfg(windows)]
mod windows_device;
#[cfg(windows)]
mod windows_emi;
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
    #[cfg(target_os = "linux")]
    {
        return Box::new(linux::LinuxPowerMonitor::new());
    }
    #[cfg(target_os = "macos")]
    {
        match macos::MacPowerMonitor::new() {
            Ok(m) => return Box::new(m),
            Err(e) => {
                eprintln!("framecut: power notifications unavailable ({e}); assuming plugged in")
            }
        }
    }
    #[allow(unreachable_code)]
    Box::new(fc_power::FixedMonitor(None))
}

/// CPU topology for budget scaling.
pub fn machine_info() -> MachineInfo {
    #[cfg(windows)]
    let exact = windows::machine_info();
    #[cfg(target_os = "linux")]
    let exact = linux::machine_info();
    #[cfg(target_os = "macos")]
    let exact = macos::machine_info();
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let exact: Option<MachineInfo> = None;
    exact.unwrap_or_else(MachineInfo::detect)
}

/// Every energy counter this machine exposes to this user, for measurements (benches,
/// reports). Never used by the app itself. See [`EnergyMeter`] and the `energy` example.
pub fn energy_meter() -> EnergyMeter {
    #[allow(unused_mut)]
    let mut sources: Vec<Box<dyn energy::EnergySource>> = Vec::new();
    #[cfg(windows)]
    {
        sources.extend(windows_emi::sources());
        sources.extend(energy::BatterySource::open(windows_battery::read));
    }
    #[cfg(target_os = "linux")]
    {
        sources.extend(linux::energy_sources());
        sources.extend(energy::BatterySource::open(linux::battery));
    }
    #[cfg(target_os = "macos")]
    {
        sources.extend(energy::BatterySource::open(macos::battery));
    }
    EnergyMeter::from_sources(sources)
}
