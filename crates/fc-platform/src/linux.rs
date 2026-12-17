//! Linux adapter.
//!
//! Power state comes from `/sys/class/power_supply` and, where the machine has one, the ACPI
//! platform profile (`/sys/firmware/acpi/platform_profile`, which power-profiles-daemon sets).
//! One thread sleeps in `poll` without a timeout on:
//!
//! - a netlink socket for kernel uevents (`NETLINK_KOBJECT_UEVENT`), which the kernel sends
//!   whenever a power supply changes (plugging in, battery status and level steps);
//! - the platform profile file, which the kernel marks with `sysfs_notify` on change;
//! - a socket that closes when the monitor is dropped.
//!
//! power-profiles-daemon without a platform profile (it then only sets CPU energy
//! preferences) is only visible over D-Bus, which this adapter doesn't use: the mode is
//! then unknown. Thermal and memory pressure are not reported yet (memory could come from
//! PSI triggers on `/proc/pressure/memory`).

use std::ffi::{c_int, c_short, c_ulong, c_void};
use std::fmt;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use fc_power::{BatteryReading, MachineInfo, PowerMonitor, PowerObservation, WatchGuard};

use crate::energy::{EnergyChannel, EnergySource};
use crate::linux_sysfs::{self, Supply};

const POWER_SUPPLY: &str = "/sys/class/power_supply";
const PLATFORM_PROFILE: &str = "/sys/firmware/acpi/platform_profile";
const POWERCAP: &str = "/sys/class/powercap";
const CPU: &str = "/sys/devices/system/cpu";

const AF_NETLINK: c_int = 16;
const SOCK_DGRAM: c_int = 2;
const SOCK_CLOEXEC: c_int = 0o2000000;
const NETLINK_KOBJECT_UEVENT: c_int = 15;
/// The kernel's uevent multicast group (udev's rebroadcasts use group 2).
const KERNEL_GROUP: u32 = 1;
const MSG_DONTWAIT: c_int = 0x40;
const POLLIN: c_short = 0x1;
const POLLPRI: c_short = 0x2;
const POLLERR: c_short = 0x8;
const POLLHUP: c_short = 0x10;
const POLLNVAL: c_short = 0x20;
const EINTR: i32 = 4;
const EAGAIN: i32 = 11;
const ENOBUFS: i32 = 105;

#[repr(C)]
struct SockaddrNl {
    nl_family: u16,
    nl_pad: u16,
    nl_pid: u32,
    nl_groups: u32,
}

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}

unsafe extern "C" {
    fn socket(domain: c_int, ty: c_int, protocol: c_int) -> c_int;
    fn bind(fd: c_int, addr: *const SockaddrNl, len: u32) -> c_int;
    fn recv(fd: c_int, buf: *mut c_void, len: usize, flags: c_int) -> isize;
    fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn read_attr(dir: &Path, name: &str) -> Option<String> {
    fs::read_to_string(dir.join(name)).ok()
}

fn supplies() -> Vec<Supply> {
    let Ok(entries) = fs::read_dir(POWER_SUPPLY) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| {
            let dir = e.path();
            Supply::read(|name| read_attr(&dir, name))
        })
        .collect()
}

fn platform_profile() -> Option<String> {
    fs::read_to_string(PLATFORM_PROFILE).ok()
}

/// Remaining battery energy and rate, summed over system batteries.
pub fn battery() -> Option<BatteryReading> {
    linux_sysfs::battery(&supplies())
}

/// Physical cores from each online CPU's sibling list.
pub fn machine_info() -> Option<MachineInfo> {
    let online = fs::read_to_string(Path::new(CPU).join("online")).ok()?;
    linux_sysfs::machine_info(&online, |cpu| {
        let topology = Path::new(CPU).join(format!("cpu{cpu}/topology"));
        read_attr(&topology, "core_cpus_list")
            .or_else(|| read_attr(&topology, "thread_siblings_list"))
    })
}

/// A powercap zone whose `energy_uj` this user can read (most distributions restrict them
/// to root since the PLATYPUS side channel).
struct PowercapZone {
    channel: EnergyChannel,
    energy: PathBuf,
}

