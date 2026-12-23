//! What to export and with which machine budget.

use std::fs::File;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};

use fc_core::{Rounding, Time, TimeBase};
use fc_media::{EncodePreferences, ProviderRegistry, WriterSpec};
use fc_playback::SourceResolver;
use fc_power::{DECODE_THREADS_MAX, ExportPolicy, PowerProfile};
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
    /// Replace an existing file at `output` (only after the new one validated, and never a
    /// file of the project).
    pub overwrite: bool,
    /// Asked right before `overwrite` replaces the file at `output`, which may be hours after
    /// the start. `None` replaces whatever is there by then.
    pub may_replace: Option<MayReplace>,
    /// When `output` can't be had once the film is finished (another program took the name,
    /// or the file there may not be replaced), publish it as `film (2).mp4`, `film (3).mp4`...
    /// and say so in the report's warnings, instead of failing and losing the work. Nothing is
    /// ever replaced under such a name. A name taken before the start is no problem then
    /// either.
    pub or_next_name: bool,
    /// Every file of the project, which the export must never replace: all media (used in
    /// this sequence or not) and their proxies, LUTs, the project file and its backups. The
    /// files the sequence uses are protected too without being listed. Compared by identity,
    /// so any spelling of one of them (another case, a short name, a link) is refused.
    pub protected: Vec<PathBuf>,
    /// Another file description than the preset's, for measurements and tests (a small picture
    /// exports faster). `None` for deliveries.
    pub format: Option<WriterSpec>,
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
            may_replace: None,
            or_next_name: false,
            protected: Vec::new(),
            format: None,
        }
    }

    /// The file to write: the preset's at the sequence's frame rate.
    pub fn writer_spec(&self) -> WriterSpec {
        self.format
            .clone()
            .unwrap_or_else(|| self.preset.writer_spec(self.sequence.frame_rate()))
    }

    /// The whole sequence.
    pub fn whole(sequence: Arc<Sequence>, preset: Preset, output: impl Into<PathBuf>) -> ExportJob {
        let end = sequence.duration();
        ExportJob::new(sequence, Time::ZERO..end, preset, output)
    }

    /// Index of the first timeline frame and the number of output frames: the frames that
    /// start inside the range, exactly those playback shows
    /// ([`Sequence::frame_range`](fc_timeline::Sequence::frame_range)).
    pub fn frames(&self) -> (i64, u64) {
        let frames = self.sequence.frame_range(self.range.clone());
        (frames.start, (frames.end - frames.start) as u64)
    }

    /// Length of the output.
    pub fn duration(&self) -> Time {
        self.sequence
            .frame_rate()
            .time_of_frame(self.frames().1 as i64)
    }
}

/// Says whether a file may still be replaced (see [`ExportJob::may_replace`]). Called on the
/// export's thread.
#[derive(Clone)]
pub struct MayReplace(Arc<dyn Fn(&Path) -> bool + Send + Sync>);

impl MayReplace {
    pub fn new(ask: impl Fn(&Path) -> bool + Send + Sync + 'static) -> MayReplace {
        MayReplace(Arc::new(ask))
    }

    pub(crate) fn ask(&self, path: &Path) -> bool {
        (self.0)(path)
    }
}

impl std::fmt::Debug for MayReplace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MayReplace")
    }
}

/// What an export needs from the file system beyond the standard library, from the platform
/// adapter (wired at startup: `fc_platform`'s `create_held`, `release_hold`, `rename_checked`,
/// `remove_unused`, `user_on_machine`, `free_space`, `largest_file` and `FileId`).
#[derive(Debug, Clone, Copy)]
pub struct ExportFiles {
    /// Creates a file that must not exist yet (`AlreadyExists` otherwise) and returns it
    /// open. While it is open nobody may rename, replace or delete it, though it can still be
    /// opened by name to read and write: the writer reopens it by name and must reach it.
    pub create_held: fn(&Path) -> io::Result<File>,
    /// Ends the hold of a file from `create_held` at that path, so it can be renamed, and
    /// returns a handle on the same file for `rename`. Without a moment in between where
    /// `remove_unused` would take the file for unused.
    pub release: fn(File, &Path) -> io::Result<File>,
    /// `rename(file, from, to, replace)` moves the file `file` is open on (with every sharing
    /// mode, so it keeps nobody from renaming it) from `from` to `to`, and only that file: if
    /// `from` names another file by now, nothing moves (`NotFound`). It replaces a file at
    /// `to` only with `replace`; otherwise a taken name fails with `AlreadyExists`, even one
    /// taken at the last moment, and nothing is replaced.
    pub rename: fn(&File, &Path, &Path, bool) -> io::Result<()>,
    /// Whether two existing paths name one file, by identity rather than spelling (case,
    /// short names, links). An error when the file system can't tell.
    pub same_file: fn(&Path, &Path) -> io::Result<bool>,
    /// Deletes a file made by `create_held` unless some program still uses it, and returns
    /// whether it did. `Ok(false)` when it is in use, or when the system can't tell.
    pub remove_unused: fn(&Path) -> io::Result<bool>,
    /// A number for this user on this computer, which no other has. Temporary files carry it,
    /// so that only their maker removes leftovers: on a network or synchronized folder
    /// `remove_unused` may not see that another computer still writes one. `None` when
    /// unknown: leftovers then stay.
    pub maker: fn() -> Option<u64>,
    /// Bytes that can still be written to the volume of a folder. An error when unknown: the
    /// export then starts without checking.
    pub free_space: fn(&Path) -> io::Result<u64>,
    /// The most bytes one file in a folder can have, if its file system sets a limit (FAT32,
    /// just below 4 GiB). An error when unknown, as for `free_space`.
    pub largest_file: fn(&Path) -> io::Result<Option<u64>>,
}

