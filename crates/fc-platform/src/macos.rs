//! macOS adapter.
//!
//! One thread runs a Core Foundation run loop with three sources and sleeps until one fires:
//!
//! - IOKit's power source notification (`IOPSNotificationCreateRunLoopSource`): adapter
//!   plugged or unplugged, battery level steps;
//! - a notify(3) file descriptor for `com.apple.system.thermalpressurelevel` (the OS thermal
//!   pressure level, its state) and `com.apple.system.lowpowermode` (Low Power Mode);
//! - a source the monitor signals to stop the thread.
//!
//! The thermal name and its levels are public API: `kOSThermalNotificationPressureLevelName`
//! in `<libkern/OSThermalNotification.h>` (Apple's Libc, `sys/OSThermalNotification.c`
//! defines it as `"com.apple.system.thermalpressurelevel"`). The Low Power Mode name is not:
//! Apple documents only `NSProcessInfoPowerStateDidChangeNotification`, and the name is
//! reported by others but absent from Apple's open source. So Low Power Mode itself is read
//! through `NSProcessInfo.isLowPowerModeEnabled` on every observation: if the name is wrong,
//! a toggle still shows with the next power source or thermal change, just not on its own.
//!
//! Everything is raw FFI to CoreFoundation, IOKit, libSystem and the Objective-C runtime; no
//! crates. Memory pressure is not reported yet (it needs a dispatch source). Battery energy
//! comes from the `AppleSmartBattery` registry entry, since the power source descriptions
//! only give percentages.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;

use fc_power::{BatteryReading, MachineInfo, PowerMonitor, PowerObservation, WatchGuard};

use crate::macos_map::{self, PowerSources, SmartBattery, SourceInfo};

type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFArrayRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFRunLoopRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CFFileDescriptorRef = *mut c_void;
type CFAllocatorRef = *const c_void;
type CFIndex = isize;
type CFTypeID = usize;
type CFOptionFlags = usize;
type Boolean = u8;
/// `io_object_t`, a Mach port name.
type IoObject = u32;

const UTF8: u32 = 0x0800_0100;
const SINT64: CFIndex = 4;
const FD_READ_CALLBACK: CFOptionFlags = 1;
/// "Forever" for `CFRunLoopRunInMode`; the loop only returns when stopped.
const FOREVER: f64 = 1.0e10;
/// `kCFRunLoopRunFinished`.
const RUN_FINISHED: i32 = 1;

/// Unverified; see the module docs.
const LOW_POWER_MODE: &CStr = c"com.apple.system.lowpowermode";
/// `kOSThermalNotificationPressureLevelName` (macOS 10.10+).
const THERMAL_PRESSURE: &CStr = c"com.apple.system.thermalpressurelevel";
const NOTIFY_REUSE: c_int = 1;
const NOTIFY_STATUS_OK: u32 = 0;
const F_GETFL: c_int = 3;
const F_SETFL: c_int = 4;
const O_NONBLOCK: c_int = 4;
/// Thermal level not known (no notification registration).
const LEVEL_UNKNOWN: u64 = u64::MAX;

#[repr(C)]
struct CFRunLoopSourceContext {
    version: CFIndex,
    info: *mut c_void,
    retain: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
    release: Option<unsafe extern "C" fn(*const c_void)>,
    copy_description: Option<unsafe extern "C" fn(*const c_void) -> CFStringRef>,
    equal: Option<unsafe extern "C" fn(*const c_void, *const c_void) -> Boolean>,
    hash: Option<unsafe extern "C" fn(*const c_void) -> usize>,
    schedule: Option<unsafe extern "C" fn(*mut c_void, CFRunLoopRef, CFStringRef)>,
    cancel: Option<unsafe extern "C" fn(*mut c_void, CFRunLoopRef, CFStringRef)>,
    perform: Option<unsafe extern "C" fn(*mut c_void)>,
}

