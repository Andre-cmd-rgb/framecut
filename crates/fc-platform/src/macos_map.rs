//! Mapping for the macOS adapter, from plain values the IOKit and notify calls return, so the
//! tests run on every platform.

use fc_power::{BatteryReading, OsPowerMode, PowerObservation, PowerSource, Pressure};

/// `kIOPSACPowerValue`, `kIOPSBatteryPowerValue`, `kIOPSUPSPowerValue`.
pub const AC_POWER: &str = "AC Power";
pub const BATTERY_POWER: &str = "Battery Power";
pub const UPS_POWER: &str = "UPS Power";

/// One power source description from `IOPSGetPowerSourceDescription`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceInfo {
    /// `Type`: `InternalBattery`, `UPS`, ...
    pub kind: Option<String>,
    /// `Is Present`.
    pub present: Option<bool>,
    /// `Current Capacity` and `Max Capacity` (percent and 100 on current systems).
    pub current_capacity: Option<i64>,
    pub max_capacity: Option<i64>,
}

/// What the power sources say: the providing source type
/// (`IOPSGetProvidingPowerSourceType`) and each source.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PowerSources {
    pub providing: Option<String>,
    pub sources: Vec<SourceInfo>,
}

/// `OSThermalPressureLevel` from the `com.apple.system.thermalpressurelevel` notification
/// state. macOS numbers the levels nominal (0), moderate (1), heavy (2), trapping (3),
/// sleeping (4) (`<libkern/OSThermalNotification.h>`; iOS uses 0, 10, 20, ... instead).
pub fn thermal_pressure(level: u64) -> Pressure {
    match level {
        0 => Pressure::None,
        1 => Pressure::Moderate,
        _ => Pressure::Severe,
    }
}

/// macOS has no power mode slider an app can read; Low Power Mode is its battery saver.
pub fn observation(
    ps: &PowerSources,
    low_power_mode: bool,
    thermal_level: Option<u64>,
) -> PowerObservation {
    let internal: Vec<&SourceInfo> = ps
        .sources
        .iter()
        .filter(|s| s.kind.as_deref() == Some("InternalBattery") && s.present != Some(false))
        .collect();
    let source = match ps.providing.as_deref() {
        Some(AC_POWER) => PowerSource::Ac,
        // A desktop on a UPS's battery should save energy too.
        Some(BATTERY_POWER) | Some(UPS_POWER) => PowerSource::Battery,
        _ if internal.is_empty() => PowerSource::Ac,
        _ => PowerSource::Unknown,
    };
    let percents: Vec<i64> = internal
        .iter()
        .filter_map(|s| {
            let (current, max) = (s.current_capacity?, s.max_capacity?);
            (max > 0).then(|| (current * 100 / max).clamp(0, 100))
        })
        .collect();
    PowerObservation {
        source,
        battery_saver: low_power_mode,
        battery_percent: (!percents.is_empty())
            .then(|| (percents.iter().sum::<i64>() / percents.len() as i64) as u8),
        os_mode: OsPowerMode::Unknown,
        thermal: thermal_level.map_or(Pressure::None, thermal_pressure),
        memory: Pressure::None,
    }
}

/// Properties of the `AppleSmartBattery` registry entry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SmartBattery {
    /// `AppleRawCurrentCapacity`, in mAh (`CurrentCapacity` is a percentage on Apple silicon).
    pub raw_current_capacity_mah: Option<i64>,
    /// `Voltage`, in mV.
    pub voltage_mv: Option<i64>,
    /// `Amperage`, in mA, negative while discharging.
    pub amperage_ma: Option<i64>,
    /// `ExternalConnected`.
    pub external_connected: Option<bool>,
}

pub fn battery_reading(b: &SmartBattery) -> Option<BatteryReading> {
    let mah = b.raw_current_capacity_mah.filter(|&v| v >= 0)?;
    let mv = b.voltage_mv.filter(|&v| v > 0)?;
    Some(BatteryReading {
        capacity_mwh: u32::try_from(mah * mv / 1000).unwrap_or(u32::MAX),
        rate_mw: b
            .amperage_ma
            .map(|ma| (ma * mv / 1000).clamp(i32::MIN as i64, i32::MAX as i64) as i32),
        on_ac: b.external_connected.unwrap_or(false),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn internal(current: i64) -> SourceInfo {
        SourceInfo {
            kind: Some("InternalBattery".into()),
            present: Some(true),
            current_capacity: Some(current),
            max_capacity: Some(100),
        }
    }

    #[test]
    fn maps_power_sources() {
        let on_battery = PowerSources {
            providing: Some(BATTERY_POWER.into()),
            sources: vec![internal(64)],
        };
        let o = observation(&on_battery, false, Some(0));
        assert_eq!(
            (o.source, o.battery_percent, o.battery_saver, o.thermal),
            (PowerSource::Battery, Some(64), false, Pressure::None)
        );
        let plugged = PowerSources {
            providing: Some(AC_POWER.into()),
            ..on_battery.clone()
        };
        let o = observation(&plugged, true, Some(2));
        assert_eq!(
            (o.source, o.battery_saver, o.thermal),
            (PowerSource::Ac, true, Pressure::Severe)
        );
        // A desktop Mac without sources.
        let o = observation(&PowerSources::default(), false, None);
        assert_eq!((o.source, o.battery_percent), (PowerSource::Ac, None));
        // Sources but no providing type: can't tell.
        let unknown = PowerSources {
            providing: None,
            sources: vec![internal(10)],
        };
        assert_eq!(
            observation(&unknown, false, None).source,
            PowerSource::Unknown
        );
        let ups = PowerSources {
            providing: Some(UPS_POWER.into()),
            sources: vec![SourceInfo {
                kind: Some("UPS".into()),
                ..SourceInfo::default()
            }],
        };
        let o = observation(&ups, false, None);
        assert_eq!((o.source, o.battery_percent), (PowerSource::Battery, None));
    }

    #[test]
    fn maps_thermal_levels() {
        assert_eq!(thermal_pressure(0), Pressure::None);
        assert_eq!(thermal_pressure(1), Pressure::Moderate);
        for level in 2..=4 {
            assert_eq!(thermal_pressure(level), Pressure::Severe);
        }
    }

    #[test]
    fn reads_smart_battery_energy() {
        let b = SmartBattery {
            raw_current_capacity_mah: Some(4_000),
            voltage_mv: Some(12_500),
            amperage_ma: Some(-800),
            external_connected: Some(false),
        };
        assert_eq!(
            battery_reading(&b),
            Some(BatteryReading {
                capacity_mwh: 50_000,
                rate_mw: Some(-10_000),
                on_ac: false
            })
        );
        assert_eq!(
            battery_reading(&SmartBattery {
                voltage_mv: None,
                ..b
            }),
            None
        );
    }
}
