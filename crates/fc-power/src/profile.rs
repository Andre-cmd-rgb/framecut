//! Profiles and the pure decision function.

use crate::{OsPowerMode, PowerObservation, PowerSource, Pressure, UserOverride};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProfileKind {
    Battery,
    PluggedIn,
}

/// The highest preview quality the planner may choose. It still picks the cheapest verified
/// path that meets the deadline under this ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PreviewCeiling {
    /// Camera or generated proxy, at most the viewer's size.
    ProxyAtViewerSize,
    /// Originals at viewer size when the GPU decodes them in hardware and the user asks for
    /// full quality; otherwise proxies.
    OriginalsAtViewerSize,
}

/// Which background jobs may run. All of them run at low priority and stop when done.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BackgroundJobs {
    pub thumbnails_on_screen: bool,
    pub thumbnails_offscreen: bool,
    pub waveforms: bool,
    /// Proxies for project media that has no camera proxy.
    pub proxies: bool,
    /// Rendering timeline ranges into a cache in the background. Off in both profiles: a
    /// cached preview is offered for a selected range when a frame is at risk, never started
    /// just because power is available.
    pub render_cache: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GpuPreference {
    Integrated,
    /// Integrated by default; discrete only for jobs that measurably benefit.
    DiscreteWhenBeneficial,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExportPolicy {
    /// Offer to queue until plugged in. If the user insists, run with `threads`.
    OfferToQueue { threads: u16 },
    /// Run now with the hardware encoder where available, up to `threads` CPU threads.
    Run { threads: u16 },
}

/// Facts about the machine that budgets scale with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MachineInfo {
    pub physical_cores: u16,
    pub logical_cpus: u16,
}

impl MachineInfo {
    /// Logical CPUs from the standard library; physical cores estimated as half when SMT is
    /// likely. Platform adapters can supply exact numbers.
    pub fn detect() -> MachineInfo {
        let logical = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .min(u16::MAX as usize) as u16;
        MachineInfo {
            physical_cores: (logical / 2).max(1),
            logical_cpus: logical,
        }
    }
}

/// Everything other modules read from the policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PowerProfile {
    pub kind: ProfileKind,
    pub preview: PreviewCeiling,
    /// Upper bound per decoder session. Sessions use fewer when the job needs fewer: a
    /// hardware-decoded proxy needs one.
    pub decoder_threads: u16,
    /// Decoded-frame history and thumbnails.
    pub frame_cache_bytes: u64,
    pub background: BackgroundJobs,
    /// Worker threads for background jobs.
    pub background_threads: u16,
    pub gpu: GpuPreference,
    pub export: ExportPolicy,
    /// Thermal or memory pressure forced budgets down.
    pub constrained: bool,
}

impl PowerProfile {
    /// This profile without the work nobody waits for: while playback is at risk of dropping
    /// frames, only thumbnails on screen are still made.
    pub fn without_background(self) -> PowerProfile {
        PowerProfile {
            background: BackgroundJobs {
                thumbnails_on_screen: self.background.thumbnails_on_screen,
                thumbnails_offscreen: false,
                waveforms: false,
                proxies: false,
                render_cache: false,
            },
            ..self
        }
    }
}

const MIB: u64 = 1024 * 1024;

/// Decoder threads per session on battery and under severe pressure. [`crate::WorkBudget`]'s
/// lean total is built from it, so battery playback always fits.
pub(crate) const LEAN_DECODER_THREADS: u16 = 2;