#[repr(C)]
struct CFFileDescriptorContext {
    version: CFIndex,
    info: *mut c_void,
    retain: Option<unsafe extern "C" fn(*mut c_void) -> *mut c_void>,
    release: Option<unsafe extern "C" fn(*mut c_void)>,
    copy_description: Option<unsafe extern "C" fn(*mut c_void) -> CFStringRef>,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopDefaultMode: CFStringRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
    fn CFStringGetTypeID() -> CFTypeID;
    fn CFNumberGetTypeID() -> CFTypeID;
    fn CFBooleanGetTypeID() -> CFTypeID;
    fn CFStringCreateWithBytes(
        alloc: CFAllocatorRef,
        bytes: *const u8,
        len: CFIndex,
        encoding: u32,
        external: Boolean,
    ) -> CFStringRef;
    fn CFStringGetCString(
        s: CFStringRef,
        buf: *mut c_char,
        size: CFIndex,
        encoding: u32,
    ) -> Boolean;
    fn CFNumberGetValue(n: CFTypeRef, ty: CFIndex, out: *mut c_void) -> Boolean;
    fn CFBooleanGetValue(b: CFTypeRef) -> Boolean;
    fn CFArrayGetCount(a: CFArrayRef) -> CFIndex;
    fn CFArrayGetValueAtIndex(a: CFArrayRef, i: CFIndex) -> *const c_void;
    fn CFDictionaryGetValue(d: CFDictionaryRef, key: *const c_void) -> *const c_void;
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopRunInMode(mode: CFStringRef, seconds: f64, after_one: Boolean) -> i32;
    fn CFRunLoopStop(rl: CFRunLoopRef);
    fn CFRunLoopWakeUp(rl: CFRunLoopRef);
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopSourceCreate(
        alloc: CFAllocatorRef,
        order: CFIndex,
        context: *mut CFRunLoopSourceContext,
    ) -> CFRunLoopSourceRef;
    fn CFRunLoopSourceSignal(source: CFRunLoopSourceRef);
    fn CFRunLoopSourceInvalidate(source: CFRunLoopSourceRef);
    fn CFFileDescriptorCreate(
        alloc: CFAllocatorRef,
        fd: c_int,
        close_on_invalidate: Boolean,
        callout: unsafe extern "C" fn(CFFileDescriptorRef, CFOptionFlags, *mut c_void),
        context: *const CFFileDescriptorContext,
    ) -> CFFileDescriptorRef;
    fn CFFileDescriptorEnableCallBacks(f: CFFileDescriptorRef, flags: CFOptionFlags);
    fn CFFileDescriptorCreateRunLoopSource(
        alloc: CFAllocatorRef,
        f: CFFileDescriptorRef,
        order: CFIndex,
    ) -> CFRunLoopSourceRef;
    fn CFFileDescriptorInvalidate(f: CFFileDescriptorRef);
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPSCopyPowerSourcesInfo() -> CFTypeRef;
    fn IOPSCopyPowerSourcesList(blob: CFTypeRef) -> CFArrayRef;
    fn IOPSGetPowerSourceDescription(blob: CFTypeRef, ps: CFTypeRef) -> CFDictionaryRef;
    fn IOPSGetProvidingPowerSourceType(blob: CFTypeRef) -> CFStringRef;
    fn IOPSNotificationCreateRunLoopSource(
        callback: unsafe extern "C" fn(*mut c_void),
        context: *mut c_void,
    ) -> CFRunLoopSourceRef;
    fn IOServiceMatching(name: *const c_char) -> CFDictionaryRef;
    fn IOServiceGetMatchingService(main_port: u32, matching: CFDictionaryRef) -> IoObject;
    fn IORegistryEntryCreateCFProperties(
        entry: IoObject,
        properties: *mut CFDictionaryRef,
        alloc: CFAllocatorRef,
        options: u32,
    ) -> c_int;
    fn IOObjectRelease(object: IoObject) -> c_int;
}

