//! Windows adapter.
//!
//! Power source, battery saver, the effective power mode, sleep and resume come from OS
//! callbacks; memory pressure from the memory resource notifications (`windows_memory`).
//! Nothing polls.
//!
//! Thermal pressure is always [`Pressure::None`]: Windows offers no thermal notification to
//! a normal user process. Checked on Windows 11 (build 26300) with a Ryzen 7840U:
//!
//! - The ACPI thermal zone device opens without administrator rights, but it answers
//!   `IOCTL_THERMAL_QUERY_INFORMATION` and `IOCTL_THERMAL_READ_TEMPERATURE` from user mode
//!   with success and no data (apparently only kernel-mode requests are served).
//! - No power setting or effective power mode reports throttling; `GUID_SYSTEM_COOLING_POLICY`
//!   is the active/passive preference, not a state.
//! - The "Thermal Zone Information" performance counters (`% Passive Limit`,
//!   `Throttle Reasons`) and `CallNtPowerInformation(ProcessorInformation)` frequency limits
//!   can only be sampled. WMI thermal events poll internally (`WITHIN`), and
//!   `MSAcpi_ThermalZoneTemperature` and kernel thermal ETW events need administrator rights.
//! - Even sampled, they say little here: the zone's passive limit read 100% at 69 °C under
//!   build load. AMD laptops limit power in firmware (STAPM, skin temperature), which
//!   Windows doesn't report as passive cooling.

use std::ffi::c_void;
use std::fmt;
use std::sync::atomic::{AtomicI32, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use fc_power::{
    MachineInfo, OsPowerMode, PowerMonitor, PowerObservation, PowerSource, Pressure, SleepEvent,
    WatchGuard,
};
use windows_sys::Win32::System::Power::{
    DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, EFFECTIVE_POWER_MODE, EFFECTIVE_POWER_MODE_V2,
    EffectivePowerModeBalanced, EffectivePowerModeBatterySaver, EffectivePowerModeBetterBattery,
    EffectivePowerModeGameMode, EffectivePowerModeHighPerformance,
    EffectivePowerModeMaxPerformance, GetSystemPowerStatus,
    PowerRegisterForEffectivePowerModeNotifications, PowerRegisterSuspendResumeNotification,
    PowerSettingRegisterNotification, PowerSettingUnregisterNotification,
    PowerUnregisterFromEffectivePowerModeNotifications, PowerUnregisterSuspendResumeNotification,
    SYSTEM_POWER_STATUS,
};
use windows_sys::Win32::System::SystemInformation::{
    GetLogicalProcessorInformationEx, RelationProcessorCore,
    SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
};
use windows_sys::Win32::System::SystemServices::{
    GUID_ACDC_POWER_SOURCE, GUID_POWER_SAVING_STATUS,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND,
};
use windows_sys::core::GUID;

use crate::windows_memory::MemoryWatch;

const MODE_UNKNOWN: i32 = -1;

fn pressure_to_u8(p: Pressure) -> u8 {
    match p {
        Pressure::None => 0,
        Pressure::Moderate => 1,
        Pressure::Severe => 2,
    }
}

fn pressure_from_u8(v: u8) -> Pressure {
    match v {
        0 => Pressure::None,
        1 => Pressure::Moderate,
        _ => Pressure::Severe,
    }
}

type Listener = Arc<dyn Fn() + Send + Sync>;
type SleepListener = Arc<dyn Fn(SleepEvent) + Send + Sync>;

/// How long `new` waits for Windows to report the effective power mode it promises to send
/// right after registering, so the first `observe` already includes it.
const FIRST_MODE_WAIT: Duration = Duration::from_millis(100);

/// State shared with OS callbacks. The callbacks hold a reference of their own that is never
/// released (see `Drop for WindowsPowerMonitor`), so it outlives every registration.
struct Shared {
    effective_mode: AtomicI32,
    /// Memory pressure as `pressure_to_u8` encodes it, from the memory watch.
    memory: AtomicU8,
    /// Set once the first effective power mode arrived.
    mode_known: (Mutex<bool>, Condvar),
    listeners: Mutex<Vec<(u64, Listener)>>,
    sleep_listeners: Mutex<Vec<(u64, SleepListener)>>,
    /// One series of ids for both lists.
    next_listener: AtomicU64,
}

/// Calls a listener inside a Windows callback, where a panic unwinding out would abort the
/// app.
fn call(listener: impl FnOnce()) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(listener)).is_err() {
        log::error!("a power change listener panicked");
    }
}

