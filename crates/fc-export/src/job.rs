//! What to export and with which machine budget.

use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use fc_core::{Rounding, Time, TimeBase};
use fc_media::{EncodePreferences, ProviderRegistry};
use fc_playback::SourceResolver;
use fc_power::{ExportPolicy, PowerProfile};
use fc_timeline::Sequence;

use crate::Preset;

/// One export: an immutable snapshot of a sequence, a range on it, a preset and where the
/// file goes. Editing can continue on the live sequence while this runs.
#[derive(Debug, Clone)]
pub struct ExportJob {
    pub sequence: Arc<Sequence>,
    /// Timeline range. Both ends are moved to the nearest frame boundary of the sequence;
    /// the sequence's frame rate is the output frame rate.
    pub range: Range<Time>,
    pub preset: Preset,
    pub output: PathBuf,
    /// Replace an existing file at `output` (only after the new one validated).
    pub overwrite: bool,
}

impl ExportJob {
    pub fn new(
        sequence: Arc<Sequence>,
        range: Range<Time>,
        preset: Preset,
        output: impl Into<PathBuf>,
    ) -> ExportJob {
        ExportJob {
            sequence,
            range,
            preset,
            output: output.into(),
            overwrite: false,
        }
    }

    /// The whole sequence.
    pub fn whole(sequence: Arc<Sequence>, preset: Preset, output: impl Into<PathBuf>) -> ExportJob {
        let end = sequence.duration();
        ExportJob::new(sequence, Time::ZERO..end, preset, output)
    }

    /// Index of the first timeline frame and the number of output frames.
    pub fn frames(&self) -> (i64, u64) {
        let rate = self.sequence.frame_rate();
        let first = rate.frame_at(self.range.start, Rounding::Nearest);
        let end = rate.frame_at(self.range.end, Rounding::Nearest);
        (first, (end - first).max(0) as u64)
    }

    /// Length of the output.
    pub fn duration(&self) -> Time {
        self.sequence
            .frame_rate()
            .time_of_frame(self.frames().1 as i64)
    }
}

/// The engine pieces and budgets an export runs with.
#[derive(Debug, Clone)]
pub struct ExportContext {
    pub providers: ProviderRegistry,
    /// Resolves each clip's original file and color setup.
    pub resolver: Arc<dyn SourceResolver>,
    pub profile: PowerProfile,
    /// Encoders the user turned off, by name. Presets that need them fail clearly.
    pub excluded_encoders: Vec<String>,
}

impl ExportContext {
    pub fn encode_preferences(&self) -> EncodePreferences {
        EncodePreferences {
            max_threads: export_threads(&self.profile),
            excluded: self.excluded_encoders.clone(),
            ..Default::default()
        }
    }
}

/// CPU threads an export may use under `profile`. The two sides of the pipeline each stay
/// within it: software decoding on the export thread, and color conversion plus software
/// encoding on the encode thread. When both sides are CPU-bound (a format the GPU can't
/// decode, written with a software encoder), they run side by side.
pub fn export_threads(profile: &PowerProfile) -> u16 {
    match profile.export {
        ExportPolicy::Run { threads } | ExportPolicy::OfferToQueue { threads } => threads.max(1),
    }
}

/// The profile says to offer queueing the export until the machine is plugged in. The
/// export still runs (with the smaller budget) if the user starts it anyway.
pub fn suggests_queueing(profile: &PowerProfile) -> bool {
    matches!(profile.export, ExportPolicy::OfferToQueue { .. })
}

/// Cancels a running export. Clones share the flag.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> CancelToken {
        CancelToken::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Index of the first audio sample of output frame `i`, rounded to the nearest sample. The
/// samples of frame `i` are `sample_at(i)..sample_at(i + 1)`, so chunks tile exactly.
pub(crate) fn sample_at(rate: fc_core::FrameRate, sample_rate: u32, i: i64) -> i64 {
    rate.time_of_frame(i)
        .to_ticks(TimeBase::new(1, sample_rate as i64), Rounding::Nearest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::FrameRate;
    use fc_power::{MachineInfo, PowerObservation, PowerSource, UserOverride, decide};

    #[test]
    fn audio_chunks_tile_without_drift() {
        let rate = FrameRate::new(24000, 1001);
        let mut total = 0;
        for i in 0..24_000 {
            let n = sample_at(rate, 48_000, i + 1) - sample_at(rate, 48_000, i);
            assert_eq!(n, 2002);
            total += n;
        }
        // 24000 frames at 24000/1001 fps are exactly 1001 s.
        assert_eq!(total, 1001 * 48_000);
        assert_eq!(sample_at(FrameRate::FPS_24, 48_000, 5), 10_000);
    }

    #[test]
    fn power_budget_comes_from_the_profile() {
        let machine = MachineInfo {
            physical_cores: 8,
            logical_cpus: 16,
        };
        let battery = decide(
            &PowerObservation {
                source: PowerSource::Battery,
                ..PowerObservation::DESKTOP
            },
            UserOverride::Automatic,
            machine,
        );
        let plugged = decide(&PowerObservation::DESKTOP, UserOverride::Automatic, machine);
        assert!(suggests_queueing(&battery));
        assert!(!suggests_queueing(&plugged));
        assert_eq!(export_threads(&battery), 2);
        assert_eq!(export_threads(&plugged), 8);
    }
}
