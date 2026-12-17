//! Parsing and mapping for the Windows adapter, from plain bytes and flags, so the tests run
//! on every platform: the Energy Metering Interface's wire format (`emi.h`) and the memory
//! pressure states (`windows_memory`).

use fc_power::Pressure;

// --- Energy Metering Interface -------------------------------------------------------------

/// `EMI_VERSION_V1` and `EMI_VERSION_V2`, as `IOCTL_EMI_GET_VERSION` reports them.
pub const EMI_VERSION_V1: u16 = 1;
pub const EMI_VERSION_V2: u16 = 2;
/// `EmiMeasurementUnitPicowattHours`, the only unit `emi.h` defines.
pub const UNIT_PICOWATT_HOURS: i32 = 0;
/// Joules per picowatt-hour.
pub const J_PER_PWH: f64 = 3.6e-9;

/// `EMI_NAME_MAX` UTF-16 units of `HardwareOEM` and of `HardwareModel`.
const NAME_BYTES: usize = 32;
/// `EMI_METADATA_V1`: `MeasurementUnit` (i32), `HardwareOEM`, `HardwareModel`,
/// `HardwareRevision` (u16), `MeteredHardwareNameSize` (u16, bytes), `MeteredHardwareName`.
pub const V1_UNIT: usize = 0;
pub const V1_NAME_SIZE: usize = 4 + 2 * NAME_BYTES + 2;
pub const V1_NAME: usize = V1_NAME_SIZE + 2;
/// `EMI_METADATA_V2`: `HardwareOEM`, `HardwareModel`, `HardwareRevision` (u16),
/// `ChannelCount` (u16), then the `EMI_CHANNEL_V2` entries.
pub const V2_CHANNEL_COUNT: usize = 2 * NAME_BYTES + 2;
pub const V2_CHANNELS: usize = V2_CHANNEL_COUNT + 2;
/// `EMI_CHANNEL_V2`: `MeasurementUnit` (i32), `ChannelNameSize` (u16, bytes), `ChannelName`.
/// The next channel starts right after the name (`EMI_CHANNEL_V2_NEXT_CHANNEL`), so entries
/// after the first are not 4-byte aligned; the parser reads bytes, never structs.
pub const CHANNEL_NAME_SIZE: usize = 4;
pub const CHANNEL_NAME: usize = 6;
/// `EMI_CHANNEL_MEASUREMENT_DATA` (and `EMI_MEASUREMENT_DATA_V1`): `AbsoluteEnergy` and
/// `AbsoluteTime` (100 ns units since boot), both u64.
pub const MEASUREMENT_SIZE: usize = 16;

/// Channel names, and whether each is in picowatt-hours, from `EMI_METADATA_V1` or
/// `EMI_METADATA_V2`. `None` for another version or metadata that ends early.
pub fn parse_emi_metadata(version: u16, m: &[u8]) -> Option<Vec<(String, bool)>> {
    let u16_at = |at: usize| Some(u16::from_le_bytes(m.get(at..at + 2)?.try_into().ok()?));
    let i32_at = |at: usize| Some(i32::from_le_bytes(m.get(at..at + 4)?.try_into().ok()?));
    let name_at = |at: usize, bytes: usize| -> Option<String> {
        let raw = m.get(at..at.checked_add(bytes)?)?;
        let units: Vec<u16> = raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .take_while(|&u| u != 0)
            .collect();
        Some(String::from_utf16_lossy(&units))
    };
    match version {
        EMI_VERSION_V1 => {
            let unit = i32_at(V1_UNIT)?;
            let name_size = usize::from(u16_at(V1_NAME_SIZE)?);
            let name = name_at(V1_NAME, name_size)?;
            Some(vec![(name, unit == UNIT_PICOWATT_HOURS)])
        }
        EMI_VERSION_V2 => {
            let count = usize::from(u16_at(V2_CHANNEL_COUNT)?);
            let mut at = V2_CHANNELS;
            let mut channels = Vec::with_capacity(count);
            for _ in 0..count {
                let unit = i32_at(at)?;
                let name_size = usize::from(u16_at(at + CHANNEL_NAME_SIZE)?);
                channels.push((
                    name_at(at + CHANNEL_NAME, name_size)?,
                    unit == UNIT_PICOWATT_HOURS,
                ));
                at += CHANNEL_NAME + name_size;
            }
            Some(channels)
        }
        _ => None,
    }
}

/// `AbsoluteEnergy` per channel, in picowatt-hours, from `EMI_MEASUREMENT_DATA_V1` (one
/// channel) or `EMI_MEASUREMENT_DATA_V2` (one entry per channel). `None` for channels the
/// data doesn't reach.
pub fn parse_emi_measurement(data: &[u8], channels: usize) -> Vec<Option<u64>> {
    (0..channels)
        .map(|i| {
            let at = i * MEASUREMENT_SIZE;
            Some(u64::from_le_bytes(data.get(at..at + 8)?.try_into().ok()?))
        })
        .collect()
}

