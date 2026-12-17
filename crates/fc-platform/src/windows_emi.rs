//! Energy counters through the Energy Metering Interface (`GUID_DEVICE_ENERGY_METER`).
//!
//! Windows exposes the processor's RAPL counters (and, on some SoCs, more rails) as EMI
//! devices that any user may read; PDH's "Energy Meter" counters are built on them. Each
//! device has one or more channels with cumulative energy in picowatt-hours.

use windows_sys::Win32::Foundation::GENERIC_READ;
use windows_sys::Win32::System::Power::{
    EMI_VERSION_V1, EMI_VERSION_V2, EmiMeasurementUnitPicowattHours, GUID_DEVICE_ENERGY_METER,
    IOCTL_EMI_GET_MEASUREMENT, IOCTL_EMI_GET_METADATA, IOCTL_EMI_GET_METADATA_SIZE,
    IOCTL_EMI_GET_VERSION,
};

use crate::energy::{EnergyChannel, EnergySource, Rail};
use crate::windows_device::{Device, interface_paths};

/// Joules per picowatt-hour.
const J_PER_PWH: f64 = 3.6e-9;
/// Size of one `EMI_CHANNEL_MEASUREMENT_DATA`: energy and time, both `u64`.
const MEASUREMENT_SIZE: usize = 16;
/// `EMI_NAME_MAX` UTF-16 units of OEM and of model name.
const NAME_BYTES: usize = 32;

/// One EMI device and the channels it reports, in measurement order. Channels in a unit
/// other than picowatt-hours (none is defined today) are measured but left out.
struct EmiDevice {
    device: Device,
    /// Name, and whether the channel is in picowatt-hours.
    channels: Vec<(String, bool)>,
}

/// Every EMI device this user can open, ordered by channel name so reports are stable.
pub fn sources() -> Vec<Box<dyn EnergySource>> {
    let mut devices: Vec<EmiDevice> = interface_paths(&GUID_DEVICE_ENERGY_METER, 256)
        .iter()
        .filter_map(|p| open(p))
        .collect();
    devices.sort_by(|a, b| a.channels.cmp(&b.channels));
    devices
        .into_iter()
        .map(|d| Box::new(d) as Box<dyn EnergySource>)
        .collect()
}

fn open(path: &[u16]) -> Option<EmiDevice> {
    // The EMI IOCTLs require read access.
    let device = Device::open(path, GENERIC_READ)?;
    let mut version = [0u8; 2];
    device.ioctl_bytes(IOCTL_EMI_GET_VERSION, &mut version)?;
    let mut size = [0u8; 4];
    device.ioctl_bytes(IOCTL_EMI_GET_METADATA_SIZE, &mut size)?;
    let size = u32::from_le_bytes(size) as usize;
    if size == 0 || size > 1 << 16 {
        return None;
    }
    let mut metadata = vec![0u8; size];
    let got = device.ioctl_bytes(IOCTL_EMI_GET_METADATA, &mut metadata)?;
    let channels = parse_metadata(u16::from_le_bytes(version), &metadata[..got.min(size)])?;
    (!channels.is_empty()).then_some(EmiDevice { device, channels })
}

/// Channel names and units from `EMI_METADATA_V1` or `EMI_METADATA_V2`.
fn parse_metadata(version: u16, m: &[u8]) -> Option<Vec<(String, bool)>> {
    let u16_at = |at: usize| Some(u16::from_le_bytes(m.get(at..at + 2)?.try_into().ok()?));
    let i32_at = |at: usize| Some(i32::from_le_bytes(m.get(at..at + 4)?.try_into().ok()?));
    let name_at = |at: usize, bytes: usize| -> Option<String> {
        let raw = m.get(at..at + bytes)?;
        let units: Vec<u16> = raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .take_while(|&u| u != 0)
            .collect();
        Some(String::from_utf16_lossy(&units))
    };
    match u32::from(version) {
        EMI_VERSION_V1 => {
            // MeasurementUnit, HardwareOEM, HardwareModel, HardwareRevision,
            // MeteredHardwareNameSize, MeteredHardwareName.
            let unit = i32_at(0)?;
            let name_size = u16_at(4 + 2 * NAME_BYTES + 2)? as usize;
            let name = name_at(4 + 2 * NAME_BYTES + 4, name_size)?;
            Some(vec![(name, unit == EmiMeasurementUnitPicowattHours)])
        }
        EMI_VERSION_V2 => {
            // HardwareOEM, HardwareModel, HardwareRevision, ChannelCount, then variable-size
            // EMI_CHANNEL_V2 entries: MeasurementUnit, ChannelNameSize, ChannelName.
            let count = u16_at(2 * NAME_BYTES + 2)? as usize;
            let mut at = 2 * NAME_BYTES + 4;
            let mut channels = Vec::with_capacity(count);
            for _ in 0..count {
                let unit = i32_at(at)?;
                let name_size = u16_at(at + 4)? as usize;
                channels.push((
                    name_at(at + 6, name_size)?,
                    unit == EmiMeasurementUnitPicowattHours,
                ));
                at += 6 + name_size;
            }
            Some(channels)
        }
        _ => None,
    }
}