impl ExportFiles {
    /// The standard library alone, for tests and tools: the file isn't held, renaming doesn't
    /// check which file it moves, renaming without replacing needs hard links (publishing
    /// fails where there are none), files are compared by the path links resolve to, leftovers
    /// are never removed and what a volume can take is unknown. The app passes the platform's.
    pub const PORTABLE: ExportFiles = ExportFiles {
        create_held: |path| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(path)
        },
        release: |held, path| {
            let file = File::open(path)?;
            drop(held);
            Ok(file)
        },
        rename: |_, from, to, replace| {
            if replace {
                return std::fs::rename(from, to);
            }
            // The new name is the file's once linked; the old one is removed when it can be
            // (an export removes a leftover itself).
            std::fs::hard_link(from, to)?;
            let _ = std::fs::remove_file(from);
            Ok(())
        },
        same_file: |a, b| Ok(std::fs::canonicalize(a)? == std::fs::canonicalize(b)?),
        remove_unused: |_| Ok(false),
        maker: || None,
        free_space: |_| Err(io::ErrorKind::Unsupported.into()),
        largest_file: |_| Err(io::ErrorKind::Unsupported.into()),
    };
}

/// The engine pieces and budgets an export runs with.
#[derive(Debug, Clone)]
pub struct ExportContext {
    pub providers: ProviderRegistry,
    /// Resolves each clip's original file and color setup.
    pub resolver: Arc<dyn SourceResolver>,
    /// File operations for the temporary file and publishing.
    pub files: ExportFiles,
    pub profile: PowerProfile,
    /// Encoders the user turned off, by name. Presets that need them fail clearly.
    pub excluded_encoders: Vec<String>,
    /// The part of the machine the export has while it runs, which may change. The profile
    /// alone decides what the encoder is opened with.
    pub share: ExportShare,
    /// A split of CPU threads to use instead of the profile's budget split by
    /// [`ExportThreads::split`] (for measurements). It stays, whatever `share` says.
    pub threads: Option<ExportThreads>,
}

impl ExportContext {
    /// Preferences for checking and opening encoders, within the profile's whole budget.
    /// An export narrows `max_threads` to its encode side ([`ExportThreads`]).
    pub fn encode_preferences(&self) -> EncodePreferences {
        EncodePreferences {
            max_threads: export_threads(&self.profile),
            excluded: self.excluded_encoders.clone(),
            ..Default::default()
        }
    }
}

/// CPU threads an export may use under `profile`, both sides of the pipeline together (see
/// [`ExportThreads`]).
pub fn export_threads(profile: &PowerProfile) -> u16 {
    match profile.export {
        ExportPolicy::Run { threads } | ExportPolicy::OfferToQueue { threads } => threads.max(1),
    }
}

/// What the two sides of an export have to do on the CPU, which decides how they share the
/// thread budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ExportWork {
    /// Some source in the range decodes in software (a format the GPU can't decode).
    pub software_decode: bool,
    /// The video encoder runs on the CPU.
    pub software_encode: bool,
}

/// How an export divides its CPU threads between the two sides of the pipeline, which run
/// at the same time: decoding on the export thread, and color conversion plus encoding on
/// the encode thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ExportThreads {
    /// Software decoding of the originals. A hardware decoder uses one thread whatever this
    /// says.
    pub decode: u16,
    /// Color conversion and software encoders. A hardware encoder needs one of its own.
    pub encode: u16,
}