impl EnergySource for PowercapZone {
    fn channels(&self) -> Vec<EnergyChannel> {
        vec![self.channel.clone()]
    }

    fn read(&self, out: &mut Vec<Option<f64>>) {
        out.push(
            fs::read_to_string(&self.energy)
                .ok()
                .and_then(|s| linux_sysfs::powercap_joules(&s)),
        );
    }
}

pub fn energy_sources() -> Vec<Box<dyn EnergySource>> {
    let Ok(entries) = fs::read_dir(POWERCAP) else {
        return Vec::new();
    };
    let mut zones: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    zones.sort();
    zones
        .into_iter()
        .filter_map(|dir| {
            let zone = dir.file_name()?.to_str()?.to_string();
            let name = read_attr(&dir, "name")?;
            let energy = dir.join("energy_uj");
            fs::read_to_string(&energy)
                .ok()
                .and_then(|s| linux_sysfs::powercap_joules(&s))?;
            let range = read_attr(&dir, "max_energy_range_uj");
            let channel = linux_sysfs::powercap_channel(&zone, &name, range.as_deref())?;
            Some(Box::new(PowercapZone { channel, energy }) as Box<dyn EnergySource>)
        })
        .collect()
}

type Listener = Arc<dyn Fn() + Send + Sync>;

struct Shared {
    listeners: Mutex<Vec<(u64, Listener)>>,
    next_listener: AtomicU64,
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
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f())).is_err() {
                eprintln!("framecut: a power change listener panicked");
            }
        }
    }
}

/// Reads `/sys` on every observation and calls listeners when the kernel reports a change.
pub struct LinuxPowerMonitor {
    shared: Arc<Shared>,
    /// Dropping it wakes the thread, which then exits.
    stop: Option<UnixStream>,
    thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for LinuxPowerMonitor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinuxPowerMonitor")
            .field("watching", &self.thread.is_some())
            .finish()
    }
}