// libSystem, linked by std.
unsafe extern "C" {
    fn notify_register_file_descriptor(
        name: *const c_char,
        notify_fd: *mut c_int,
        flags: c_int,
        out_token: *mut c_int,
    ) -> u32;
    fn notify_get_state(token: c_int, state: *mut u64) -> u32;
    fn notify_cancel(token: c_int) -> u32;
    fn read(fd: c_int, buf: *mut c_void, n: usize) -> isize;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn sysctlbyname(
        name: *const c_char,
        oldp: *mut c_void,
        oldlenp: *mut usize,
        newp: *mut c_void,
        newlen: usize,
    ) -> c_int;
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> *mut c_void;
    fn sel_registerName(name: *const c_char) -> *mut c_void;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

// NSProcessInfo lives in Foundation.
#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {}

/// A CF string for a dictionary key, released on drop.
struct Key(CFStringRef);

impl Key {
    fn new(s: &str) -> Option<Key> {
        // SAFETY: `s` is valid UTF-8 for its length.
        let k = unsafe {
            CFStringCreateWithBytes(std::ptr::null(), s.as_ptr(), s.len() as CFIndex, UTF8, 0)
        };
        (!k.is_null()).then_some(Key(k))
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: created above, released once.
        unsafe { CFRelease(self.0) };
    }
}

/// A value of `dict`, not owned (the Get rule).
///
/// # Safety
/// `dict` is a valid CFDictionary.
unsafe fn value(dict: CFDictionaryRef, key: &str) -> Option<CFTypeRef> {
    let key = Key::new(key)?;
    // SAFETY: valid dictionary and key.
    let v = unsafe { CFDictionaryGetValue(dict, key.0) };
    (!v.is_null()).then_some(v)
}

/// # Safety
/// `s` is null or a valid CF object.
unsafe fn cf_string(s: CFTypeRef) -> Option<String> {
    // SAFETY: type-checked before use as a string.
    unsafe {
        if s.is_null() || CFGetTypeID(s) != CFStringGetTypeID() {
            return None;
        }
        let mut buf = [0 as c_char; 256];
        if CFStringGetCString(s, buf.as_mut_ptr(), buf.len() as CFIndex, UTF8) == 0 {
            return None;
        }
        Some(CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
    }
}

/// # Safety
/// `dict` is a valid CFDictionary.
unsafe fn dict_string(dict: CFDictionaryRef, key: &str) -> Option<String> {
    // SAFETY: as documented.
    unsafe { cf_string(value(dict, key)?) }
}

/// # Safety
/// `dict` is a valid CFDictionary.
unsafe fn dict_i64(dict: CFDictionaryRef, key: &str) -> Option<i64> {
    // SAFETY: type-checked before reading the number.
    unsafe {
        let v = value(dict, key)?;
        if CFGetTypeID(v) != CFNumberGetTypeID() {
            return None;
        }
        let mut out = 0i64;
        (CFNumberGetValue(v, SINT64, &mut out as *mut i64 as *mut c_void) != 0).then_some(out)
    }
}

/// # Safety
/// `dict` is a valid CFDictionary.
unsafe fn dict_bool(dict: CFDictionaryRef, key: &str) -> Option<bool> {
    // SAFETY: type-checked before reading the boolean.
    unsafe {
        let v = value(dict, key)?;
        (CFGetTypeID(v) == CFBooleanGetTypeID()).then(|| CFBooleanGetValue(v) != 0)
    }
}

fn power_sources() -> PowerSources {
    // SAFETY: Copy-rule objects are released; Get-rule ones are only borrowed meanwhile.
    unsafe {
        let blob = IOPSCopyPowerSourcesInfo();
        if blob.is_null() {
            return PowerSources::default();
        }
        let providing = cf_string(IOPSGetProvidingPowerSourceType(blob));
        let mut sources = Vec::new();
        let list = IOPSCopyPowerSourcesList(blob);
        if !list.is_null() {
            for i in 0..CFArrayGetCount(list) {
                let desc = IOPSGetPowerSourceDescription(blob, CFArrayGetValueAtIndex(list, i));
                if desc.is_null() {
                    continue;
                }
                sources.push(SourceInfo {
                    kind: dict_string(desc, "Type"),
                    present: dict_bool(desc, "Is Present"),
                    current_capacity: dict_i64(desc, "Current Capacity"),
                    max_capacity: dict_i64(desc, "Max Capacity"),
                });
            }
            CFRelease(list);
        }
        CFRelease(blob);
        PowerSources { providing, sources }
    }
}

/// Remaining energy and rate from the `AppleSmartBattery` registry entry.
pub fn battery() -> Option<BatteryReading> {
    // SAFETY: the matching dictionary is consumed by the lookup; the service and the
    // properties are released.
    unsafe {
        let matching = IOServiceMatching(c"AppleSmartBattery".as_ptr());
        if matching.is_null() {
            return None;
        }
        let service = IOServiceGetMatchingService(0, matching);
        if service == 0 {
            return None;
        }
        let mut props: CFDictionaryRef = std::ptr::null();
        let kr = IORegistryEntryCreateCFProperties(service, &mut props, std::ptr::null(), 0);
        IOObjectRelease(service);
        if kr != 0 || props.is_null() {
            return None;
        }
        let b = SmartBattery {
            raw_current_capacity_mah: dict_i64(props, "AppleRawCurrentCapacity"),
            voltage_mv: dict_i64(props, "Voltage"),
            amperage_ma: dict_i64(props, "Amperage"),
            external_connected: dict_bool(props, "ExternalConnected"),
        };
        CFRelease(props);
        macos_map::battery_reading(&b)
    }
}

/// `NSProcessInfo.processInfo.isLowPowerModeEnabled`; false before macOS 12.
fn low_power_mode() -> bool {
    type SendId = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
    type SendBool = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i8;
    type SendSelBool = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> i8;
    // SAFETY: `objc_msgSend` is called through the exact prototype of each method; the
    // autorelease pool covers any temporary objects.
    unsafe {
        let msg_send = objc_msgSend as unsafe extern "C" fn();
        let send_id: SendId = std::mem::transmute(msg_send);
        let send_bool: SendBool = std::mem::transmute(msg_send);
        let send_sel_bool: SendSelBool = std::mem::transmute(msg_send);
        let pool = objc_autoreleasePoolPush();
        let mut enabled = false;
        let class = objc_getClass(c"NSProcessInfo".as_ptr());
        if !class.is_null() {
            let info = send_id(class, sel_registerName(c"processInfo".as_ptr()));
            let query = sel_registerName(c"isLowPowerModeEnabled".as_ptr());
            let responds = sel_registerName(c"respondsToSelector:".as_ptr());
            if !info.is_null() && send_sel_bool(info, responds, query) != 0 {
                enabled = send_bool(info, query) != 0;
            }
        }
        objc_autoreleasePoolPop(pool);
        enabled
    }
}

fn sysctl_u32(name: &CStr) -> Option<u32> {
    let mut v: i32 = 0;
    let mut len = std::mem::size_of::<i32>();
    // SAFETY: `v` and `len` describe a valid 4-byte buffer.
    let r = unsafe {
        sysctlbyname(
            name.as_ptr(),
            &mut v as *mut i32 as *mut c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (r == 0 && v > 0).then_some(v as u32)
}

/// Physical cores and logical CPUs from `sysctl`.
pub fn machine_info() -> Option<MachineInfo> {
    let clamp = |n: u32| n.min(u16::MAX as u32) as u16;
    let physical = clamp(sysctl_u32(c"hw.physicalcpu")?);
    let logical = sysctl_u32(c"hw.logicalcpu").map_or(physical, clamp);
    Some(MachineInfo {
        physical_cores: physical,
        logical_cpus: logical.max(physical),
    })
}

type Listener = Arc<dyn Fn() + Send + Sync>;

struct Shared {
    listeners: Mutex<Vec<(u64, Listener)>>,
    next_listener: AtomicU64,
    /// Low Power Mode when last read, to tell whether a notification changed anything.
    low_power: AtomicBool,
    /// `OSThermalPressureLevel`, or `LEVEL_UNKNOWN`.
    thermal_level: AtomicU64,
    stopping: AtomicBool,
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
            // Runs inside a run-loop callback: unwinding into C would abort.
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f())).is_err() {
                eprintln!("framecut: a power change listener panicked");
            }
        }
    }

    /// Re-reads low power mode and the thermal level. Returns whether either changed.
    fn refresh(&self, thermal_token: Option<c_int>) -> bool {
        let low = low_power_mode();
        let mut changed = self.low_power.swap(low, Ordering::SeqCst) != low;
        if let Some(token) = thermal_token {
            let mut level = 0u64;
            // SAFETY: `token` is a live registration.
            if unsafe { notify_get_state(token, &mut level) } == NOTIFY_STATUS_OK {
                changed |= self.thermal_level.swap(level, Ordering::SeqCst) != level;
            }
        }
        changed
    }
}