impl Shared {
    fn listeners(&self) -> std::sync::MutexGuard<'_, Vec<(u64, Listener)>> {
        self.listeners.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn notify(&self) {
        let listeners: Vec<Listener> = self
            .listeners()
            .iter()
            .map(|(_, f)| Arc::clone(f))
            .collect();
        for f in listeners {
            call(|| f());
        }
    }

    fn sleep_listeners(&self) -> std::sync::MutexGuard<'_, Vec<(u64, SleepListener)>> {
        self.sleep_listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn notify_sleep(&self, event: SleepEvent) {
        let listeners: Vec<SleepListener> = self
            .sleep_listeners()
            .iter()
            .map(|(_, f)| Arc::clone(f))
            .collect();
        for f in listeners {
            call(|| f(event));
        }
    }
}

/// Reads power state through `GetSystemPowerStatus` and listens for changes with
/// power-setting, effective-power-mode and suspend and resume callbacks, plus memory pressure
/// from one thread that sleeps on the OS memory resource notifications. Nothing polls. Thermal
/// pressure is not reported: see the module docs.
pub struct WindowsPowerMonitor {
    shared: Arc<Shared>,
    // Boxed so the address handed to Windows stays valid.
    _subscribe: Box<DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS>,
    _subscribe_sleep: Box<DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS>,
    setting_handles: Vec<*mut c_void>,
    sleep_handle: *mut c_void,
    mode_handle: *mut c_void,
    memory_watch: Option<MemoryWatch>,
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
    // SAFETY: `context` comes from `Arc::into_raw` and is never released.
    let shared = unsafe { &*(context as *const Shared) };
    shared.notify();
    0
}

unsafe extern "system" fn on_suspend_resume(
    context: *const c_void,
    kind: u32,
    _setting: *const c_void,
) -> u32 {
    // SAFETY: as above.
    let shared = unsafe { &*(context as *const Shared) };
    match kind {
        PBT_APMSUSPEND => shared.notify_sleep(SleepEvent::Suspending),
        // Sent on every resume; `PBT_APMRESUMESUSPEND` follows only when a person woke it.
        PBT_APMRESUMEAUTOMATIC => {
            // The charger may have come or gone meanwhile.
            shared.notify();
            shared.notify_sleep(SleepEvent::Resumed);
        }
        _ => {}
    }
    0
}

unsafe extern "system" fn on_effective_mode(mode: EFFECTIVE_POWER_MODE, context: *const c_void) {
    // SAFETY: as above.
    let shared = unsafe { &*(context as *const Shared) };
    let old = shared.effective_mode.swap(mode, Ordering::SeqCst);
    if old == MODE_UNKNOWN {
        let (known, arrived) = &shared.mode_known;
        *known.lock().unwrap_or_else(|e| e.into_inner()) = true;
        arrived.notify_all();
    }
    if old != mode {
        shared.notify();
    }
}

impl WindowsPowerMonitor {
    pub fn new() -> Result<WindowsPowerMonitor, String> {
        let shared = Arc::new(Shared {
            effective_mode: AtomicI32::new(MODE_UNKNOWN),
            memory: AtomicU8::new(pressure_to_u8(Pressure::None)),
            mode_known: (Mutex::new(false), Condvar::new()),
            listeners: Mutex::new(Vec::new()),
            sleep_listeners: Mutex::new(Vec::new()),
            next_listener: AtomicU64::new(1),
        });
        // The callbacks' own reference, deliberately leaked: see `Drop`.
        let context = Arc::into_raw(Arc::clone(&shared)) as *mut c_void;
        let subscribe = Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(on_power_setting),
            Context: context,
        });
        let subscribe_sleep = Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(on_suspend_resume),
            Context: context,
        });
        let mut monitor = WindowsPowerMonitor {
            shared,
            _subscribe: subscribe,
            _subscribe_sleep: subscribe_sleep,
            setting_handles: Vec::new(),
            sleep_handle: std::ptr::null_mut(),
            mode_handle: std::ptr::null_mut(),
            memory_watch: None,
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
        let recipient =
            &*monitor._subscribe_sleep as *const DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS as *mut c_void;
        // SAFETY: as for the power settings above.
        let err = unsafe {
            PowerRegisterSuspendResumeNotification(DEVICE_NOTIFY_CALLBACK, recipient, &mut handle)
        };
        // Everything else works without it.
        if err == 0 {
            monitor.sleep_handle = handle;
        } else {
            log::warn!("sleep and resume won't be noticed (error {err})");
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
            // Windows reports the current mode right after registering, possibly from
            // another thread. Wait for it (briefly) so the first observation includes it;
            // callers usually observe once before they watch.
            let (known, arrived) = &monitor.shared.mode_known;
            let known = known.lock().unwrap_or_else(|e| e.into_inner());
            let _ = arrived
                .wait_timeout_while(known, FIRST_MODE_WAIT, |known| !*known)
                .unwrap_or_else(|e| e.into_inner());
        }
        // The watch stores the current memory pressure before it returns, then reports changes
        // from its own thread.
        let shared = Arc::clone(&monitor.shared);
        monitor.memory_watch = MemoryWatch::start(move |p| {
            let p = pressure_to_u8(p);
            if shared.memory.swap(p, Ordering::SeqCst) != p {
                shared.notify();
            }
        });
        Ok(monitor)
    }
}