// --- Memory pressure -----------------------------------------------------------------------

/// A memory resource notification object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// Available memory is below the low threshold.
    Low,
    /// Available memory is above the high threshold.
    High,
}

/// The pressure when watching starts, from whether each object is signaled.
pub fn initial_pressure(low: bool, high: bool) -> Pressure {
    if low {
        Pressure::Severe
    } else if high {
        Pressure::None
    } else {
        Pressure::Moderate
    }
}

/// The objects that would change `state`. An object can only be waited on while it is
/// unsignaled, never for becoming unsignaled, so a state waits only for the objects that
/// were unsignaled when it was entered, and leaving the high or low band is noticed only when
/// the other band is reached (hysteresis).
pub fn waits_for(state: Pressure) -> &'static [Signal] {
    match state {
        Pressure::None => &[Signal::Low],
        Pressure::Moderate => &[Signal::Low, Signal::High],
        Pressure::Severe => &[Signal::High],
    }
}

/// The pressure after `signal` fired.
pub fn pressure_after(signal: Signal) -> Pressure {
    match signal {
        Signal::Low => Pressure::Severe,
        Signal::High => Pressure::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(s: &str, bytes: usize) -> Vec<u8> {
        let mut v: Vec<u8> = s
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        v.resize(bytes, 0);
        v
    }

    fn v2_header(channels: u16) -> Vec<u8> {
        let mut m = utf16("Microsoft", NAME_BYTES);
        m.extend(utf16("PPM", NAME_BYTES));
        m.extend(1u16.to_le_bytes());
        m.extend(channels.to_le_bytes());
        assert_eq!(m.len(), V2_CHANNELS);
        m
    }

    fn v2_channel(m: &mut Vec<u8>, unit: i32, name: &str) {
        let n = utf16(name, (name.len() + 1) * 2);
        m.extend(unit.to_le_bytes());
        m.extend((n.len() as u16).to_le_bytes());
        m.extend(n);
    }

    #[test]
    fn parses_v2_metadata() {
        // As this machine's Ryzen 7840U reports it: one device with the package and core 0,
        // and one device per other core. The second entry starts at an offset that isn't
        // 4-byte aligned (68 + 6 + 36 = 110).
        let mut m = v2_header(2);
        v2_channel(&mut m, UNIT_PICOWATT_HOURS, "RAPL_Package0_PKG");
        v2_channel(&mut m, UNIT_PICOWATT_HOURS, "RAPL_Package0_Core0_CORE");
        assert_eq!(
            parse_emi_metadata(EMI_VERSION_V2, &m).unwrap(),
            [
                ("RAPL_Package0_PKG".to_string(), true),
                ("RAPL_Package0_Core0_CORE".to_string(), true)
            ]
        );
        // Metadata that ends early is rejected rather than misread; so is a later version.
        for cut in [1, 4, m.len() - V2_CHANNEL_COUNT] {
            assert_eq!(
                parse_emi_metadata(EMI_VERSION_V2, &m[..m.len() - cut]),
                None
            );
        }
        assert_eq!(parse_emi_metadata(3, &m), None);
        assert_eq!(parse_emi_metadata(0, &m), None);
    }

    #[test]
    fn v2_channels_in_other_units_are_marked() {
        let mut m = v2_header(2);
        v2_channel(&mut m, 7, "Future unit");
        v2_channel(&mut m, UNIT_PICOWATT_HOURS, "SYS");
        assert_eq!(
            parse_emi_metadata(EMI_VERSION_V2, &m).unwrap(),
            [
                ("Future unit".to_string(), false),
                ("SYS".to_string(), true)
            ]
        );
        // No channels at all.
        assert_eq!(
            parse_emi_metadata(EMI_VERSION_V2, &v2_header(0)),
            Some(vec![])
        );
        // A name size past the end of the buffer.
        let mut m = v2_header(1);
        m.extend(0i32.to_le_bytes());
        m.extend(u16::MAX.to_le_bytes());
        m.extend(utf16("X", 4));
        assert_eq!(parse_emi_metadata(EMI_VERSION_V2, &m), None);
    }

    #[test]
    fn parses_v1_metadata() {
        let mut m = UNIT_PICOWATT_HOURS.to_le_bytes().to_vec();
        m.extend(utf16("OEM", NAME_BYTES));
        m.extend(utf16("Model", NAME_BYTES));
        m.extend(1u16.to_le_bytes());
        assert_eq!(m.len(), V1_NAME_SIZE);
        let name = utf16("SoC", 8);
        m.extend((name.len() as u16).to_le_bytes());
        m.extend(name);
        assert_eq!(
            parse_emi_metadata(EMI_VERSION_V1, &m).unwrap(),
            [("SoC".to_string(), true)]
        );
        assert_eq!(parse_emi_metadata(EMI_VERSION_V1, &m[..m.len() - 2]), None);
        assert_eq!(parse_emi_metadata(EMI_VERSION_V1, &m[..V1_NAME_SIZE]), None);
        m[..4].copy_from_slice(&1i32.to_le_bytes());
        assert_eq!(
            parse_emi_metadata(EMI_VERSION_V1, &m).unwrap(),
            [("SoC".to_string(), false)]
        );
    }

    #[test]
    fn parses_measurements() {
        // Energy in picowatt-hours and time in 100 ns units, as read on this machine.
        let mut d = Vec::new();
        for (energy, time) in [
            (91_771_298_400_000u64, 218_629_276_263u64),
            (5_466_053_195_833, 218_629_276_263),
        ] {
            d.extend(energy.to_le_bytes());
            d.extend(time.to_le_bytes());
        }
        assert_eq!(
            parse_emi_measurement(&d, 2),
            [Some(91_771_298_400_000), Some(5_466_053_195_833)]
        );
        // V1 is one entry of the same layout.
        assert_eq!(
            parse_emi_measurement(&d[..MEASUREMENT_SIZE], 1),
            [Some(91_771_298_400_000)]
        );
        assert_eq!(
            parse_emi_measurement(&d[..MEASUREMENT_SIZE + 4], 2),
            [Some(91_771_298_400_000), None]
        );
        assert_eq!(parse_emi_measurement(&[], 1), [None]);
        // 91.77 Wh.
        let joules = 91_771_298_400_000f64 * J_PER_PWH;
        assert!((joules - 91.771_298_4 * 3600.0).abs() < 1e-6, "{joules}");
    }

    /// The offsets above against the Windows SDK's structures (from windows-sys).
    #[cfg(windows)]
    #[test]
    fn layouts_match_the_windows_sdk() {
        use std::mem::{offset_of, size_of};
        use windows_sys::Win32::System::Power as sdk;
        assert_eq!(u32::from(EMI_VERSION_V1), sdk::EMI_VERSION_V1);
        assert_eq!(u32::from(EMI_VERSION_V2), sdk::EMI_VERSION_V2);
        assert_eq!(UNIT_PICOWATT_HOURS, sdk::EmiMeasurementUnitPicowattHours);
        assert_eq!(NAME_BYTES, 2 * sdk::EMI_NAME_MAX as usize);
        assert_eq!(size_of::<sdk::EMI_VERSION>(), 2);
        assert_eq!(size_of::<sdk::EMI_METADATA_SIZE>(), 4);
        assert_eq!(offset_of!(sdk::EMI_METADATA_V1, MeasurementUnit), V1_UNIT);
        assert_eq!(
            offset_of!(sdk::EMI_METADATA_V1, MeteredHardwareNameSize),
            V1_NAME_SIZE
        );
        assert_eq!(
            offset_of!(sdk::EMI_METADATA_V1, MeteredHardwareName),
            V1_NAME
        );
        assert_eq!(
            offset_of!(sdk::EMI_METADATA_V2, ChannelCount),
            V2_CHANNEL_COUNT
        );
        assert_eq!(offset_of!(sdk::EMI_METADATA_V2, Channels), V2_CHANNELS);
        assert_eq!(
            offset_of!(sdk::EMI_CHANNEL_V2, ChannelNameSize),
            CHANNEL_NAME_SIZE
        );
        assert_eq!(offset_of!(sdk::EMI_CHANNEL_V2, ChannelName), CHANNEL_NAME);
        assert_eq!(
            size_of::<sdk::EMI_CHANNEL_MEASUREMENT_DATA>(),
            MEASUREMENT_SIZE
        );
        assert_eq!(
            offset_of!(sdk::EMI_CHANNEL_MEASUREMENT_DATA, AbsoluteTime),
            8
        );
    }

    #[test]
    fn maps_memory_conditions_with_hysteresis() {
        assert_eq!(initial_pressure(true, false), Pressure::Severe);
        assert_eq!(initial_pressure(false, true), Pressure::None);
        assert_eq!(initial_pressure(false, false), Pressure::Moderate);
        // Both at once can only be a race between the two queries; low wins, and the wait
        // for high (signaled) corrects it right away.
        assert_eq!(initial_pressure(true, true), Pressure::Severe);
        // Each state waits only for the condition that would change it, never for the one
        // that put it there (that would spin while it stays signaled).
        for signal in [Signal::Low, Signal::High] {
            let state = pressure_after(signal);
            assert!(!waits_for(state).contains(&signal), "{signal:?}");
            assert!(waits_for(state).iter().all(|&s| pressure_after(s) != state));
        }
        assert_eq!(waits_for(Pressure::Moderate), [Signal::Low, Signal::High]);
        assert_eq!(pressure_after(Signal::Low), Pressure::Severe);
        assert_eq!(pressure_after(Signal::High), Pressure::None);
    }
}