/// What the notify descriptor's callback needs. Lives on the run-loop thread's stack while
/// the loop runs.
struct NotifyContext {
    shared: *const Shared,
    fd: c_int,
    thermal_token: Option<c_int>,
}

unsafe extern "C" fn on_power_sources(info: *mut c_void) {
    // SAFETY: `info` is the run-loop thread's `Shared`, alive while the loop runs.
    let shared = unsafe { &*(info as *const Shared) };
    shared.notify();
}

unsafe extern "C" fn on_notify(f: CFFileDescriptorRef, _flags: CFOptionFlags, info: *mut c_void) {
    // SAFETY: `info` is the thread's `NotifyContext`; `f` is the descriptor it was set up on.
    unsafe {
        let ctx = &*(info as *const NotifyContext);
        let mut buf = [0u8; 64];
        // Each notification writes its token; the descriptor is non-blocking.
        while read(ctx.fd, buf.as_mut_ptr() as *mut c_void, buf.len()) > 0 {}
        // File descriptor callbacks are one-shot.
        CFFileDescriptorEnableCallBacks(f, FD_READ_CALLBACK);
        let shared = &*ctx.shared;
        if shared.refresh(ctx.thermal_token) {
            shared.notify();
        }
    }
}

unsafe extern "C" fn on_stop(info: *mut c_void) {
    // SAFETY: as in `on_power_sources`; runs on the run-loop thread.
    unsafe {
        let shared = &*(info as *const Shared);
        shared.stopping.store(true, Ordering::SeqCst);
        CFRunLoopStop(CFRunLoopGetCurrent());
    }
}