/// Cumulative energy per channel in picowatt-hours from `EMI_MEASUREMENT_DATA_V1`/`_V2`.
fn parse_measurement(data: &[u8], channels: usize) -> Vec<Option<u64>> {
    (0..channels)
        .map(|i| {
            let at = i * MEASUREMENT_SIZE;
            Some(u64::from_le_bytes(data.get(at..at + 8)?.try_into().ok()?))
        })
        .collect()
}

impl EnergySource for EmiDevice {
    fn channels(&self) -> Vec<EnergyChannel> {
        self.channels
            .iter()
            .filter(|(_, pwh)| *pwh)
            .map(|(name, _)| EnergyChannel {
                name: name.clone(),
                rail: Rail::from_name(name),
                // A u64 of picowatt-hours lasts thousands of years at laptop power.
                wraps_at_joules: None,
            })
            .collect()
    }

    fn read(&self, out: &mut Vec<Option<f64>>) {
        let mut data = vec![0u8; self.channels.len() * MEASUREMENT_SIZE];
        let got = self
            .device
            .ioctl_bytes(IOCTL_EMI_GET_MEASUREMENT, &mut data)
            .unwrap_or(0);
        let values = parse_measurement(&data[..got.min(data.len())], self.channels.len());
        for ((_, pwh), v) in self.channels.iter().zip(values) {
            if *pwh {
                out.push(v.map(|v| v as f64 * J_PER_PWH));
            }
        }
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

    #[test]
    fn parses_v2_metadata() {
        // As this machine's AMD Ryzen 7840U reports it: one device with two channels.
        let mut m = utf16("Microsoft", NAME_BYTES);
        m.extend(utf16("PPM", NAME_BYTES));
        m.extend(1u16.to_le_bytes());
        m.extend(2u16.to_le_bytes());
        for name in ["RAPL_Package0_PKG", "RAPL_Package0_Core0_CORE"] {
            let n = utf16(name, (name.len() + 1) * 2);
            m.extend(0i32.to_le_bytes());
            m.extend((n.len() as u16).to_le_bytes());
            m.extend(n);
        }
        assert_eq!(
            parse_metadata(2, &m).unwrap(),
            [
                ("RAPL_Package0_PKG".to_string(), true),
                ("RAPL_Package0_Core0_CORE".to_string(), true)
            ]
        );
        // Truncated metadata is rejected rather than misread.
        assert_eq!(parse_metadata(2, &m[..m.len() - 4]), None);
        assert_eq!(parse_metadata(3, &m), None);
    }

    #[test]
    fn parses_v1_metadata() {
        let mut m = 0i32.to_le_bytes().to_vec();
        m.extend(utf16("OEM", NAME_BYTES));
        m.extend(utf16("Model", NAME_BYTES));
        m.extend(1u16.to_le_bytes());
        let name = utf16("SoC", 8);
        m.extend((name.len() as u16).to_le_bytes());
        m.extend(name);
        assert_eq!(parse_metadata(1, &m).unwrap(), [("SoC".to_string(), true)]);
    }

    #[test]
    fn parses_measurements() {
        let mut d = Vec::new();
        for (energy, time) in [(79_105_178_583_333u64, 1u64), (8_587_025_012_500, 2)] {
            d.extend(energy.to_le_bytes());
            d.extend(time.to_le_bytes());
        }
        assert_eq!(
            parse_measurement(&d, 2),
            [Some(79_105_178_583_333), Some(8_587_025_012_500)]
        );
        assert_eq!(
            parse_measurement(&d[..16], 2),
            [Some(79_105_178_583_333), None]
        );
    }

    #[test]
    fn reads_this_machine_without_failing() {
        // Machines without EMI devices have no sources; otherwise counters only grow.
        let meter = crate::energy::EnergyMeter::from_sources(sources());
        let a = meter.read();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let b = meter.read();
        let used = meter.used(&a, &b);
        for (c, j) in meter.channels().iter().zip(&used.joules) {
            let j = j.unwrap_or_else(|| panic!("{} failed to read", c.name));
            assert!(j >= 0.0, "{}: {j} J", c.name);
        }
    }
}