impl ExportThreads {
    /// Shares `budget` threads between decoding and encoding by what each side has to do,
    /// each side at least one (so a budget of one runs both sides on one thread each).
    ///
    /// Measured with 4K exports to the HEVC master on a hardware encoder: when the sources
    /// decode in hardware (C128, H.264), conversion is the only CPU work and gets all but
    /// one thread; when they decode in software (C075, 10-bit 4:2:2 HEVC), decoding is the
    /// heavier side and gets five eighths (single runs bracket it: 6/2 and 3/5 both beat
    /// 8 + 8). A software encoder splits the budget evenly, which is not measured yet.
    ///
    /// Decoding gets at most [`DECODE_THREADS_MAX`], like any one decode session; on
    /// machines with that many cores the rest of its share stays unused.
    pub fn split(budget: u16, work: ExportWork) -> ExportThreads {
        let budget = budget.max(1);
        let encode = match work {
            ExportWork {
                software_decode: false,
                ..
            } => budget - 1,
            ExportWork {
                software_encode: true,
                ..
            } => budget.div_ceil(2),
            // In u32: three times a large budget doesn't fit in u16.
            _ => ((u32::from(budget) * 3 + 4) / 8) as u16,
        };
        let encode = encode.clamp(1, budget.saturating_sub(1).max(1));
        ExportThreads {
            decode: budget.saturating_sub(encode).clamp(1, DECODE_THREADS_MAX),
            encode,
        }
    }

    /// Both sides together, saturating at `u16::MAX`.
    pub fn total(self) -> u16 {
        self.decode.saturating_add(self.encode)
    }
}

/// The CPU threads an export has now, both sides of its pipeline together. Clones share the
/// number: whoever divides the machine between its work keeps one and changes it at any time,
/// before the export runs too, and the export follows with its next picture. What it writes
/// doesn't depend on it.
///
/// Fixed while they are open, whatever this says: the threads of a software encoder and of
/// software decoders. An encoder stays open for the whole film and a decoder for as long as the
/// film shows its file, so both are opened with at least what the profile allows: an export
/// that starts beside playback is as fast as any other once that stops. While they are too many
/// for what the export has now, its two sides take turns instead of running at the same time.
#[derive(Debug, Clone, Default)]
pub struct ExportShare(Arc<AtomicU16>);

impl ExportShare {
    /// Gives the export `threads` threads, at least one.
    pub fn set(&self, threads: u16) {
        self.0.store(threads.max(1), Ordering::Relaxed);
    }

    /// What it was given; `None` until then: the export uses what the profile allows.
    pub fn threads(&self) -> Option<u16> {
        match self.0.load(Ordering::Relaxed) {
            0 => None,
            n => Some(n),
        }
    }
}

/// How a running export divides its [`ExportShare`] between its sides.
#[derive(Debug, Clone)]
pub(crate) struct Division {
    share: ExportShare,
    work: ExportWork,
    /// What it was opened with.
    opened: ExportThreads,
    /// `opened` is what somebody measures: it stays.
    fixed: bool,
}

/// What both sides may use for the next picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Portion {
    /// The export's threads in all.
    pub total: u16,
    /// For the decoders opened from now on, and for converting pictures.
    pub threads: ExportThreads,
    /// One side waits while the other works.
    pub turns: bool,
}

impl Division {
    pub fn new(ctx: &ExportContext, work: ExportWork) -> Division {
        let opened = ctx
            .threads
            .unwrap_or_else(|| ExportThreads::split(export_threads(&ctx.profile), work));
        Division {
            share: ctx.share.clone(),
            work,
            opened,
            fixed: ctx.threads.is_some(),
        }
    }

    pub fn opened(&self) -> ExportThreads {
        self.opened
    }

    /// What it starts with, and keeps while nobody gives it a share.
    pub fn start(&self) -> Portion {
        Portion {
            total: self.opened.total(),
            threads: self.opened,
            turns: false,
        }
    }