impl Drop for WindowsPowerMonitor {
    fn drop(&mut self) {
        for h in self.setting_handles.drain(..) {
            // SAFETY: `h` came from a successful registration and is unregistered once.
            unsafe { PowerSettingUnregisterNotification(h as isize) };
        }
        if !self.sleep_handle.is_null() {
            // SAFETY: as above.
            unsafe { PowerUnregisterSuspendResumeNotification(self.sleep_handle as isize) };
        }
        if !self.mode_handle.is_null() {
            // SAFETY: as above. Waits for running effective-mode callbacks.
            unsafe { PowerUnregisterFromEffectivePowerModeNotifications(self.mode_handle) };
        }
        // Stops and joins the memory thread (unless this runs on it).
        self.memory_watch = None;
        // Windows doesn't document that a power-setting callback already running has
        // finished when unregistering returns, so the callbacks' reference to `Shared` is
        // never released: a few bytes per monitor, and one monitor per process. Dropping the
        // listeners releases what they captured (outside the lock, which their drop may take
        // again); a late callback finds none.
        let listeners = std::mem::take(&mut *self.shared.listeners());
        drop(listeners);
        let listeners = std::mem::take(&mut *self.shared.sleep_listeners());
        drop(listeners);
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
fn observation_from(
    status: &SYSTEM_POWER_STATUS,
    effective_mode: i32,
    memory: Pressure,
) -> PowerObservation {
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
        // See the module docs.
        thermal: Pressure::None,
        memory,
    }
}

impl PowerMonitor for WindowsPowerMonitor {
    fn battery(&self) -> Option<fc_power::BatteryReading> {
        crate::windows_battery::read()
    }

    fn observe(&self) -> PowerObservation {
        let memory = pressure_from_u8(self.shared.memory.load(Ordering::SeqCst));
        // SAFETY: plain out-parameter call.
        let mut status: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetSystemPowerStatus(&mut status) };
        if ok == 0 {
            return PowerObservation {
                source: PowerSource::Unknown,
                memory,
                ..PowerObservation::DESKTOP
            };
        }
        observation_from(
            &status,
            self.shared.effective_mode.load(Ordering::SeqCst),
            memory,
        )
    }

    fn watch(&self, on_change: Box<dyn Fn() + Send + Sync>) -> Result<Box<dyn WatchGuard>, String> {
        let id = self.shared.next_listener.fetch_add(1, Ordering::Relaxed);
        self.shared.listeners().push((id, Arc::from(on_change)));
        Ok(Box::new(Guard {
            id,
            shared: Arc::downgrade(&self.shared),
        }))
    }

