//! Windows adapter.

use std::ffi::c_void;
use std::fmt;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use fc_power::{
    MachineInfo, OsPowerMode, PowerMonitor, PowerObservation, PowerSource, Pressure, WatchGuard,
};
use windows_sys::Win32::System::Power::{
    DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, EFFECTIVE_POWER_MODE, EFFECTIVE_POWER_MODE_V2,
    EffectivePowerModeBalanced, EffectivePowerModeBatterySaver, EffectivePowerModeBetterBattery,
    EffectivePowerModeGameMode, EffectivePowerModeHighPerformance,
    EffectivePowerModeMaxPerformance, GetSystemPowerStatus,
    PowerRegisterForEffectivePowerModeNotifications, PowerSettingRegisterNotification,
    PowerSettingUnregisterNotification, PowerUnregisterFromEffectivePowerModeNotifications,
    SYSTEM_POWER_STATUS,
};
use windows_sys::Win32::System::SystemInformation::{
    GetLogicalProcessorInformationEx, RelationProcessorCore,
    SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
};
use windows_sys::Win32::System::SystemServices::{
    GUID_ACDC_POWER_SOURCE, GUID_POWER_SAVING_STATUS,
};
use windows_sys::Win32::UI::WindowsAndMessaging::DEVICE_NOTIFY_CALLBACK;
use windows_sys::core::GUID;

const MODE_UNKNOWN: i32 = -1;

type Listener = Arc<dyn Fn() + Send + Sync>;

/// State shared with OS callbacks. Lives at a stable address inside an `Arc` for as long as
/// any registration exists.
struct Shared {
    effective_mode: AtomicI32,
    listeners: Mutex<Vec<(u64, Listener)>>,
    next_listener: AtomicU64,
}

impl Shared {
    fn notify(&self) {
        let listeners: Vec<Listener> = {
            let l = self.listeners.lock().unwrap_or_else(|e| e.into_inner());
            l.iter().map(|(_, f)| Arc::clone(f)).collect()
        };
        for f in listeners {
            f();
        }
    }
}

/// Reads power state through `GetSystemPowerStatus` and listens for changes with
/// power-setting and effective-power-mode callbacks. Nothing polls.
pub struct WindowsPowerMonitor {
    shared: Arc<Shared>,
    // Boxed so the address handed to Windows stays valid.
    _subscribe: Box<DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS>,
    setting_handles: Vec<*mut c_void>,
    mode_handle: *mut c_void,
}

// SAFETY: the raw handles are only used to unregister in `Drop`, which Windows allows from
// any thread. All shared state is behind atomics and a mutex.
unsafe impl Send for WindowsPowerMonitor {}
unsafe impl Sync for WindowsPowerMonitor {}

impl fmt::Debug for WindowsPowerMonitor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowsPowerMonitor")
            .field(
                "effective_mode",
                &self.shared.effective_mode.load(Ordering::Relaxed),
            )
            .field(
                "registrations",
                &(self.setting_handles.len() + usize::from(!self.mode_handle.is_null())),
            )
            .finish()
    }
}

unsafe extern "system" fn on_power_setting(
    context: *const c_void,
    _kind: u32,
    _setting: *const c_void,
) -> u32 {
    // SAFETY: `context` is `Arc::as_ptr(&shared)`, kept alive until the registration is removed.
    let shared = unsafe { &*(context as *const Shared) };
    shared.notify();
    0
}

unsafe extern "system" fn on_effective_mode(mode: EFFECTIVE_POWER_MODE, context: *const c_void) {
    // SAFETY: as above.
    let shared = unsafe { &*(context as *const Shared) };
    let old = shared.effective_mode.swap(mode, Ordering::SeqCst);
    if old != mode {
        shared.notify();
    }
}

