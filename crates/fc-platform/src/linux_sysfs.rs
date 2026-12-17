//! Parsing for the Linux adapter: power supplies, the platform profile, CPU topology, kernel
//! uevents and powercap zones. Plain functions over strings, so the tests run on every
//! platform.

use fc_power::{BatteryReading, MachineInfo, OsPowerMode, PowerObservation, PowerSource, Pressure};

use crate::energy::{EnergyChannel, Rail};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupplyKind {
    /// An AC adapter (`Mains`).
    Mains,
    /// A USB or USB-C power input (`USB`, `USB_PD`, ...).
    Usb,
    Battery,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatteryStatus {
    Charging,
    Discharging,
    Full,
    NotCharging,
    Unknown,
}

/// One entry of `/sys/class/power_supply`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Supply {
    pub kind: SupplyKind,
    pub online: Option<bool>,
    /// `scope` is `Device`: a peripheral's battery (mouse, headset), not the system's.
    pub peripheral: bool,
    pub present: Option<bool>,
    pub status: Option<BatteryStatus>,
    pub capacity_percent: Option<u8>,
    pub energy_now_uwh: Option<u64>,
    pub energy_full_uwh: Option<u64>,
    pub charge_now_uah: Option<u64>,
    pub charge_full_uah: Option<u64>,
    pub voltage_now_uv: Option<u64>,
    /// Some drivers report these signed (negative while discharging), most unsigned.
    pub power_now_uw: Option<i64>,
    pub current_now_ua: Option<i64>,
}

impl Supply {
    /// Reads a supply through `attr`, which returns the contents of one attribute file.
    pub fn read(attr: impl Fn(&str) -> Option<String>) -> Supply {
        let text = |name: &str| attr(name).map(|s| s.trim().to_string());
        let int = |name: &str| text(name).and_then(|s| s.parse::<i64>().ok());
        let uint = |name: &str| int(name).and_then(|v| u64::try_from(v).ok());
        let flag = |name: &str| int(name).map(|v| v != 0);
        let kind = match text("type").as_deref() {
            Some("Mains") => SupplyKind::Mains,
            Some("Battery") => SupplyKind::Battery,
            Some(t) if t.starts_with("USB") => SupplyKind::Usb,
            _ => SupplyKind::Other,
        };
        let status = text("status").map(|s| match s.as_str() {
            "Charging" => BatteryStatus::Charging,
            "Discharging" => BatteryStatus::Discharging,
            "Full" => BatteryStatus::Full,
            "Not charging" => BatteryStatus::NotCharging,
            _ => BatteryStatus::Unknown,
        });
        Supply {
            kind,
            online: flag("online"),
            peripheral: text("scope").as_deref() == Some("Device"),
            present: flag("present"),
            status,
            capacity_percent: int("capacity").map(|v| v.clamp(0, 100) as u8),
            energy_now_uwh: uint("energy_now"),
            energy_full_uwh: uint("energy_full"),
            charge_now_uah: uint("charge_now"),
            charge_full_uah: uint("charge_full"),
            voltage_now_uv: uint("voltage_now"),
            power_now_uw: int("power_now"),
            current_now_ua: int("current_now"),
        }
    }

    fn is_system_battery(&self) -> bool {
        self.kind == SupplyKind::Battery && !self.peripheral && self.present != Some(false)
    }

    fn is_adapter(&self) -> bool {
        matches!(self.kind, SupplyKind::Mains | SupplyKind::Usb) && !self.peripheral
    }

    /// Remaining energy, from `energy_now` or, for batteries that count charge, from
    /// `charge_now` at the present voltage.
    fn energy_now_uwh(&self) -> Option<u64> {
        self.energy_now_uwh.or_else(|| {
            Some(self.charge_now_uah? as u128 * self.voltage_now_uv? as u128 / 1_000_000)
                .and_then(|v| u64::try_from(v).ok())
        })
    }