    pub fn now(&self) -> Portion {
        let Some(total) = self.share.threads().filter(|_| !self.fixed) else {
            return self.start();
        };
        let mut threads = ExportThreads::split(total, self.work);
        if self.work.software_decode {
            threads.decode = threads.decode.max(self.opened.decode);
        }
        let encode = match self.work.software_encode {
            true => threads.encode.max(self.opened.encode),
            false => threads.encode,
        };
        // At the same time the sides use `both` threads, in turns those of the larger one. They
        // take turns when that is closer to what the export has: a thread too many is no reason
        // to leave half of them idle.
        let [both, larger] = [
            u32::from(threads.decode) + u32::from(encode),
            u32::from(threads.decode.max(encode)),
        ];
        Portion {
            total,
            threads,
            // Two sides are two threads at least, on the smallest share.
            turns: both + larger > 2 * u32::from(total.max(2)),
        }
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

    const WORK: [ExportWork; 4] = [
        ExportWork {
            software_decode: false,
            software_encode: false,
        },
        ExportWork {
            software_decode: true,
            software_encode: false,
        },
        ExportWork {
            software_decode: false,
            software_encode: true,
        },
        ExportWork {
            software_decode: true,
            software_encode: true,
        },
    ];

    #[test]
    fn decoding_and_encoding_share_one_budget() {
        // Every budget a machine could report, and the largest ones a u16 holds.
        for budget in (0..=256).chain(u16::MAX - 8..=u16::MAX) {
            for work in WORK {
                let s = ExportThreads::split(budget, work);
                assert!(s.decode >= 1 && s.encode >= 1, "{budget} {work:?}: {s:?}");
                assert!(s.decode <= DECODE_THREADS_MAX, "{budget} {work:?}: {s:?}");
                if s.decode < DECODE_THREADS_MAX {
                    assert_eq!(s.total(), budget.max(2), "{budget} {work:?}: {s:?}");
                } else {
                    assert!(s.total() <= budget, "{budget} {work:?}: {s:?}");
                }
                if !work.software_decode {
                    assert_eq!(s.decode, 1, "{budget} {work:?}: {s:?}");
                }
            }
        }
        // A 32-core machine: decoding stops at the cap, encoding keeps its share.
        assert_eq!(
            ExportThreads::split(32, WORK[1]),
            ExportThreads {
                decode: DECODE_THREADS_MAX,
                encode: 12
            }
        );
        assert_eq!(
            ExportThreads {
                decode: u16::MAX,
                encode: 1
            }
            .total(),
            u16::MAX
        );
        // The plugged-in budget of an 8-core machine, as measured.
        let split = |d, e| ExportThreads::split(8, WORK[usize::from(d) + 2 * usize::from(e)]);
        assert_eq!(
            split(false, false),
            ExportThreads {
                decode: 1,
                encode: 7
            }
        );
        assert_eq!(
            split(true, false),
            ExportThreads {
                decode: 5,
                encode: 3
            }
        );
        assert_eq!(
            split(true, true),
            ExportThreads {
                decode: 4,
                encode: 4
            }
        );
        // On battery (two threads) each side gets one.
        for work in WORK {
            assert_eq!(
                ExportThreads::split(2, work),
                ExportThreads {
                    decode: 1,
                    encode: 1
                }
            );
        }
    }

    #[test]
    fn a_running_export_divides_the_share_it_has_now() {
        let opened = ExportThreads::split(8, WORK[3]);
        let division = Division {
            share: ExportShare::default(),
            work: WORK[3],
            opened,
            fixed: false,
        };
        let now = |share: u16| {
            division.share.set(share);
            division.now()
        };
        // Nobody gave it a share: what it was opened with.
        assert_eq!(division.now(), division.start());
        assert_eq!(division.start().threads, opened);
        // The same share as the profile's budget is no change.
        assert_eq!(now(8), division.start());

        // The encoder and the decoders have 4 threads each whatever the export has: beside
        // playback the sides take turns, and with a thread less than all they don't. More than
        // they were opened with goes to the next decoders and to converting pictures.
        for (share, decode, encode, turns) in [
            (7, 4, 4, false),
            (5, 4, 3, true),
            (2, 4, 1, true),
            (1, 4, 1, true),
            (12, 6, 6, false),
        ] {
            let portion = Portion {
                total: share,
                threads: ExportThreads { decode, encode },
                turns,
            };
            assert_eq!(now(share), portion);
        }
        // Nothing at all is no share: an export always gets on.
        assert_eq!(now(0).total, 1);

        // Decoders and an encoder on the GPU have none that stay, so the sides never have to
        // take turns. Decoders on the CPU have, beside such an encoder too.
        for (work, share, decode, turns) in [
            (WORK[0], 1, 1, false),
            (WORK[0], 2, 1, false),
            (WORK[1], 2, 5, true),
            (WORK[1], 8, 5, false),
        ] {
            let division = Division {
                share: ExportShare::default(),
                work,
                opened: ExportThreads::split(8, work),
                fixed: false,
            };
            division.share.set(share);
            let portion = division.now();
            assert_eq!((portion.threads.decode, portion.turns), (decode, turns));
        }

        // A split somebody measures stays.
        let measured = Division {
            fixed: true,
            ..division
        };
        measured.share.set(1);
        assert_eq!(measured.now(), measured.start());
    }
}