fn uevent_socket() -> Option<OwnedFd> {
    // SAFETY: plain socket creation; ownership passes to `OwnedFd`.
    let fd = unsafe {
        socket(
            AF_NETLINK,
            SOCK_DGRAM | SOCK_CLOEXEC,
            NETLINK_KOBJECT_UEVENT,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` is a new socket this function owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let addr = SockaddrNl {
        nl_family: AF_NETLINK as u16,
        nl_pad: 0,
        nl_pid: 0,
        nl_groups: KERNEL_GROUP,
    };
    // SAFETY: `addr` is a valid `sockaddr_nl` for the call.
    let ok = unsafe {
        bind(
            fd.as_raw_fd(),
            &addr,
            std::mem::size_of::<SockaddrNl>() as u32,
        )
    };
    (ok == 0).then_some(fd)
}

/// Reads every queued uevent. Returns whether one concerned a power supply or messages were
/// lost (the receive buffer overflowed, so something may have changed), or `None` when the
/// socket failed.
fn drain_uevents(fd: RawFd, buf: &mut [u8]) -> Option<bool> {
    let mut changed = false;
    loop {
        // SAFETY: `buf` is valid for its length.
        let n = unsafe { recv(fd, buf.as_mut_ptr() as *mut c_void, buf.len(), MSG_DONTWAIT) };
        if n < 0 {
            match errno() {
                EINTR => continue,
                // Reported once, then the socket works again.
                ENOBUFS => changed = true,
                EAGAIN => return Some(changed),
                _ => return None,
            }
            continue;
        }
        changed |= linux_sysfs::is_power_supply_uevent(&buf[..n as usize]);
    }
}

fn watch(
    shared: Arc<Shared>,
    stop: UnixStream,
    uevents: Option<OwnedFd>,
    mut profile: Option<fs::File>,
) {
    let mut buf = vec![0u8; 16 * 1024];
    // Reading arms the notification. A profile that can't be read is not watched: sysfs
    // would report it ready on every poll.
    let mut last_profile = profile.as_ref().and_then(read_profile);
    if last_profile.is_none() {
        profile = None;
    }
    loop {
        let mut fds = vec![PollFd {
            fd: stop.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        }];
        if let Some(u) = &uevents {
            fds.push(PollFd {
                fd: u.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            });
        }
        if let Some(p) = &profile {
            fds.push(PollFd {
                fd: p.as_raw_fd(),
                events: POLLPRI | POLLERR,
                revents: 0,
            });
        }
        // SAFETY: `fds` is valid for its length; no timeout.
        let n = unsafe { poll(fds.as_mut_ptr(), fds.len() as c_ulong, -1) };
        if n < 0 {
            if errno() == EINTR {
                continue;
            }
            eprintln!(
                "framecut: power watch poll failed ({}); no longer watching",
                errno()
            );
            return;
        }
        if fds[0].revents != 0 {
            return;
        }
        let mut changed = false;
        let mut i = 1;
        if let Some(u) = &uevents {
            let revents = fds[i].revents;
            // POLLERR also reports an overflowed receive buffer, which `recv` clears.
            let failed = if revents & (POLLHUP | POLLNVAL) != 0 {
                true
            } else if revents & (POLLIN | POLLERR) != 0 {
                match drain_uevents(u.as_raw_fd(), &mut buf) {
                    Some(c) => {
                        changed |= c;
                        false
                    }
                    None => true,
                }
            } else {
                false
            };
            if failed {
                eprintln!(
                    "framecut: uevent socket failed ({}); no longer watching",
                    errno()
                );
                return;
            }
            i += 1;
        }
        if let Some(p) = &profile
            && fds[i].revents != 0
        {
            // Reading from the start re-arms the notification. If the read fails (the
            // profile driver went away), sysfs keeps reporting the file ready and nothing
            // re-arms it, so stop watching it rather than spin; the mode is unknown now.
            let now = read_profile(p);
            if now.is_none() {
                eprintln!("framecut: platform profile unreadable; no longer watching it");
                profile = None;
            }
            changed |= now != last_profile;
            last_profile = now;
        }
        if changed {
            shared.notify();
        }
    }
}

fn read_profile(file: &fs::File) -> Option<String> {
    let mut buf = [0u8; 64];
    let n = file.read_at(&mut buf, 0).ok()?;
    Some(String::from_utf8_lossy(&buf[..n]).trim().to_string())
}

impl LinuxPowerMonitor {
    pub fn new() -> LinuxPowerMonitor {
        let shared = Arc::new(Shared {
            listeners: Mutex::new(Vec::new()),
            next_listener: AtomicU64::new(1),
        });
        let uevents = uevent_socket();
        if uevents.is_none() {
            eprintln!(
                "framecut: no kernel uevents ({}); power changes won't be noticed",
                errno()
            );
        }
        let profile = fs::File::open(PLATFORM_PROFILE).ok();
        let mut monitor = LinuxPowerMonitor {
            shared,
            stop: None,
            thread: None,
        };
        if uevents.is_none() && profile.is_none() {
            return monitor;
        }
        let Ok((stop, wake)) = UnixStream::pair() else {
            return monitor;
        };
        let shared = Arc::clone(&monitor.shared);
        if let Ok(thread) = std::thread::Builder::new()
            .name("framecut-power".into())
            .spawn(move || watch(shared, wake, uevents, profile))
        {
            monitor.stop = Some(stop);
            monitor.thread = Some(thread);
        }
        monitor
    }
}

impl Default for LinuxPowerMonitor {
    fn default() -> Self {
        LinuxPowerMonitor::new()
    }
}

impl Drop for LinuxPowerMonitor {
    fn drop(&mut self) {
        // Closing our end wakes the thread's poll.
        drop(self.stop.take());
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != std::thread::current().id()
        {
            let _ = thread.join();
        }
        let listeners = std::mem::take(&mut *self.shared.listeners());
        drop(listeners);
    }
}

impl PowerMonitor for LinuxPowerMonitor {
    fn observe(&self) -> PowerObservation {
        linux_sysfs::observation(&supplies(), platform_profile().as_deref())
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
        write!(f, "LinuxPowerWatch({})", self.id)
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