impl WindowsPowerMonitor {
    pub fn new() -> Result<WindowsPowerMonitor, String> {
        let shared = Arc::new(Shared {
            effective_mode: AtomicI32::new(MODE_UNKNOWN),
            listeners: Mutex::new(Vec::new()),
            next_listener: AtomicU64::new(1),
        });
        let context = Arc::as_ptr(&shared) as *mut c_void;
        let subscribe = Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(on_power_setting),
            Context: context,
        });
        let mut monitor = WindowsPowerMonitor {
            shared,
            _subscribe: subscribe,
            setting_handles: Vec::new(),
            mode_handle: std::ptr::null_mut(),
        };

        for guid in [GUID_ACDC_POWER_SOURCE, GUID_POWER_SAVING_STATUS] {
            let mut handle = std::ptr::null_mut();
            let recipient =
                &*monitor._subscribe as *const DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS as *mut c_void;
            // SAFETY: `guid` and `recipient` are valid for the call; Windows keeps `recipient`'s
            // callback and context, both of which outlive the registration (see `Drop`).
            let err = unsafe {
                PowerSettingRegisterNotification(
                    &guid as *const GUID,
                    DEVICE_NOTIFY_CALLBACK,
                    recipient,
                    &mut handle,
                )
            };
            if err != 0 {
                return Err(format!(
                    "PowerSettingRegisterNotification failed with error {err}"
                ));
            }
            monitor.setting_handles.push(handle);
        }

        let mut handle = std::ptr::null_mut();
        // SAFETY: the callback and context outlive the registration (see `Drop`). Windows calls
        // the callback once right away with the current mode.
        let hr = unsafe {
            PowerRegisterForEffectivePowerModeNotifications(
                EFFECTIVE_POWER_MODE_V2,
                Some(on_effective_mode),
                context,
                &mut handle,
            )
        };
        // Older Windows builds lack this API; power source and battery saver still work.
        if hr >= 0 {
            monitor.mode_handle = handle;
        }
        Ok(monitor)
    }
}

impl Drop for WindowsPowerMonitor {
    fn drop(&mut self) {
        for h in self.setting_handles.drain(..) {
            // SAFETY: `h` came from a successful registration and is unregistered once.
            unsafe { PowerSettingUnregisterNotification(h as isize) };
        }
        if !self.mode_handle.is_null() {
            // SAFETY: as above. After this returns no callback runs, so `shared` may drop.
            unsafe { PowerUnregisterFromEffectivePowerModeNotifications(self.mode_handle) };
        }
    }
}

#[allow(non_upper_case_globals)] // Windows constant names
fn os_mode(mode: i32) -> OsPowerMode {
    match mode {
        EffectivePowerModeBatterySaver | EffectivePowerModeBetterBattery => {
            OsPowerMode::BestEfficiency
        }
        EffectivePowerModeBalanced => OsPowerMode::Balanced,
        EffectivePowerModeHighPerformance
        | EffectivePowerModeMaxPerformance
        | EffectivePowerModeGameMode => OsPowerMode::BestPerformance,
        _ => OsPowerMode::Unknown,
    }
}

/// Maps `SYSTEM_POWER_STATUS` to an observation. Separate from the OS call so it can be tested.
fn observation_from(status: &SYSTEM_POWER_STATUS, effective_mode: i32) -> PowerObservation {
    const NO_SYSTEM_BATTERY: u8 = 128;
    const UNKNOWN_STATUS: u8 = 255;
    let has_battery =
        status.BatteryFlag != UNKNOWN_STATUS && status.BatteryFlag & NO_SYSTEM_BATTERY == 0;
    let source = match status.ACLineStatus {
        1 => PowerSource::Ac,
        0 => PowerSource::Battery,
        // A machine without a battery is a desktop.
        _ if !has_battery && status.BatteryFlag != UNKNOWN_STATUS => PowerSource::Ac,
        _ => PowerSource::Unknown,
    };
    PowerObservation {
        source,
        battery_saver: status.SystemStatusFlag & 1 == 1
            || effective_mode == EffectivePowerModeBatterySaver,
        battery_percent: (has_battery && status.BatteryLifePercent <= 100)
            .then_some(status.BatteryLifePercent),
        os_mode: os_mode(effective_mode),
        thermal: Pressure::None,
        memory: Pressure::None,
    }
}

impl PowerMonitor for WindowsPowerMonitor {
    fn battery(&self) -> Option<fc_power::BatteryReading> {
        crate::windows_battery::read()
    }