/// The policy as a pure function, so it can be tested exhaustively.
pub fn decide(obs: &PowerObservation, user: UserOverride, machine: MachineInfo) -> PowerProfile {
    let on_battery = match user {
        UserOverride::AlwaysBattery => true,
        UserOverride::AlwaysPluggedIn => obs.battery_saver,
        UserOverride::Automatic => {
            obs.battery_saver
                || obs.source == PowerSource::Battery
                || obs.os_mode == OsPowerMode::BestEfficiency
        }
    };
    let cores = machine.physical_cores.max(1);

    let mut profile = if on_battery {
        PowerProfile {
            kind: ProfileKind::Battery,
            preview: PreviewCeiling::ProxyAtViewerSize,
            decoder_threads: cores.min(LEAN_DECODER_THREADS),
            frame_cache_bytes: 256 * MIB,
            background: BackgroundJobs {
                thumbnails_on_screen: true,
                thumbnails_offscreen: false,
                waveforms: false,
                proxies: false,
                render_cache: false,
            },
            background_threads: 1,
            gpu: GpuPreference::Integrated,
            export: ExportPolicy::OfferToQueue {
                threads: cores.min(2),
            },
            constrained: false,
        }
    } else {
        PowerProfile {
            kind: ProfileKind::PluggedIn,
            preview: PreviewCeiling::OriginalsAtViewerSize,
            // Physical cores, not SMT siblings: extra hyperthreads rarely shorten a decode
            // enough to pay for their energy.
            decoder_threads: cores,
            frame_cache_bytes: 512 * MIB,
            background: BackgroundJobs {
                thumbnails_on_screen: true,
                thumbnails_offscreen: true,
                waveforms: true,
                proxies: true,
                render_cache: false,
            },
            background_threads: (cores / 4).max(1),
            gpu: GpuPreference::DiscreteWhenBeneficial,
            export: ExportPolicy::Run { threads: cores },
            constrained: false,
        }
    };

    let pressure = obs.thermal.max(obs.memory);
    if pressure >= Pressure::Moderate {
        profile.constrained = true;
        profile.background.thumbnails_offscreen = false;
        profile.background.render_cache = false;
        profile.background_threads = 1;
        if obs.memory >= Pressure::Moderate {
            profile.frame_cache_bytes = profile.frame_cache_bytes.min(128 * MIB);
        }
    }
    if pressure == Pressure::Severe {
        profile.preview = PreviewCeiling::ProxyAtViewerSize;
        profile.background.proxies = false;
        profile.background.waveforms = false;
        profile.decoder_threads = profile.decoder_threads.min(LEAN_DECODER_THREADS);
    }
    profile
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAPTOP: MachineInfo = MachineInfo {
        physical_cores: 8,
        logical_cpus: 16,
    };

    fn obs(source: PowerSource) -> PowerObservation {
        PowerObservation {
            source,
            ..PowerObservation::DESKTOP
        }
    }

    #[test]
    fn at_risk_playback_leaves_only_thumbnails_on_screen() {
        let full = decide(&obs(PowerSource::Ac), UserOverride::Automatic, LAPTOP);
        assert!(full.background.waveforms && full.background.thumbnails_offscreen);
        let lean = full.without_background();
        assert_eq!(
            lean.background,
            BackgroundJobs {
                thumbnails_on_screen: true,
                thumbnails_offscreen: false,
                waveforms: false,
                proxies: false,
                render_cache: false,
            }
        );
        // Nothing else changes: playback keeps its decoders.
        assert_eq!(
            PowerProfile {
                background: full.background,
                ..lean
            },
            full
        );
    }

    #[test]
    fn battery_is_lean() {
        let p = decide(&obs(PowerSource::Battery), UserOverride::Automatic, LAPTOP);
        assert_eq!(p.kind, ProfileKind::Battery);
        assert_eq!(p.preview, PreviewCeiling::ProxyAtViewerSize);
        assert_eq!(p.decoder_threads, 2);
        assert!(!p.background.proxies && !p.background.render_cache);
        assert!(matches!(p.export, ExportPolicy::OfferToQueue { .. }));
        assert_eq!(p.gpu, GpuPreference::Integrated);
    }

    #[test]
    fn plugged_in_is_faster_but_bounded() {
        let p = decide(&obs(PowerSource::Ac), UserOverride::Automatic, LAPTOP);
        assert_eq!(p.kind, ProfileKind::PluggedIn);
        // Never more than physical cores, and background work stays small.
        assert_eq!(p.decoder_threads, 8);
        assert_eq!(p.background_threads, 2);
        assert_eq!(p.export, ExportPolicy::Run { threads: 8 });
        assert_eq!(p.gpu, GpuPreference::DiscreteWhenBeneficial);
        // Only the background work the plan lists: proxies, thumbnails, waveforms.
        assert!(
            p.background.proxies && p.background.thumbnails_offscreen && p.background.waveforms
        );
        assert!(!p.background.render_cache);
    }

    #[test]
    fn desktop_and_unknown_are_plugged_in() {
        for source in [PowerSource::Ac, PowerSource::Unknown] {
            assert_eq!(
                decide(&obs(source), UserOverride::Automatic, LAPTOP).kind,
                ProfileKind::PluggedIn
            );
        }
    }

    #[test]
    fn battery_saver_wins_over_everything() {
        let o = PowerObservation {
            battery_saver: true,
            ..obs(PowerSource::Ac)
        };
        for user in [
            UserOverride::Automatic,
            UserOverride::AlwaysPluggedIn,
            UserOverride::AlwaysBattery,
        ] {
            assert_eq!(
                decide(&o, user, LAPTOP).kind,
                ProfileKind::Battery,
                "{user:?}"
            );
        }
    }

    #[test]
    fn efficiency_mode_and_overrides() {
        let o = PowerObservation {
            os_mode: OsPowerMode::BestEfficiency,
            ..obs(PowerSource::Ac)
        };
        assert_eq!(
            decide(&o, UserOverride::Automatic, LAPTOP).kind,
            ProfileKind::Battery
        );
        assert_eq!(
            decide(&o, UserOverride::AlwaysPluggedIn, LAPTOP).kind,
            ProfileKind::PluggedIn
        );
        assert_eq!(
            decide(&obs(PowerSource::Ac), UserOverride::AlwaysBattery, LAPTOP).kind,
            ProfileKind::Battery
        );
    }

    #[test]
    fn pressure_reduces_budgets() {
        let hot = PowerObservation {
            thermal: Pressure::Severe,
            ..obs(PowerSource::Ac)
        };
        let p = decide(&hot, UserOverride::Automatic, LAPTOP);
        assert!(p.constrained);
        assert_eq!(p.preview, PreviewCeiling::ProxyAtViewerSize);
        assert!(!p.background.proxies);
        assert_eq!(p.decoder_threads, 2);

        let tight = PowerObservation {
            memory: Pressure::Moderate,
            ..obs(PowerSource::Ac)
        };
        assert_eq!(
            decide(&tight, UserOverride::Automatic, LAPTOP).frame_cache_bytes,
            128 * MIB
        );
    }

    #[test]
    fn tiny_machines_get_at_least_one_thread() {
        let one = MachineInfo {
            physical_cores: 1,
            logical_cpus: 1,
        };
        for source in [PowerSource::Ac, PowerSource::Battery] {
            let p = decide(&obs(source), UserOverride::Automatic, one);
            assert!(p.decoder_threads >= 1 && p.background_threads >= 1);
        }
    }
}
