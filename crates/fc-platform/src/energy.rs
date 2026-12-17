//! Cumulative energy counters for measurements.
//!
//! Benches and reports read an [`EnergyMeter`] before and after a run (and, if they want a
//! power curve, every few seconds in between). Reading is a sample: the app itself never uses
//! a meter, and nothing here runs unless a caller reads.
//!
//! | Platform | Channels |
//! |---|---|
//! | Windows | Energy Metering Interface devices (`GUID_DEVICE_ENERGY_METER`): RAPL package and core rails on AMD and Intel, more rails on some SoCs. No administrator rights needed. Plus the battery. |
//! | Linux | Powercap zones (`/sys/class/powercap/*/energy_uj`) that this user may read (most distributions restrict them to root), plus the battery. |
//! | macOS | The battery. Package energy needs root (`powermetrics`) or private APIs. |
//!
//! Counters are cumulative, so a run's energy is the difference of two readings
//! ([`EnergyMeter::used`]); sampling more often adds no accuracy except for the battery gauge
//! (see [`Rail::Battery`]) and for wrapping counters (see [`EnergyChannel::wraps_at_joules`]).

use std::fmt;
use std::time::Instant;

use fc_power::BatteryReading;

/// What part of the machine a channel measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Rail {
    /// The whole platform (Intel `psys`), where the firmware reports it.
    Platform,
    /// A processor package: cores, caches and uncore. Which other blocks (integrated GPU,
    /// memory controller) it covers depends on the chip.
    Package,
    /// CPU cores, either all of them or one core per channel (AMD reports each core).
    Cores,
    /// A GPU rail (Intel `PP1`/`uncore` on client chips).
    Gpu,
    /// Memory (`DRAM`).
    Memory,
    /// Energy drawn from the battery, from its remaining-capacity gauge. Negative while
    /// charging. Gauges update in steps (often tens of seconds and tens of mWh), so it is
    /// only meaningful over runs of minutes, and only on battery power.
    Battery,
    Other,
}

impl Rail {
    /// Classifies a channel by the name the platform gives it: EMI names such as
    /// `RAPL_Package0_PKG`, `RAPL_Package0_PP0` or `RAPL_Package0_Core3_CORE`, and Linux
    /// powercap names such as `package-0`, `core`, `uncore`, `dram` and `psys`.
    pub fn from_name(name: &str) -> Rail {
        let n = name.to_ascii_lowercase();
        let has = |s: &str| n.contains(s);
        if has("psys") || has("platform") || has("system") {
            Rail::Platform
        } else if has("dram") || has("memory") {
            Rail::Memory
        } else if has("pp1") || has("gpu") || has("gfx") || has("uncore") {
            Rail::Gpu
        } else if has("pp0") || has("core") || has("cpu") {
            Rail::Cores
        } else if has("pkg") || has("package") {
            Rail::Package
        } else {
            Rail::Other
        }
    }
}

/// One counter a meter reads.
#[derive(Debug, Clone, PartialEq)]
pub struct EnergyChannel {
    /// The name the platform uses, such as `RAPL_Package0_PKG` or `package-0`.
    pub name: String,
    pub rail: Rail,
    /// Where the counter wraps around, in joules (Linux RAPL counters do, after a few hours
    /// at laptop power). [`EnergyMeter::used`] corrects one wrap between two readings, so
    /// read at least that often. `None` for counters that don't wrap in practice.
    pub wraps_at_joules: Option<f64>,
}

/// Cumulative counter values at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct EnergyReading {
    pub at: Instant,
    /// Joules per channel, in the order of [`EnergyMeter::channels`]. `None` where a read
    /// failed. Only differences between readings are meaningful.
    pub joules: Vec<Option<f64>>,
}

/// Energy used between two readings.
#[derive(Debug, Clone, PartialEq)]
pub struct EnergyUse {
    pub seconds: f64,
    /// Joules per channel, `None` where either reading failed or the counter was reset.
    pub joules: Vec<Option<f64>>,
}

impl EnergyUse {
    /// Average power of `channel` over the interval, in watts.
    pub fn watts(&self, channel: usize) -> Option<f64> {
        let j = (*self.joules.get(channel)?)?;
        (self.seconds > 0.0).then(|| j / self.seconds)
    }
}

/// A group of channels read together (one device, one battery).
pub(crate) trait EnergySource: Send + Sync {
    fn channels(&self) -> Vec<EnergyChannel>;
    /// Pushes one cumulative value in joules per channel, `None` where the read failed.
    fn read(&self, out: &mut Vec<Option<f64>>);
}

/// Reads every energy counter the platform exposes. Opening finds the channels once; a read
/// is one call per device, plus finding and querying the batteries again, so sample every
/// few seconds, not per frame. See the module docs for what each platform offers.
pub struct EnergyMeter {
    channels: Vec<EnergyChannel>,
    sources: Vec<Box<dyn EnergySource>>,
}