/// The run loop and its stop source, retained for the monitor.
struct RunLoop {
    run_loop: CFRunLoopRef,
    stop: CFRunLoopSourceRef,
}

// SAFETY: only used to signal, wake and release, which Core Foundation allows from any thread.
unsafe impl Send for RunLoop {}
unsafe impl Sync for RunLoop {}

fn run(shared: Arc<Shared>, ready: mpsc::Sender<Result<RunLoop, String>>) {
    let info = Arc::as_ptr(&shared) as *mut c_void;
    // SAFETY: every source's context outlives the loop: `shared` and `notify` live until this
    // function returns, after the sources are invalidated.
    unsafe {
        let rl = CFRunLoopGetCurrent();
        let mode = kCFRunLoopDefaultMode;
        let power = IOPSNotificationCreateRunLoopSource(on_power_sources, info);
        if power.is_null() {
            let _ = ready.send(Err("IOPSNotificationCreateRunLoopSource failed".into()));
            return;
        }
        CFRunLoopAddSource(rl, power, mode);

        let mut fd: c_int = -1;
        let mut tokens = Vec::new();
        let mut thermal_token = None;
        for name in [LOW_POWER_MODE, THERMAL_PRESSURE] {
            let mut token = 0;
            let flags = if fd >= 0 { NOTIFY_REUSE } else { 0 };
            if notify_register_file_descriptor(name.as_ptr(), &mut fd, flags, &mut token)
                == NOTIFY_STATUS_OK
            {
                tokens.push(token);
                if name == THERMAL_PRESSURE {
                    thermal_token = Some(token);
                }
            }
        }
        shared.refresh(thermal_token);
        let notify = NotifyContext {
            shared: Arc::as_ptr(&shared),
            fd,
            thermal_token,
        };
        let (mut fd_ref, mut fd_source) = (std::ptr::null_mut(), std::ptr::null_mut());
        // `on_notify` drains the descriptor until it would block, so it must not block: a
        // blocking read would hang this thread and the monitor's `Drop` with it.
        let flags = if fd >= 0 { fcntl(fd, F_GETFL) } else { -1 };
        if flags >= 0 && fcntl(fd, F_SETFL, flags | O_NONBLOCK) == 0 {
            let context = CFFileDescriptorContext {
                version: 0,
                info: &notify as *const NotifyContext as *mut c_void,
                retain: None,
                release: None,
                copy_description: None,
            };
            // notify_cancel closes the descriptor, so CF must not.
            fd_ref = CFFileDescriptorCreate(std::ptr::null(), fd, 0, on_notify, &context);
            if !fd_ref.is_null() {
                CFFileDescriptorEnableCallBacks(fd_ref, FD_READ_CALLBACK);
                fd_source = CFFileDescriptorCreateRunLoopSource(std::ptr::null(), fd_ref, 0);
                if !fd_source.is_null() {
                    CFRunLoopAddSource(rl, fd_source, mode);
                }
            }
        }

        let mut stop_context = CFRunLoopSourceContext {
            version: 0,
            info,
            retain: None,
            release: None,
            copy_description: None,
            equal: None,
            hash: None,
            schedule: None,
            cancel: None,
            perform: Some(on_stop),
        };
        let stop = CFRunLoopSourceCreate(std::ptr::null(), 0, &mut stop_context);
        if stop.is_null() {
            let _ = ready.send(Err("CFRunLoopSourceCreate failed".into()));
        } else {
            CFRunLoopAddSource(rl, stop, mode);
            CFRetain(rl as CFTypeRef);
            CFRetain(stop as CFTypeRef);
            if ready.send(Ok(RunLoop { run_loop: rl, stop })).is_ok() {
                // A stop signaled before the loop runs stays pending, so none is lost.
                while !shared.stopping.load(Ordering::SeqCst) {
                    // "Finished" means no source is left; never spin on it.
                    if CFRunLoopRunInMode(mode, FOREVER, 0) == RUN_FINISHED {
                        break;
                    }
                }
            } else {
                // The monitor is gone: release the references meant for it.
                CFRelease(stop as CFTypeRef);
                CFRelease(rl as CFTypeRef);
            }
            CFRunLoopSourceInvalidate(stop);
            CFRelease(stop as CFTypeRef);
        }

        CFRunLoopSourceInvalidate(power);
        CFRelease(power as CFTypeRef);
        if !fd_source.is_null() {
            CFRunLoopSourceInvalidate(fd_source);
            CFRelease(fd_source as CFTypeRef);
        }
        if !fd_ref.is_null() {
            CFFileDescriptorInvalidate(fd_ref);
            CFRelease(fd_ref as CFTypeRef);
        }
        for token in tokens {
            notify_cancel(token);
        }
    }
}