    fn energy_full_uwh(&self) -> Option<u64> {
        self.energy_full_uwh.or_else(|| {
            Some(self.charge_full_uah? as u128 * self.voltage_now_uv? as u128 / 1_000_000)
                .and_then(|v| u64::try_from(v).ok())
        })
    }

    /// Charge (positive) or discharge (negative) power in µW.
    fn signed_power_uw(&self) -> Option<i64> {
        let raw = self.power_now_uw.or_else(|| {
            let v = i128::from(self.current_now_ua?) * i128::from(self.voltage_now_uv?);
            i64::try_from(v / 1_000_000).ok()
        })?;
        Some(match self.status {
            Some(BatteryStatus::Discharging) => -raw.abs(),
            Some(BatteryStatus::Charging) => raw.abs(),
            _ => raw,
        })
    }
}

/// Where power comes from. Any online adapter means AC. A machine without a system battery
/// is a desktop. Otherwise adapters that report offline mean battery; without adapter
/// entries the batteries' status decides.
pub fn source(supplies: &[Supply]) -> PowerSource {
    let adapters: Vec<&Supply> = supplies.iter().filter(|s| s.is_adapter()).collect();
    let batteries: Vec<&Supply> = supplies.iter().filter(|s| s.is_system_battery()).collect();
    if adapters.iter().any(|s| s.online == Some(true)) || batteries.is_empty() {
        return PowerSource::Ac;
    }
    if adapters.iter().any(|s| s.online.is_some()) {
        return PowerSource::Battery;
    }
    let status = |want: &[BatteryStatus]| {
        batteries
            .iter()
            .any(|b| b.status.is_some_and(|s| want.contains(&s)))
    };
    if status(&[BatteryStatus::Discharging]) {
        PowerSource::Battery
    } else if status(&[
        BatteryStatus::Charging,
        BatteryStatus::Full,
        BatteryStatus::NotCharging,
    ]) {
        PowerSource::Ac
    } else {
        PowerSource::Unknown
    }
}

/// The OS power mode from `/sys/firmware/acpi/platform_profile`, which
/// power-profiles-daemon and vendor tools set on machines that support it.
pub fn os_mode(platform_profile: &str) -> OsPowerMode {
    match platform_profile.trim() {
        "low-power" | "cool" | "quiet" => OsPowerMode::BestEfficiency,
        "balanced" => OsPowerMode::Balanced,
        "balanced-performance" | "performance" | "max-power" => OsPowerMode::BestPerformance,
        _ => OsPowerMode::Unknown,
    }
}

fn battery_percent(batteries: &[&Supply]) -> Option<u8> {
    if batteries.is_empty() {
        return None;
    }
    let energy: Option<(u64, u64)> = batteries.iter().try_fold((0u64, 0u64), |(n, f), b| {
        Some((n + b.energy_now_uwh()?, f + b.energy_full_uwh()?))
    });
    if let Some((now, full)) = energy
        && full > 0
    {
        return Some((now.saturating_mul(100) / full).min(100) as u8);
    }
    let percents: Vec<u32> = batteries
        .iter()
        .filter_map(|b| b.capacity_percent.map(u32::from))
        .collect();
    (!percents.is_empty()).then(|| (percents.iter().sum::<u32>() / percents.len() as u32) as u8)
}

/// An observation from the power supplies and the platform profile, if the machine has one.
/// Linux has no battery saver of its own: power-profiles-daemon's power-saver mode shows up
/// as the `low-power` profile, so as [`OsPowerMode::BestEfficiency`].
pub fn observation(supplies: &[Supply], platform_profile: Option<&str>) -> PowerObservation {
    let batteries: Vec<&Supply> = supplies.iter().filter(|s| s.is_system_battery()).collect();
    PowerObservation {
        source: source(supplies),
        battery_saver: false,
        battery_percent: battery_percent(&batteries),
        os_mode: platform_profile.map_or(OsPowerMode::Unknown, os_mode),
        thermal: Pressure::None,
        memory: Pressure::None,
    }
}

