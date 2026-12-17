//! Energy counters through the Energy Metering Interface (`GUID_DEVICE_ENERGY_METER`).
//!
//! Windows exposes the processor's RAPL counters (and, on some SoCs, more rails) as EMI
//! devices that any user may read; PDH's "Energy Meter" counters are built on them. Each
//! device has one or more channels with cumulative energy in picowatt-hours, read on demand.
//! On the reference Ryzen 7840U there are eight devices: one with the package and core 0,
//! and one per other core. The wire format is parsed in `windows_map`.

use windows_sys::Win32::Foundation::GENERIC_READ;
use windows_sys::Win32::System::Power::{
    GUID_DEVICE_ENERGY_METER, IOCTL_EMI_GET_MEASUREMENT, IOCTL_EMI_GET_METADATA,
    IOCTL_EMI_GET_METADATA_SIZE, IOCTL_EMI_GET_VERSION,
};

use crate::energy::{EnergyChannel, EnergySource, Rail};
use crate::windows_device::{Device, interface_paths};
use crate::windows_map::{J_PER_PWH, MEASUREMENT_SIZE, parse_emi_measurement, parse_emi_metadata};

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
    // `EMI_VERSION` and `EMI_METADATA_SIZE`, filled completely or not used.
    let mut version = [0u8; 2];
    if device.ioctl_bytes(IOCTL_EMI_GET_VERSION, &mut version)? != version.len() {
        return None;
    }
    let mut size = [0u8; 4];
    if device.ioctl_bytes(IOCTL_EMI_GET_METADATA_SIZE, &mut size)? != size.len() {
        return None;
    }
    let size = u32::from_le_bytes(size) as usize;
    if size == 0 || size > 1 << 16 {
        return None;
    }
    let mut metadata = vec![0u8; size];
    let got = device.ioctl_bytes(IOCTL_EMI_GET_METADATA, &mut metadata)?;
    let channels = parse_emi_metadata(u16::from_le_bytes(version), &metadata[..got.min(size)])?;
    channels
        .iter()
        .any(|(_, pwh)| *pwh)
        .then_some(EmiDevice { device, channels })
}

impl EnergySource for EmiDevice {
    fn channels(&self) -> Vec<EnergyChannel> {
        self.channels
            .iter()
            .filter(|(_, pwh)| *pwh)
            .map(|(name, _)| EnergyChannel {
                name: name.clone(),
                rail: Rail::from_name(name),
                // The driver accumulates the hardware counters into a u64 of picowatt-hours,
                // which lasts thousands of years at laptop power.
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
        let values = parse_emi_measurement(&data[..got.min(data.len())], self.channels.len());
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