    fn observe(&self) -> PowerObservation {
        // SAFETY: plain out-parameter call.
        let mut status: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetSystemPowerStatus(&mut status) };
        if ok == 0 {
            return PowerObservation {
                source: PowerSource::Unknown,
                ..PowerObservation::DESKTOP
            };
        }
        observation_from(&status, self.shared.effective_mode.load(Ordering::SeqCst))
    }

    fn watch(&self, on_change: Box<dyn Fn() + Send + Sync>) -> Result<Box<dyn WatchGuard>, String> {
        let id = self.shared.next_listener.fetch_add(1, Ordering::Relaxed);
        let mut l = self
            .shared
            .listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        l.push((id, Arc::from(on_change)));
        Ok(Box::new(Guard {
            id,
            shared: Arc::downgrade(&self.shared),
        }))
    }
}

struct Guard {
    id: u64,
    shared: std::sync::Weak<Shared>,
}

impl fmt::Debug for Guard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WindowsPowerWatch({})", self.id)
    }
}

impl WatchGuard for Guard {}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.upgrade() {
            let mut l = shared.listeners.lock().unwrap_or_else(|e| e.into_inner());
            l.retain(|(id, _)| *id != self.id);
        }
    }
}

/// Physical core count from `GetLogicalProcessorInformationEx`.
pub fn machine_info() -> Option<MachineInfo> {
    let mut len = 0u32;
    // SAFETY: first call asks for the buffer size.
    unsafe {
        GetLogicalProcessorInformationEx(RelationProcessorCore, std::ptr::null_mut(), &mut len)
    };
    if len == 0 {
        return None;
    }
    let mut buf = vec![0u8; len as usize];
    // SAFETY: `buf` has the size Windows asked for.
    let ok = unsafe {
        GetLogicalProcessorInformationEx(
            RelationProcessorCore,
            buf.as_mut_ptr() as *mut SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
            &mut len,
        )
    };
    if ok == 0 {
        return None;
    }
    let mut cores = 0u16;
    let mut offset = 0usize;
    while offset + 8 <= len as usize {
        // Each record starts with Relationship (u32) and Size (u32).
        let size = u32::from_ne_bytes(buf[offset + 4..offset + 8].try_into().ok()?) as usize;
        if size == 0 {
            break;
        }
        cores = cores.saturating_add(1);
        offset += size;
    }
    let logical = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(u16::MAX as usize) as u16;
    (cores > 0).then_some(MachineInfo {
        physical_cores: cores,
        logical_cpus: logical.max(cores),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(ac: u8, flag: u8, percent: u8, saver: u8) -> SYSTEM_POWER_STATUS {
        SYSTEM_POWER_STATUS {
            ACLineStatus: ac,
            BatteryFlag: flag,
            BatteryLifePercent: percent,
            SystemStatusFlag: saver,
            BatteryLifeTime: 0,
            BatteryFullLifeTime: 0,
        }
    }

    #[test]
    fn maps_laptop_states() {
        let o = observation_from(&status(0, 1, 80, 0), EffectivePowerModeBalanced);
        assert_eq!(
            (o.source, o.battery_percent, o.battery_saver),
            (PowerSource::Battery, Some(80), false)
        );
        assert_eq!(o.os_mode, OsPowerMode::Balanced);

        let o = observation_from(&status(1, 8, 50, 0), EffectivePowerModeMaxPerformance);
        assert_eq!(
            (o.source, o.os_mode),
            (PowerSource::Ac, OsPowerMode::BestPerformance)
        );

        let o = observation_from(&status(0, 2, 15, 1), MODE_UNKNOWN);
        assert!(o.battery_saver);
        assert_eq!(o.os_mode, OsPowerMode::Unknown);
    }

    #[test]
    fn desktop_without_battery_is_ac() {
        let o = observation_from(&status(255, 128, 255, 0), MODE_UNKNOWN);
        assert_eq!((o.source, o.battery_percent), (PowerSource::Ac, None));
    }

    #[test]
    fn live_monitor_reports_something() {
        // Runs against the real machine: only checks that the calls succeed.
        let m = WindowsPowerMonitor::new().expect("register power notifications");
        let o = m.observe();
        assert_ne!(o.source, PowerSource::Unknown, "{o:?}");
        let guard = m.watch(Box::new(|| {})).unwrap();
        drop(guard);
        assert!(machine_info().is_some_and(|i| i.physical_cores >= 1));
    }
}