/// Remaining energy and rate summed over system batteries that report energy (or charge and
/// voltage). `None` without such a battery.
pub fn battery(supplies: &[Supply]) -> Option<BatteryReading> {
    let mut capacity_uwh = 0u64;
    let mut rate_uw: Option<i64> = None;
    let mut any = false;
    for b in supplies.iter().filter(|s| s.is_system_battery()) {
        let Some(e) = b.energy_now_uwh() else {
            continue;
        };
        any = true;
        capacity_uwh = capacity_uwh.saturating_add(e);
        if let Some(p) = b.signed_power_uw() {
            rate_uw = Some(rate_uw.unwrap_or(0).saturating_add(p));
        }
    }
    any.then(|| BatteryReading {
        capacity_mwh: u32::try_from(capacity_uwh / 1000).unwrap_or(u32::MAX),
        rate_mw: rate_uw.map(|r| (r / 1000).clamp(i32::MIN as i64, i32::MAX as i64) as i32),
        on_ac: source(supplies) == PowerSource::Ac,
    })
}

/// Whether a kernel uevent (`ACTION@DEVPATH\0KEY=VALUE\0...`) concerns a power supply.
pub fn is_power_supply_uevent(message: &[u8]) -> bool {
    message
        .split(|&b| b == 0)
        .any(|field| field == b"SUBSYSTEM=power_supply")
}

/// CPU numbers from a kernel CPU list such as `0-3,8-11`.
pub fn parse_cpu_list(list: &str) -> Vec<u32> {
    let mut cpus = Vec::new();
    for part in list.trim().split(',').filter(|p| !p.is_empty()) {
        let range = match part.split_once('-') {
            Some((a, b)) => a
                .trim()
                .parse::<u32>()
                .ok()
                .zip(b.trim().parse::<u32>().ok()),
            None => part.trim().parse::<u32>().ok().map(|a| (a, a)),
        };
        if let Some((a, b)) = range
            && a <= b
            && b - a < 65_536
        {
            cpus.extend(a..=b);
        }
    }
    cpus
}

/// Physical cores and logical CPUs from the online CPU list and each CPU's sibling list
/// (`topology/core_cpus_list`): CPUs that share a core list the same siblings.
pub fn machine_info(online: &str, siblings: impl Fn(u32) -> Option<String>) -> Option<MachineInfo> {
    let cpus = parse_cpu_list(online);
    let mut cores: Vec<Vec<u32>> = cpus
        .iter()
        .filter_map(|&c| siblings(c).map(|s| parse_cpu_list(&s)))
        .filter(|s| !s.is_empty())
        .collect();
    cores.sort();
    cores.dedup();
    let clamp = |n: usize| n.min(u16::MAX as usize) as u16;
    (!cores.is_empty()).then(|| MachineInfo {
        physical_cores: clamp(cores.len()),
        logical_cpus: clamp(cpus.len()).max(clamp(cores.len())),
    })
}

/// The channel for a powercap zone directory (`intel-rapl:0`) with its `name` file
/// (`package-0`) and `max_energy_range_uj`. `None` for zones that duplicate others: the
/// MMIO interface (`intel-rapl-mmio:*`) reports the same package counter as the MSR one.
pub fn powercap_channel(
    zone: &str,
    name: &str,
    max_range_uj: Option<&str>,
) -> Option<EnergyChannel> {
    if zone.starts_with("intel-rapl-mmio") || !zone.contains(':') {
        return None;
    }
    let name = name.trim();
    Some(EnergyChannel {
        name: format!("{name} ({zone})"),
        rail: Rail::from_name(name),
        wraps_at_joules: max_range_uj
            .and_then(|r| r.trim().parse::<u64>().ok())
            .filter(|&r| r > 0)
            .map(|r| r as f64 / 1e6),
    })
}