impl fmt::Debug for EnergyMeter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnergyMeter")
            .field("channels", &self.channels)
            .finish()
    }
}

impl EnergyMeter {
    pub(crate) fn from_sources(sources: Vec<Box<dyn EnergySource>>) -> EnergyMeter {
        let channels = sources.iter().flat_map(|s| s.channels()).collect();
        EnergyMeter { channels, sources }
    }

    /// The channels, in the order readings report them.
    pub fn channels(&self) -> &[EnergyChannel] {
        &self.channels
    }

    /// No counter is available.
    pub fn is_empty(&self) -> bool {
        self.channels.is_empty()
    }

    /// Reads every channel now.
    pub fn read(&self) -> EnergyReading {
        let mut joules = Vec::with_capacity(self.channels.len());
        let at = Instant::now();
        for s in &self.sources {
            s.read(&mut joules);
        }
        debug_assert_eq!(joules.len(), self.channels.len());
        EnergyReading { at, joules }
    }

    /// Energy used per channel from `from` to `to`, correcting one wrap of wrapping counters.
    /// `None` for a channel that failed to read or whose counter was reset in between.
    pub fn used(&self, from: &EnergyReading, to: &EnergyReading) -> EnergyUse {
        energy_used(&self.channels, from, to)
    }

    /// The channel that covers most of the machine: the platform rail, else the first
    /// package, else the battery. `None` when the meter has none of them.
    pub fn headline(&self) -> Option<usize> {
        [Rail::Platform, Rail::Package, Rail::Battery]
            .into_iter()
            .find_map(|rail| self.channels.iter().position(|c| c.rail == rail))
    }

    /// The sum of `used` over every channel on `rail`, such as all cores where each core has
    /// a channel. `None` when no channel is on that rail or one of them failed to read.
    pub fn rail_joules(&self, used: &EnergyUse, rail: Rail) -> Option<f64> {
        let mut on_rail = self
            .channels
            .iter()
            .zip(&used.joules)
            .filter(|(c, _)| c.rail == rail)
            .peekable();
        on_rail.peek()?;
        on_rail.map(|(_, j)| *j).sum()
    }
}

pub(crate) fn energy_used(
    channels: &[EnergyChannel],
    from: &EnergyReading,
    to: &EnergyReading,
) -> EnergyUse {
    let joules = channels
        .iter()
        .enumerate()
        .map(|(i, c)| counted(c, (*from.joules.get(i)?)?, (*to.joules.get(i)?)?))
        .collect();
    EnergyUse {
        seconds: to.at.saturating_duration_since(from.at).as_secs_f64(),
        joules,
    }
}

/// What channel `c` counted from `a` to `b`. Counters only grow, except the battery's (it
/// charges) and wrapping ones, which went around once when they went down. Any other counter
/// that went down was reset (a driver reload, a resume that cleared it), so the energy is
/// unknown. A wrapping counter that was reset can't be told from one that wrapped; it is
/// counted as a wrap.
fn counted(c: &EnergyChannel, a: f64, b: f64) -> Option<f64> {
    if b >= a || c.rail == Rail::Battery {
        return Some(b - a);
    }
    let wrapped = b + c.wraps_at_joules? - a;
    (wrapped >= 0.0).then_some(wrapped)
}

/// The battery as an energy channel: the negated remaining capacity, so differences are the
/// energy drawn.
pub(crate) struct BatterySource(pub fn() -> Option<BatteryReading>);

impl BatterySource {
    /// `None` when there is no battery to read.
    pub fn open(read: fn() -> Option<BatteryReading>) -> Option<Box<dyn EnergySource>> {
        read().map(|_| Box::new(BatterySource(read)) as Box<dyn EnergySource>)
    }
}

/// Joules in a milliwatt-hour.
const J_PER_MWH: f64 = 3.6;

impl EnergySource for BatterySource {
    fn channels(&self) -> Vec<EnergyChannel> {
        vec![EnergyChannel {
            name: "battery".to_string(),
            rail: Rail::Battery,
            wraps_at_joules: None,
        }]
    }