/// Power source, Low Power Mode and thermal pressure, with change callbacks from a run-loop
/// thread. Nothing polls.
pub struct MacPowerMonitor {
    shared: Arc<Shared>,
    run_loop: Option<RunLoop>,
    thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for MacPowerMonitor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacPowerMonitor")
            .field("low_power", &self.shared.low_power.load(Ordering::Relaxed))
            .field(
                "thermal_level",
                &self.shared.thermal_level.load(Ordering::Relaxed),
            )
            .finish()
    }
}

impl MacPowerMonitor {
    pub fn new() -> Result<MacPowerMonitor, String> {
        let shared = Arc::new(Shared {
            listeners: Mutex::new(Vec::new()),
            next_listener: AtomicU64::new(1),
            low_power: AtomicBool::new(false),
            thermal_level: AtomicU64::new(LEVEL_UNKNOWN),
            stopping: AtomicBool::new(false),
        });
        let (tx, rx) = mpsc::channel();
        let s = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("framecut-power".into())
            .spawn(move || run(s, tx))
            .map_err(|e| e.to_string())?;
        match rx.recv() {
            Ok(Ok(run_loop)) => Ok(MacPowerMonitor {
                shared,
                run_loop: Some(run_loop),
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err("the power thread exited".into())
            }
        }
    }
}

impl Drop for MacPowerMonitor {
    fn drop(&mut self) {
        if let Some(rl) = self.run_loop.take() {
            // SAFETY: references retained for this monitor, released once.
            unsafe {
                CFRunLoopSourceSignal(rl.stop);
                CFRunLoopWakeUp(rl.run_loop);
                CFRelease(rl.stop as CFTypeRef);
                CFRelease(rl.run_loop as CFTypeRef);
            }
        }
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != std::thread::current().id()
        {
            let _ = thread.join();
        }
        let listeners = std::mem::take(&mut *self.shared.listeners());
        drop(listeners);
    }
}

impl PowerMonitor for MacPowerMonitor {
    fn observe(&self) -> PowerObservation {
        let level = self.shared.thermal_level.load(Ordering::SeqCst);
        macos_map::observation(
            &power_sources(),
            // Read now rather than cached: see the module docs.
            low_power_mode(),
            (level != LEVEL_UNKNOWN).then_some(level),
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

    fn battery(&self) -> Option<BatteryReading> {
        battery()
    }
}

struct Guard {
    id: u64,
    shared: std::sync::Weak<Shared>,
}

impl fmt::Debug for Guard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MacPowerWatch({})", self.id)
    }
}

impl WatchGuard for Guard {}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.upgrade() {
            let removed = {
                let mut l = shared.listeners();
                l.iter()
                    .position(|(id, _)| *id == self.id)
                    .map(|i| l.remove(i))
            };
            drop(removed);
        }
    }
}
