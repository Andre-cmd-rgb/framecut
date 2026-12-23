//! Framecut's power policy.
//!
//! Efficiency is the rule in every state: do only the work that's needed, finish it, then go
//! idle. The power source changes ceilings, not the rule. Plugged in, the same work finishes
//! faster because the hardware runs at higher power limits, and a few useful extras such as
//! background proxies are allowed. Nothing is turned on just because power is available.
//!
//! This crate is platform-independent. A platform adapter (see `fc-platform`) implements
//! [`PowerMonitor`] and feeds observations to [`PowerPolicy`]. Every other module reads the
//! current [`PowerProfile`] and reacts to changes; none checks the battery itself.
//!
//! Two pure helpers turn a profile into shared budgets: [`composition_limits`] bounds the
//! decoder sessions and surfaces composited playback holds, and [`WorkBudget::split`] shares
//! one CPU budget between playback, export and background work by priority.

mod composition;
mod policy;
mod profile;
mod work;

pub use composition::{CompositionLimits, composition_limits};
pub use policy::{PowerPolicy, Subscription};
pub use profile::{
    BackgroundJobs, ExportPolicy, GpuPreference, MachineInfo, PowerProfile, PreviewCeiling,
    ProfileKind, decide,
};
pub use work::{
    Claim, DECODE_THREADS_MAX, PLAYBACK_RESERVED, Share, WorkBudget, WorkDemand, WorkShares,
    Workers,
};

/// Where the machine draws power from. Desktops report [`PowerSource::Ac`] permanently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PowerSource {
    Ac,
    Battery,
    /// The platform could not tell. Treated like AC: the profile is efficient either way.
    Unknown,
}

/// The OS power mode slider, where the platform has one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OsPowerMode {
    BestEfficiency,
    Balanced,
    BestPerformance,
    Unknown,
}

/// Thermal or memory pressure reported by the platform. Adapters report what the OS reports
/// and never sample to estimate it; a platform that can't tell reports `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Pressure {
    #[default]
    None,
    /// Getting tight: the OS says memory is not plentiful, or reports moderate thermal
    /// pressure (performance may be reduced). Budgets shrink.
    Moderate,
    /// The OS is short: low memory (the system is paging), or heavy thermal pressure
    /// (throttling). Only essential work continues.
    Severe,
}

/// A snapshot of everything the policy decides from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PowerObservation {
    pub source: PowerSource,
    /// OS battery saver or low power mode.
    pub battery_saver: bool,
    pub battery_percent: Option<u8>,
    pub os_mode: OsPowerMode,
    pub thermal: Pressure,
    pub memory: Pressure,
}

impl PowerObservation {
    /// A machine on mains power with no pressure, such as a desktop.
    pub const DESKTOP: PowerObservation = PowerObservation {
        source: PowerSource::Ac,
        battery_saver: false,
        battery_percent: None,
        os_mode: OsPowerMode::Unknown,
        thermal: Pressure::None,
        memory: Pressure::None,
    };
}

/// The user's choice in settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum UserOverride {
    #[default]
    Automatic,
    AlwaysBattery,
    AlwaysPluggedIn,
}

/// The machine going to sleep and waking up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SleepEvent {
    /// It is about to sleep, within about two seconds.
    Suspending,
    Resumed,
}

/// Implemented per platform. Reports power state and calls back when it changes, so nothing
/// has to poll.
pub trait PowerMonitor: Send + Sync + std::fmt::Debug {
    fn observe(&self) -> PowerObservation;
    /// Calls `on_change` from any thread whenever an observed value may have changed. The
    /// watch stops when the returned guard is dropped.
    fn watch(&self, on_change: Box<dyn Fn() + Send + Sync>) -> Result<Box<dyn WatchGuard>, String>;
    /// Calls `on_event` from any thread when the machine goes to sleep and wakes up; it must
    /// return quickly. `None` where the platform's adapter doesn't tell (yet).
    fn watch_sleep(
        &self,
        _on_event: Box<dyn Fn(SleepEvent) + Send + Sync>,
    ) -> Option<Box<dyn WatchGuard>> {
        None
    }
    /// The battery's remaining energy and charge or discharge rate, for energy measurements.
    /// `None` without a battery or where the platform has no reader yet. Plugged-in runs
    /// need other counters: see `fc_platform::EnergyMeter`.
    fn battery(&self) -> Option<BatteryReading> {
        None
    }
}

/// One battery reading. Sum over all batteries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatteryReading {
    /// Remaining energy in milliwatt-hours.
    pub capacity_mwh: u32,
    /// Positive while charging, negative while discharging, in milliwatts, if reported.
    pub rate_mw: Option<i32>,
    pub on_ac: bool,
}

/// Keeps a [`PowerMonitor::watch`] registration alive.
pub trait WatchGuard: Send + std::fmt::Debug {}

/// A monitor for platforms without an adapter yet, or for tests: always reports
/// [`PowerObservation::DESKTOP`] and never changes.
#[derive(Debug, Default, Clone, Copy)]
pub struct FixedMonitor(pub Option<PowerObservation>);

#[derive(Debug)]
struct NoWatch;
impl WatchGuard for NoWatch {}

impl PowerMonitor for FixedMonitor {
    fn observe(&self) -> PowerObservation {
        self.0.unwrap_or(PowerObservation::DESKTOP)
    }

    fn watch(
        &self,
        _on_change: Box<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn WatchGuard>, String> {
        Ok(Box::new(NoWatch))
    }
}
