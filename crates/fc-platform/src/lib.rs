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
//! Files a job writes and then publishes ([`create_held`], [`release_hold`],
//! [`remove_unused`], [`rename_no_replace`], [`rename_checked`], [`FileId`], [`user_on_machine`],
//! [`free_space`]) live here too: holding a file against renames, knowing whether anyone uses
//! it, renaming without replacing, telling files apart, whose they are and a volume's free
//! space all need the OS.

use fc_power::{MachineInfo, PowerMonitor};

mod energy;
mod files;

pub use energy::{EnergyChannel, EnergyMeter, EnergyReading, EnergyUse, Rail};
pub use files::{
    FileId, create_held, free_space, largest_file, release_hold, remove_unused, rename_checked,
    rename_no_replace, user_on_machine,
};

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
mod windows_crash;
#[cfg(windows)]
mod windows_device;
#[cfg(windows)]
mod windows_emi;
#[cfg(windows)]
mod windows_memory;
#[cfg(windows)]
mod windows_screen;

/// The power monitor for this platform.
pub fn power_monitor() -> Box<dyn PowerMonitor> {
    #[cfg(windows)]
    {
        match windows::WindowsPowerMonitor::new() {
            Ok(m) => return Box::new(m),
            Err(e) => {
                log::warn!("power notifications unavailable ({e}); assuming plugged in")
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
                log::warn!("power notifications unavailable ({e}); assuming plugged in")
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

/// Keeps the screen on, and with it the computer awake, while the user watches without touching
/// anything. Until dropped. Closing the lid still puts the computer to sleep.
#[derive(Debug)]
pub struct ScreenOn {
    #[cfg(windows)]
    _request: windows_screen::ScreenRequest,
}

impl ScreenOn {
    /// `reason` is what the OS tells people who ask what keeps their screen on. `None` where
    /// it can't be done: on Windows the log says why, other platforms have no adapter yet.
    pub fn hold(reason: &str) -> Option<ScreenOn> {
        #[cfg(windows)]
        {
            windows_screen::ScreenRequest::new(reason)
                .inspect_err(|e| log::warn!("the screen may turn off during playback: {e}"))
                .ok()
                .map(|request| ScreenOn { _request: request })
        }
        #[cfg(not(windows))]
        {
            let _ = reason;
            None
        }
    }
}

/// Crash dumps of this app, written by the OS when the process crashes, to diagnose a crash
/// after the fact (open them with the build's `.pdb` for symbols). Off unless the app turns
/// them on; the setting is per user and per executable and lasts until turned off.
///
/// On Windows, Windows Error Reporting writes them: a key for this executable's file name
/// under `LocalDumps` in the current user's registry hive turns them on. WER runs outside the
/// process, so it catches what in-process handlers can't: a heap corruption ends the process
/// with a fail-fast that skips them. Without an administrator WER can't be told where to put
/// them, how many to keep or what to include (its per-user key honors none of those
/// settings): dumps are default minidumps, named `<exe>.<process id>.dmp`, in WER's own
/// folder ([`folder`]), which keeps the newest 10 files. Other programs' dumps may share it,
/// so pick ours with [`is_own_dump`]. Other platforms have no adapter yet.
pub mod crash_dumps {
    use std::path::{Path, PathBuf};

    #[cfg(windows)]
    fn exe_name() -> Result<String, String> {
        let exe =
            std::env::current_exe().map_err(|e| format!("can't find this executable: {e}"))?;
        exe.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| "this executable has no file name".to_string())
    }

    /// Has a dump written whenever this executable crashes. Returns the folder they go to.
    pub fn enable() -> Result<PathBuf, String> {
        #[cfg(windows)]
        {
            let folder = crate::windows_crash::folder()
                .ok_or_else(|| "no local application data folder".to_string())?;
            crate::windows_crash::enable(crate::windows_crash::LOCAL_DUMPS, &exe_name()?)?;
            Ok(folder)
        }
        #[cfg(not(windows))]
        {
            Err("crash dumps are not supported on this platform yet".into())
        }
    }

    /// Stops writing dumps for this executable. Dumps already written stay.
    pub fn disable() -> Result<(), String> {
        #[cfg(windows)]
        {
            crate::windows_crash::disable(crate::windows_crash::LOCAL_DUMPS, &exe_name()?)
        }
        #[cfg(not(windows))]
        {
            Ok(())
        }
    }

    /// Where dumps of this executable go, if they are on.
    pub fn folder() -> Option<PathBuf> {
        #[cfg(windows)]
        {
            let exe = exe_name().ok()?;
            crate::windows_crash::enabled(crate::windows_crash::LOCAL_DUMPS, &exe)
                .then(crate::windows_crash::folder)
                .flatten()
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    /// Whether `file` (in [`folder`]) is a dump of this executable rather than of another
    /// program writing to the same folder.
    pub fn is_own_dump(file: &Path) -> bool {
        #[cfg(windows)]
        {
            exe_name().is_ok_and(|exe| crate::windows_crash::is_dump_of(file, &exe))
        }
        #[cfg(not(windows))]
        {
            let _ = file;
            false
        }
    }
}