    fn read(&self, out: &mut Vec<Option<f64>>) {
        out.push((self.0)().map(|b| -(f64::from(b.capacity_mwh) * J_PER_MWH)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn classifies_rail_names() {
        for (name, rail) in [
            ("RAPL_Package0_PKG", Rail::Package),
            ("RAPL_Package0_Core3_CORE", Rail::Cores),
            ("RAPL_Package0_PP0", Rail::Cores),
            ("RAPL_Package0_PP1", Rail::Gpu),
            ("RAPL_Package0_DRAM", Rail::Memory),
            ("RAPL_Package0_PSYS", Rail::Platform),
            ("package-0", Rail::Package),
            ("core", Rail::Cores),
            ("uncore", Rail::Gpu),
            ("dram", Rail::Memory),
            ("psys", Rail::Platform),
            ("battery", Rail::Other),
            ("SoC rail 7", Rail::Other),
        ] {
            assert_eq!(Rail::from_name(name), rail, "{name}");
        }
    }

    struct Fixed(Vec<EnergyChannel>, Vec<Option<f64>>);
    impl EnergySource for Fixed {
        fn channels(&self) -> Vec<EnergyChannel> {
            self.0.clone()
        }
        fn read(&self, out: &mut Vec<Option<f64>>) {
            out.extend(&self.1);
        }
    }

    fn channel(name: &str, wraps: Option<f64>) -> EnergyChannel {
        EnergyChannel {
            name: name.into(),
            rail: Rail::from_name(name),
            wraps_at_joules: wraps,
        }
    }

    #[test]
    fn differences_handle_wraps_and_failures() {
        let channels = [
            channel("package-0", Some(1000.0)),
            channel("core", None),
            channel("dram", None),
        ];
        let t0 = Instant::now();
        let from = EnergyReading {
            at: t0,
            joules: vec![Some(990.0), Some(5.0), None],
        };
        let to = EnergyReading {
            at: t0 + Duration::from_secs(2),
            joules: vec![Some(10.0), Some(9.0), Some(1.0)],
        };
        let used = energy_used(&channels, &from, &to);
        assert_eq!(used.seconds, 2.0);
        assert_eq!(used.joules, [Some(20.0), Some(4.0), None]);
        assert_eq!(used.watts(0), Some(10.0));
        assert_eq!(used.watts(2), None);
        assert_eq!(used.watts(9), None);
        // Readings taken in the wrong order have no duration.
        assert_eq!(energy_used(&channels, &to, &from).seconds, 0.0);
    }

    #[test]
    fn counters_that_go_down() {
        let at = Instant::now();
        let used = |c: EnergyChannel, a: f64, b: f64| {
            let r = |j| EnergyReading {
                at,
                joules: vec![Some(j)],
            };
            energy_used(&[c], &r(a), &r(b)).joules[0]
        };
        // Powercap wraps at max_energy_range_uj, about 262143 J on Intel (a value exact in
        // binary here so the sums compare exactly).
        let range = 262_143.25;
        let rapl = || channel("package-0", Some(range));
        assert_eq!(used(rapl(), range - 1.0, 2.0), Some(3.0));
        assert_eq!(used(rapl(), range, 0.0), Some(0.0));
        assert_eq!(used(rapl(), 7.0, 7.0), Some(0.0));
        // A value past the range can't have wrapped.
        assert_eq!(used(rapl(), range + 10.0, 1.0), None);
        // A counter that doesn't wrap and went down was reset: unknown, not negative.
        assert_eq!(
            used(channel("RAPL_Package0_PKG", None), 330_000.0, 12.0),
            None
        );
        // The battery's negated capacity goes down while it charges.
        let battery = EnergyChannel {
            rail: Rail::Battery,
            ..channel("battery", None)
        };
        assert_eq!(used(battery, -180_000.0, -183_600.0), Some(-3600.0));
    }

    #[test]
    fn headline_prefers_platform_then_package_then_battery() {
        let meter = |names: &[&str]| {
            EnergyMeter::from_sources(vec![Box::new(Fixed(
                names.iter().map(|n| channel(n, None)).collect(),
                vec![Some(0.0); names.len()],
            ))])
        };
        assert_eq!(meter(&["core", "package-0", "psys"]).headline(), Some(2));
        assert_eq!(
            meter(&["RAPL_Package0_Core0_CORE", "RAPL_Package0_PKG"]).headline(),
            Some(1)
        );
        assert_eq!(meter(&["core"]).headline(), None);
        let m = EnergyMeter::from_sources(vec![
            Box::new(Fixed(vec![channel("core", None)], vec![Some(1.0)])),
            Box::new(BatterySource(|| {
                Some(BatteryReading {
                    capacity_mwh: 1000,
                    rate_mw: None,
                    on_ac: false,
                })
            })),
        ]);
        assert_eq!(m.headline(), Some(1));
        let r = m.read();
        assert_eq!(r.joules, [Some(1.0), Some(-3600.0)]);
    }

    #[test]
    fn sums_rails() {
        let m = EnergyMeter::from_sources(vec![Box::new(Fixed(
            vec![
                channel("RAPL_Package0_PKG", None),
                channel("RAPL_Package0_Core0_CORE", None),
                channel("RAPL_Package0_Core1_CORE", None),
            ],
            vec![Some(0.0); 3],
        ))]);
        let used = EnergyUse {
            seconds: 1.0,
            joules: vec![Some(10.0), Some(1.5), Some(2.5)],
        };
        assert_eq!(m.rail_joules(&used, Rail::Cores), Some(4.0));
        assert_eq!(m.rail_joules(&used, Rail::Package), Some(10.0));
        assert_eq!(m.rail_joules(&used, Rail::Gpu), None);
        let failed = EnergyUse {
            joules: vec![Some(10.0), None, Some(2.5)],
            ..used
        };
        assert_eq!(m.rail_joules(&failed, Rail::Cores), None);
    }
}