    fn watch_sleep(
        &self,
        on_event: Box<dyn Fn(SleepEvent) + Send + Sync>,
    ) -> Option<Box<dyn WatchGuard>> {
        if self.sleep_handle.is_null() {
            return None;
        }
        let id = self.shared.next_listener.fetch_add(1, Ordering::Relaxed);
        self.shared
            .sleep_listeners()
            .push((id, Arc::from(on_event)));
        Some(Box::new(Guard {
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
            fn remove<T>(list: &mut Vec<(u64, T)>, id: u64) -> Option<(u64, T)> {
                let i = list.iter().position(|(other, _)| *other == id)?;
                Some(list.remove(i))
            }
            let removed = remove(&mut shared.listeners(), self.id);
            let removed_sleep = remove(&mut shared.sleep_listeners(), self.id);
            // Dropped outside the locks: the listener may hold the last reference to the
            // monitor, whose `Drop` takes them again.
            drop((removed, removed_sleep));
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
        let o = observation_from(
            &status(0, 1, 80, 0),
            EffectivePowerModeBalanced,
            Pressure::None,
        );
        assert_eq!(
            (o.source, o.battery_percent, o.battery_saver),
            (PowerSource::Battery, Some(80), false)
        );
        assert_eq!(o.os_mode, OsPowerMode::Balanced);

        let o = observation_from(
            &status(1, 8, 50, 0),
            EffectivePowerModeMaxPerformance,
            Pressure::None,
        );
        assert_eq!(
            (o.source, o.os_mode),
            (PowerSource::Ac, OsPowerMode::BestPerformance)
        );

        let o = observation_from(&status(0, 2, 15, 1), MODE_UNKNOWN, Pressure::None);
        assert!(o.battery_saver);
        assert_eq!(o.os_mode, OsPowerMode::Unknown);
    }

    #[test]
    fn memory_pressure_passes_through() {
        let o = observation_from(&status(1, 8, 50, 0), MODE_UNKNOWN, Pressure::Severe);
        assert_eq!((o.memory, o.thermal), (Pressure::Severe, Pressure::None));
        for p in [Pressure::None, Pressure::Moderate, Pressure::Severe] {
            assert_eq!(pressure_from_u8(pressure_to_u8(p)), p);
        }
    }

    #[test]
    fn desktop_without_battery_is_ac() {
        let o = observation_from(&status(255, 128, 255, 0), MODE_UNKNOWN, Pressure::None);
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
        assert!(m.memory_watch.is_some(), "memory resource notifications");
        assert!(machine_info().is_some_and(|i| i.physical_cores >= 1));
    }

    #[test]
    fn first_observation_includes_the_effective_mode() {
        let m = WindowsPowerMonitor::new().expect("register power notifications");
        if m.mode_handle.is_null() {
            eprintln!("skipping: no effective power mode notifications on this Windows build");
            return;
        }
        assert_ne!(m.shared.effective_mode.load(Ordering::SeqCst), MODE_UNKNOWN);
    }

    #[test]
    fn a_listener_owning_the_monitor_can_be_dropped() {
        // The app's watch closure owns the monitor: dropping the guard drops the listener,
        // which drops the monitor, whose `Drop` takes the listener lock again.
        let m: Arc<dyn PowerMonitor> = Arc::new(WindowsPowerMonitor::new().unwrap());
        let owner = Arc::clone(&m);
        let guard = m
            .watch(Box::new(move || {
                let _ = owner.observe();
            }))
            .unwrap();
        drop(m);
        drop(guard);
    }

    #[test]
    fn a_panicking_listener_does_not_unwind_into_windows() {
        let m = WindowsPowerMonitor::new().unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let c = Arc::clone(&calls);
        let _panics = m.watch(Box::new(|| panic!("listener bug"))).unwrap();
        let _counts = m
            .watch(Box::new(move || {
                c.fetch_add(1, Ordering::SeqCst);
            }))
            .unwrap();
        m.shared.notify();
        assert!(calls.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn sleep_and_resume_reach_their_listeners() {
        let m = WindowsPowerMonitor::new().unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let e = Arc::clone(&events);
        let guard = m
            .watch_sleep(Box::new(move |event| e.lock().unwrap().push(event)))
            .expect("suspend and resume notifications");
        let rereads = Arc::new(AtomicU64::new(0));
        let r = Arc::clone(&rereads);
        let _watch = m
            .watch(Box::new(move || {
                r.fetch_add(1, Ordering::SeqCst);
            }))
            .unwrap();
        let send = |kind| {
            let context = Arc::as_ptr(&m.shared) as *const c_void;
            // SAFETY: called as Windows does, with the monitor's shared state.
            unsafe { on_suspend_resume(context, kind, std::ptr::null()) };
        };
        send(PBT_APMSUSPEND);
        let before = rereads.load(Ordering::SeqCst);
        send(PBT_APMRESUMEAUTOMATIC);
        assert_eq!(
            *events.lock().unwrap(),
            [SleepEvent::Suspending, SleepEvent::Resumed]
        );
        // The charger may have changed while nobody listened.
        assert!(rereads.load(Ordering::SeqCst) > before);
        drop(guard);
        send(PBT_APMSUSPEND);
        assert_eq!(events.lock().unwrap().len(), 2);
    }
}