/// Joules from an `energy_uj` file.
pub fn powercap_joules(energy_uj: &str) -> Option<f64> {
    energy_uj
        .trim()
        .parse::<u64>()
        .ok()
        .map(|uj| uj as f64 / 1e6)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn supply(attrs: &[(&str, &str)]) -> Supply {
        let map: HashMap<&str, &str> = attrs.iter().copied().collect();
        Supply::read(|name| map.get(name).map(|v| format!("{v}\n")))
    }

    fn ac(online: &str) -> Supply {
        supply(&[("type", "Mains"), ("online", online)])
    }

    fn bat(status: &str, energy_now: &str, power_now: &str) -> Supply {
        supply(&[
            ("type", "Battery"),
            ("present", "1"),
            ("scope", "System"),
            ("status", status),
            ("capacity", "57"),
            ("energy_now", energy_now),
            ("energy_full", "50000000"),
            ("power_now", power_now),
        ])
    }

    #[test]
    fn laptop_on_battery_and_plugged_in() {
        let unplugged = [ac("0"), bat("Discharging", "25000000", "7500000")];
        let o = observation(&unplugged, Some("balanced\n"));
        assert_eq!(o.source, PowerSource::Battery);
        assert_eq!(o.battery_percent, Some(50));
        assert_eq!(o.os_mode, OsPowerMode::Balanced);
        let b = battery(&unplugged).unwrap();
        assert_eq!(
            (b.capacity_mwh, b.rate_mw, b.on_ac),
            (25_000, Some(-7_500), false)
        );

        let plugged = [ac("1"), bat("Charging", "25000000", "20000000")];
        assert_eq!(source(&plugged), PowerSource::Ac);
        let b = battery(&plugged).unwrap();
        assert_eq!((b.rate_mw, b.on_ac), (Some(20_000), true));
    }

    #[test]
    fn usb_c_charging_counts_as_ac() {
        let usb = supply(&[("type", "USB"), ("online", "1")]);
        let s = [ac("0"), usb, bat("Charging", "1", "1")];
        assert_eq!(source(&s), PowerSource::Ac);
    }

    #[test]
    fn desktops_and_peripherals() {
        // No supplies at all, or only offline USB ports: a desktop.
        assert_eq!(source(&[]), PowerSource::Ac);
        let usb = supply(&[("type", "USB"), ("online", "0")]);
        assert_eq!(source(std::slice::from_ref(&usb)), PowerSource::Ac);
        // A wireless mouse's battery is not the system's.
        let mouse = supply(&[
            ("type", "Battery"),
            ("scope", "Device"),
            ("status", "Discharging"),
            ("capacity", "30"),
        ]);
        let o = observation(&[usb, mouse.clone()], None);
        assert_eq!((o.source, o.battery_percent), (PowerSource::Ac, None));
        assert_eq!(battery(&[mouse]), None);
        // An empty battery bay.
        let absent = supply(&[("type", "Battery"), ("present", "0")]);
        assert_eq!(source(&[absent]), PowerSource::Ac);
    }

    #[test]
    fn battery_status_decides_without_adapter_entries() {
        assert_eq!(
            source(&[bat("Discharging", "1", "1")]),
            PowerSource::Battery
        );
        assert_eq!(source(&[bat("Full", "1", "0")]), PowerSource::Ac);
        assert_eq!(source(&[bat("Unknown", "1", "0")]), PowerSource::Unknown);
    }

    #[test]
    fn charge_counting_batteries_use_voltage() {
        let b = supply(&[
            ("type", "Battery"),
            ("status", "Discharging"),
            ("charge_now", "2000000"),   // 2 Ah
            ("charge_full", "4000000"),  // 4 Ah
            ("voltage_now", "12000000"), // 12 V
            ("current_now", "500000"),   // 0.5 A
        ]);
        let r = battery(std::slice::from_ref(&b)).unwrap();
        assert_eq!((r.capacity_mwh, r.rate_mw), (24_000, Some(-6_000)));
        assert_eq!(observation(&[b], None).battery_percent, Some(50));
    }

    #[test]
    fn percent_falls_back_to_capacity() {
        let a = supply(&[("type", "Battery"), ("capacity", "40")]);
        let b = supply(&[("type", "Battery"), ("capacity", "60")]);
        assert_eq!(observation(&[a, b], None).battery_percent, Some(50));
    }

    #[test]
    fn maps_platform_profiles() {
        assert_eq!(os_mode("low-power"), OsPowerMode::BestEfficiency);
        assert_eq!(os_mode("quiet\n"), OsPowerMode::BestEfficiency);
        assert_eq!(os_mode("balanced"), OsPowerMode::Balanced);
        assert_eq!(os_mode("performance"), OsPowerMode::BestPerformance);
        assert_eq!(os_mode("custom"), OsPowerMode::Unknown);
    }

    #[test]
    fn recognizes_power_supply_uevents() {
        let ac = b"change@/devices/LNXSYSTM:00/ACPI0003:00/power_supply/AC\0ACTION=change\0\
                   DEVPATH=/devices/LNXSYSTM:00/ACPI0003:00/power_supply/AC\0\
                   SUBSYSTEM=power_supply\0POWER_SUPPLY_NAME=AC\0POWER_SUPPLY_ONLINE=0\0SEQNUM=4242\0";
        assert!(is_power_supply_uevent(ac));
        let usb = b"add@/devices/pci0000:00/usb1/1-1\0ACTION=add\0SUBSYSTEM=usb\0\
                    PRODUCT=power_supply\0";
        assert!(!is_power_supply_uevent(usb));
        assert!(!is_power_supply_uevent(b""));
    }

    #[test]
    fn counts_physical_cores() {
        assert_eq!(parse_cpu_list("0-3,8-11\n"), [0, 1, 2, 3, 8, 9, 10, 11]);
        assert_eq!(parse_cpu_list("5"), [5]);
        assert_eq!(parse_cpu_list(""), Vec::<u32>::new());
        assert_eq!(parse_cpu_list("3-1,x"), Vec::<u32>::new());
        // 4 cores with SMT: CPU n and n+4 share a core.
        let info = machine_info("0-7", |c| Some(format!("{},{}", c % 4, c % 4 + 4))).unwrap();
        assert_eq!((info.physical_cores, info.logical_cpus), (4, 8));
        // Without SMT, ranges in the sibling lists.
        let info = machine_info("0-3", |c| Some(format!("{c}-{c}"))).unwrap();
        assert_eq!((info.physical_cores, info.logical_cpus), (4, 4));
        assert_eq!(machine_info("0-3", |_| None), None);
    }

    #[test]
    fn powercap_zones() {
        let c = powercap_channel("intel-rapl:0", "package-0\n", Some("262143328850\n")).unwrap();
        assert_eq!(c.name, "package-0 (intel-rapl:0)");
        assert_eq!(c.rail, Rail::Package);
        assert_eq!(c.wraps_at_joules, Some(262_143.328_85));
        let c = powercap_channel("intel-rapl:0:0", "core", None).unwrap();
        assert_eq!((c.rail, c.wraps_at_joules), (Rail::Cores, None));
        assert_eq!(
            powercap_channel("intel-rapl:1", "psys", None).unwrap().rail,
            Rail::Platform
        );
        // The control type itself and duplicate MMIO zones are skipped.
        assert_eq!(powercap_channel("intel-rapl", "", None), None);
        assert_eq!(
            powercap_channel("intel-rapl-mmio:0", "package-0", None),
            None
        );
        assert_eq!(powercap_joules("1500000\n"), Some(1.5));
        assert_eq!(powercap_joules("denied"), None);
    }

    #[test]
    fn malformed_powercap_values() {
        for bad in ["", "\n", "-5", "1.5", "0x10", "18446744073709551616", "nan"] {
            assert_eq!(powercap_joules(bad), None, "{bad:?}");
            // A range that can't be read means no wrap correction, not a wrong one.
            let c = powercap_channel("intel-rapl:0", "package-0", Some(bad)).unwrap();
            assert_eq!(c.wraps_at_joules, None, "{bad:?}");
        }
        assert_eq!(
            powercap_channel("intel-rapl:0", "package-0", Some("0"))
                .unwrap()
                .wraps_at_joules,
            None
        );
        // The largest counter value still parses.
        assert_eq!(
            powercap_joules("18446744073709551615"),
            Some(u64::MAX as f64 / 1e6)
        );
    }

    #[test]
    fn malformed_supply_values() {
        // Garbage in every attribute: nothing is invented from it.
        let b = supply(&[
            ("type", "Battery"),
            ("present", "yes"),
            ("status", "Exploding"),
            ("capacity", "lots"),
            ("energy_now", "-1"),
            ("energy_full", ""),
            ("power_now", "1e3"),
            ("voltage_now", "12 V"),
        ]);
        assert_eq!(
            (b.present, b.status, b.capacity_percent),
            (None, Some(BatteryStatus::Unknown), None)
        );
        assert_eq!((b.energy_now_uwh, b.energy_full_uwh), (None, None));
        assert_eq!((b.power_now_uw, b.voltage_now_uv), (None, None));
        assert_eq!(battery(std::slice::from_ref(&b)), None);
        let o = observation(std::slice::from_ref(&b), Some("\u{fffd}garbage"));
        assert_eq!(
            (o.source, o.battery_percent, o.os_mode),
            (PowerSource::Unknown, None, OsPowerMode::Unknown)
        );
        // Out-of-range percentages are clamped; an unknown supply type is not an adapter.
        let b = supply(&[("type", "Battery"), ("capacity", "250")]);
        assert_eq!(b.capacity_percent, Some(100));
        let b = supply(&[("type", "Battery"), ("capacity", "-3")]);
        assert_eq!(b.capacity_percent, Some(0));
        let odd = supply(&[("type", "Wireless"), ("online", "1")]);
        assert_eq!(odd.kind, SupplyKind::Other);
        assert_eq!(
            source(&[odd, bat("Discharging", "1", "1")]),
            PowerSource::Battery
        );
        // Charge and voltage too large to multiply in µWh still don't overflow.
        let huge = supply(&[
            ("type", "Battery"),
            ("charge_now", "18446744073709551615"),
            ("voltage_now", "18446744073709551615"),
        ]);
        assert_eq!(huge.charge_now_uah, None, "beyond i64, so not parsed");
        let big = supply(&[
            ("type", "Battery"),
            ("charge_now", "9223372036854775807"),
            ("voltage_now", "9223372036854775807"),
        ]);
        assert_eq!(battery(&[big]).map(|r| r.capacity_mwh), None);
    }

    #[test]
    fn malformed_cpu_lists_and_uevents() {
        assert_eq!(parse_cpu_list(" 0 - 1 , 3 "), [0, 1, 3]);
        assert_eq!(parse_cpu_list("0-,-3,a-b,,4"), [4]);
        // A range too large to be real is ignored rather than allocated.
        assert_eq!(parse_cpu_list("0-4294967295"), Vec::<u32>::new());
        let info = machine_info("0-1,junk", |c| (c == 0).then(|| "x".into()));
        assert_eq!(info, None);
        // Field names are matched whole, not as prefixes or values.
        assert!(!is_power_supply_uevent(b"SUBSYSTEM=power_supply_x\0"));
        assert!(!is_power_supply_uevent(b"X_SUBSYSTEM=power_supply\0"));
        assert!(is_power_supply_uevent(b"SUBSYSTEM=power_supply"));
    }
}
