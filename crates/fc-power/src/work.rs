//! One CPU budget for all active work.
//!
//! Playback, export and background jobs (thumbnails, waveforms, proxies) run their own
//! threads. Sized from the profile each on its own, they add up past the machine when they run
//! together: an export alone may use every core, and playback beside it wants its own.
//! [`WorkBudget::split`] shares one total between them by priority instead:
//!
//! 1. Playback's presentation and audio threads ([`PLAYBACK_RESERVED`]), while playback runs.
//! 2. One thread per running session of playback and export, so neither ever stops.
//! 3. One worker for thumbnails and waveforms on screen, so they still appear beside
//!    playback or an export. Beside both, four threads in all are taken by 1 and 2: there they
//!    appear once playback stops.
//! 4. Playback's decoders, up to what they can use.
//! 5. Export, up to what it can use.
//! 6. More on-screen work, then other background jobs.
//!
//! While playback is at risk, export keeps only its floor and background work, on screen or
//! not, gets nothing until playback recovers.
//!
//! A hardware decoder or encoder counts as one CPU thread, the one that feeds it, whatever a
//! software session could use.
//!
//! The split is pure: a struct in, a struct out, no threads, state or clocks. The app asks
//! again when the profile, the running work or playback health changes, and hands each
//! consumer its share, which it applies at its next safe boundary: a job starting, an export's
//! next frame. Nothing polls.
//!
//! # What takes its share, and what doesn't
//!
//! - Thumbnails, waveforms and imports divide `on_screen` and `background` between them, by
//!   the jobs each has. An import always keeps one worker.
//! - A running export takes `export.threads` for both sides of its pipeline (see
//!   `ExportShare` in fc-export for what an open encoder or decoder can't change).
//! - Playback keeps the profile's `decoder_threads`: its share only says what is left for
//!   the others. Measured on four cores with 1440p ProRes decoded in software, playback
//!   beside other work dropped more frames with fewer decoder threads, not fewer frames. Its
//!   session and surface ceilings come from
//!   [`composition_limits`](crate::composition_limits).
//!
//! # What is measured
//!
//! On four cores without a GPU, 1440p ProRes at 24 fps (`fc-export`'s `film` test `beside`, on
//! request), six rounds in turn:
//!
//! - Beside five thumbnails at once, as many as the profile alone allows there, playback
//!   dropped up to two thirds of its frames; beside the one the split allows, none.
//! - Beside an export with a thread per core it dropped up to 11 of 120 frames and hitched;
//!   beside one with its floor, none. That export was up to a third slower meanwhile. Its
//!   decoders keep all their threads there: with one each it lost another quarter, and
//!   playback gained nothing (16 rounds in turn, no frame dropped in either).
//! - An export alone was as fast as before.
//!
//! That supports the order. [`PLAYBACK_RESERVED`], the lean total, one thread per physical core
//! and the per-session decode cap are still reasoned starting values. Replace them here, and
//! only here, once the bench has run beside an export on a laptop, plugged in and on battery.
//! [`WorkBudget`]'s fields are public so such a run can try other numbers.

use crate::profile::LEAN_DECODER_THREADS;
use crate::{ExportPolicy, MachineInfo, PowerProfile, ProfileKind};

/// Threads playback keeps for presenting frames and feeding audio while it runs, reserved
/// before any other work.
pub const PLAYBACK_RESERVED: u16 = 2;

/// Battery, and any profile under pressure, runs at most this many threads at once:
/// presentation, audio and battery playback's decoder threads. Plugged in runs one per
/// physical core and never fewer than this, so every budget has room for presentation,
/// audio, a decoder and one more job. On a one- or two-core machine those threads
/// time-share: the budget bounds how many run at once, not how many cores there are.
const LEAN_WORKERS: u16 = PLAYBACK_RESERVED + LEAN_DECODER_THREADS;

/// The most threads one software decode session gets, however many cores the machine has.
/// A frame-threaded decoder holds a decoder context and a picture per thread and adds a
/// frame of delay with each, and common decoders choose at most this many themselves and
/// warn above it. An unmeasured starting value: measure decode scaling on a machine with
/// more cores before changing it. An export's decode side gains no more past it.
pub const DECODE_THREADS_MAX: u16 = 16;

/// CPU threads all active work shares, and the most each consumer can use, under one
/// profile. Build it with [`WorkBudget::for_profile`].
///
/// The fields are public so a measurement can run with other numbers, the way an export can
/// run with its own thread split.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WorkBudget {
    /// Threads all active work shares, playback's reserved ones included.
    pub total: u16,
    /// The most threads one software decode session in playback uses: the profile's
    /// `decoder_threads`, at most [`DECODE_THREADS_MAX`].
    pub per_decode: u16,
    /// The most threads an export uses, both sides of its pipeline together: the profile's
    /// export threads.
    pub export: u16,
    /// The most workers for thumbnails and waveforms on screen and imports, all together: the
    /// profile's `decoder_threads`.
    pub on_screen: u16,
    /// The most workers for other background jobs: the profile's `background_threads`.
    pub background: u16,
}

/// What a consumer is running now, in sessions: decoders for playback, the decode and encode
/// sides for an export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Claim {
    /// Sessions on a hardware decoder or encoder, where the CPU only feeds it. Each counts as
    /// one thread.
    pub hardware: u16,
    /// Sessions doing their work on the CPU: software decoding, software encoding or color
    /// conversion. Each needs one thread and can use more.
    pub software: u16,
}

impl Claim {
    /// Hardware and software sessions together, saturating at `u16::MAX`.
    pub fn sessions(self) -> u16 {
        self.hardware.saturating_add(self.software)
    }
}

/// The work running or waiting right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct WorkDemand {
    /// Playback is playing or scrubbing, with these decode sessions working, the one the
    /// opener is priming included. Idle and ready sessions use no CPU and don't count. `None`
    /// while stopped or paused.
    pub playback: Option<Claim>,
    /// An export is running, with these sides. A side counts as hardware only when a hardware
    /// engine does all its work: an encode side that converts color on the CPU is software.
    /// An export that doesn't know its sides yet counts as one software side.
    pub export: Option<Claim>,
    /// Thumbnail and waveform jobs for what is on screen, and imports' probes, waiting or
    /// running.
    pub on_screen: u16,
    /// Other background jobs the profile allows (offscreen thumbnails, background waveforms,
    /// proxies), waiting or running.
    pub background: u16,
    /// Playback health is degraded (`PlaybackHealth::at_risk` in fc-playback). Ignored while
    /// playback is stopped, so a stale flag never holds back work on screen.
    pub playback_at_risk: bool,
}

/// One consumer's threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Share {
    /// Threads in all, one per hardware session included.
    pub threads: u16,
    /// Threads for each software session once hardware sessions have their one each: the
    /// rest split evenly, at least one. 0 without software sessions.
    pub per_software: u16,
}

/// Workers of a service with jobs for what is on screen and jobs in the background
/// (thumbnails, waveforms): how many it could use, or how many it may.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Workers {
    pub on_screen: u16,
    pub background: u16,
}

impl Workers {
    /// The most of each kind one service uses, however many jobs wait: it asks for no more.
    pub const MOST: u16 = 4;

    /// What a service takes when nobody else needs the machine: on-screen work in every
    /// profile, background work if the profile has it (`background`).
    pub fn alone(profile: &PowerProfile, background: bool) -> Workers {
        Workers {
            on_screen: profile.decoder_threads.clamp(1, Workers::MOST),
            background: match background {
                true => profile.background_threads.clamp(1, Workers::MOST),
                false => 0,
            },
        }
    }
}

/// The budget's split between the work in a [`WorkDemand`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct WorkShares {
    /// Presentation and audio, while playback runs.
    pub reserved: u16,
    /// Playback's decoders: hardware sessions one thread each, software sessions
    /// `per_software` each. The split is exact, so nothing granted goes unused.
    pub playback: Share,
    /// The export, both sides together. Export may divide the software part unevenly, such
    /// as giving the slower side the odd thread.
    pub export: Share,
    /// Workers for thumbnails and waveforms on screen and for imports.
    pub on_screen: u16,
    /// Workers for other background jobs.
    pub background: u16,
}

impl WorkShares {
    /// Threads granted in all. At most the budget's total, unless running playback and
    /// export need more than the total just for presentation, audio and one thread per
    /// session (a composited timeline and an export together on a small budget): then they
    /// get exactly that and nothing else runs.
    pub fn total(&self) -> u32 {
        u32::from(self.reserved)
            + u32::from(self.playback.threads)
            + u32::from(self.export.threads)
            + u32::from(self.on_screen)
            + u32::from(self.background)
    }
}

impl WorkBudget {
    /// The budget under `profile` on `machine`. Plugged in, one thread per physical core
    /// (SMT siblings rarely pay for their energy) and at least four; on battery or under
    /// pressure, four. Each consumer's ceiling is the one the profile already gives it,
    /// except that one decode session gets at most [`DECODE_THREADS_MAX`].
    pub fn for_profile(profile: &PowerProfile, machine: MachineInfo) -> WorkBudget {
        let cores = machine.physical_cores.max(1);
        let lean = profile.kind == ProfileKind::Battery || profile.constrained;
        let total = if lean {
            LEAN_WORKERS
        } else {
            cores.max(LEAN_WORKERS)
        };
        let export = match profile.export {
            ExportPolicy::Run { threads } | ExportPolicy::OfferToQueue { threads } => threads,
        };
        WorkBudget {
            total,
            per_decode: profile.decoder_threads.clamp(1, DECODE_THREADS_MAX),
            export: export.max(1),
            on_screen: profile.decoder_threads.max(1),
            background: profile.background_threads,
        }
    }

    /// Shares the budget between `demand`'s work by priority (see the module docs). Running
    /// playback and export always get at least one thread per session, and an export at
    /// least one in all; the total stays within [`total`](Self::total) whenever those floors
    /// fit (see [`WorkShares::total`]). Never panics, whatever the numbers.
    pub fn split(&self, demand: &WorkDemand) -> WorkShares {
        let at_risk = demand.playback_at_risk && demand.playback.is_some();
        let reserved = if demand.playback.is_some() {
            PLAYBACK_RESERVED
        } else {
            0
        };
        let play = demand.playback.unwrap_or_default();
        let export = demand.export.map(|e| {
            if e.sessions() == 0 {
                Claim {
                    hardware: 0,
                    software: 1,
                }
            } else {
                e
            }
        });

        let play_floor = u32::from(play.sessions());
        let export_floor = export.map_or(0, |e| u32::from(e.sessions()));
        let mut left =
            u32::from(self.total).saturating_sub(u32::from(reserved) + play_floor + export_floor);

        // One on-screen worker ahead of everybody's extra threads.
        let screen_want = if at_risk {
            0
        } else {
            u32::from(demand.on_screen.min(self.on_screen))
        };
        let screen_first = take(&mut left, screen_want.min(1));

        // Playback's decoders, up to what they can use, evenly between software sessions.
        let (hardware, software) = (u32::from(play.hardware), u32::from(play.software));
        let play_want = hardware + software * u32::from(self.per_decode.max(1));
        let extra = take(&mut left, play_want - play_floor);
        let per_extra = extra.checked_div(software).unwrap_or(0);
        left += extra - per_extra * software;
        let playback = Share {
            threads: narrow(play_floor + per_extra * software),
            per_software: if software == 0 {
                0
            } else {
                narrow(1 + per_extra)
            },
        };

        // The export, which keeps only its floor while playback is at risk.
        let export = export.map_or(Share::default(), |e| {
            let (hardware, software) = (u32::from(e.hardware), u32::from(e.software));
            let want = if software == 0 {
                export_floor
            } else {
                u32::from(self.export).max(export_floor)
            };
            let threads = export_floor
                + if at_risk {
                    0
                } else {
                    take(&mut left, want - export_floor)
                };
            Share {
                threads: narrow(threads),
                per_software: (threads - hardware)
                    .checked_div(software)
                    .map_or(0, |n| narrow(n.max(1))),
            }
        });

        let on_screen = screen_first + take(&mut left, screen_want - screen_first);
        let background = if at_risk {
            0
        } else {
            take(&mut left, u32::from(demand.background.min(self.background)))
        };

        WorkShares {
            reserved,
            playback,
            export,
            on_screen: narrow(on_screen),
            background: narrow(background),
        }
    }
}

/// Takes up to `want` from `left`.
fn take(left: &mut u32, want: u32) -> u32 {
    let got = want.min(*left);
    *left -= got;
    got
}

fn narrow(n: u32) -> u16 {
    u16::try_from(n).unwrap_or(u16::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PowerObservation, PowerSource, Pressure, UserOverride, decide};

    const LAPTOP: MachineInfo = MachineInfo {
        physical_cores: 8,
        logical_cpus: 16,
    };
    const ONE_CORE: MachineInfo = MachineInfo {
        physical_cores: 1,
        logical_cpus: 1,
    };
    const TWO_CORES: MachineInfo = MachineInfo {
        physical_cores: 2,
        logical_cpus: 4,
    };
    const SEVEN_CORES: MachineInfo = MachineInfo {
        physical_cores: 7,
        logical_cpus: 7,
    };
    const WORKSTATION: MachineInfo = MachineInfo {
        physical_cores: 32,
        logical_cpus: 64,
    };
    /// A platform that reported nothing.
    const NO_CORES: MachineInfo = MachineInfo {
        physical_cores: 0,
        logical_cpus: 0,
    };
    const SERVER: MachineInfo = MachineInfo {
        physical_cores: 256,
        logical_cpus: 512,
    };
    const MACHINES: [MachineInfo; 8] = [
        NO_CORES,
        ONE_CORE,
        TWO_CORES,
        MachineInfo {
            physical_cores: 4,
            logical_cpus: 8,
        },
        SEVEN_CORES,
        LAPTOP,
        WORKSTATION,
        SERVER,
    ];
    const PRESSURES: [Pressure; 3] = [Pressure::None, Pressure::Moderate, Pressure::Severe];

    fn profile(
        machine: MachineInfo,
        source: PowerSource,
        user: UserOverride,
        thermal: Pressure,
    ) -> PowerProfile {
        let obs = PowerObservation {
            source,
            thermal,
            ..PowerObservation::DESKTOP
        };
        decide(&obs, user, machine)
    }

    fn budget(machine: MachineInfo, source: PowerSource) -> WorkBudget {
        let p = profile(machine, source, UserOverride::Automatic, Pressure::None);
        WorkBudget::for_profile(&p, machine)
    }

    fn claim(hardware: u16, software: u16) -> Claim {
        Claim { hardware, software }
    }

    fn playing(c: Claim) -> WorkDemand {
        WorkDemand {
            playback: Some(c),
            ..WorkDemand::default()
        }
    }

    fn share(threads: u16, per_software: u16) -> Share {
        Share {
            threads,
            per_software,
        }
    }

    #[test]
    fn totals_and_ceilings_per_profile() {
        let ac = budget(LAPTOP, PowerSource::Ac);
        assert_eq!(
            ac,
            WorkBudget {
                total: 8,
                per_decode: 8,
                export: 8,
                on_screen: 8,
                background: 2,
            }
        );
        let battery = budget(LAPTOP, PowerSource::Battery);
        assert_eq!(
            battery,
            WorkBudget {
                total: 4,
                per_decode: 2,
                export: 2,
                on_screen: 2,
                background: 1,
            }
        );
        // Pressure plugged in runs as lean as battery, whichever pressure it is.
        for pressure in [Pressure::Moderate, Pressure::Severe] {
            let hot = profile(LAPTOP, PowerSource::Ac, UserOverride::Automatic, pressure);
            assert_eq!(WorkBudget::for_profile(&hot, LAPTOP).total, 4);
            let tight = decide(
                &PowerObservation {
                    memory: pressure,
                    ..PowerObservation::DESKTOP
                },
                UserOverride::Automatic,
                LAPTOP,
            );
            assert_eq!(WorkBudget::for_profile(&tight, LAPTOP).total, 4);
        }
    }

    #[test]
    fn user_overrides_choose_the_budget() {
        let forced_battery = profile(
            LAPTOP,
            PowerSource::Ac,
            UserOverride::AlwaysBattery,
            Pressure::None,
        );
        assert_eq!(
            WorkBudget::for_profile(&forced_battery, LAPTOP),
            budget(LAPTOP, PowerSource::Battery)
        );
        let forced_ac = profile(
            LAPTOP,
            PowerSource::Battery,
            UserOverride::AlwaysPluggedIn,
            Pressure::None,
        );
        assert_eq!(
            WorkBudget::for_profile(&forced_ac, LAPTOP),
            budget(LAPTOP, PowerSource::Ac)
        );
    }

    #[test]
    fn small_and_large_machines() {
        // Every budget fits presentation, audio, a decoder and one more job.
        for machine in [NO_CORES, ONE_CORE, TWO_CORES] {
            for source in [PowerSource::Ac, PowerSource::Battery] {
                let b = budget(machine, source);
                assert_eq!(b.total, 4, "{machine:?} {source:?}");
                assert!(b.per_decode >= 1 && b.export >= 1 && b.background >= 1);
            }
        }
        let one = budget(ONE_CORE, PowerSource::Battery);
        assert_eq!(one.per_decode, 1);
        let s = one.split(&WorkDemand {
            on_screen: 3,
            ..playing(claim(0, 1))
        });
        assert_eq!(
            s,
            WorkShares {
                reserved: 2,
                playback: share(1, 1),
                export: Share::default(),
                on_screen: 1,
                background: 0,
            }
        );

        // A dissolve and an export on one core: exactly one thread per session, nothing else.
        let crowded = WorkDemand {
            playback: Some(claim(0, 2)),
            export: Some(claim(1, 1)),
            on_screen: 2,
            background: 2,
            playback_at_risk: false,
        };
        let s = one.split(&crowded);
        assert_eq!(s.playback, share(2, 1));
        assert_eq!(s.export, share(2, 1));
        assert_eq!((s.on_screen, s.background), (0, 0));
        assert_eq!(s.total(), 6);

        // A workstation plugged in uses every physical core, on battery four. One decode
        // session gets at most 16 of them.
        let big = budget(WORKSTATION, PowerSource::Ac);
        assert_eq!((big.total, big.per_decode, big.export), (32, 16, 32));
        assert_eq!(big.background, 8);
        assert_eq!(budget(WORKSTATION, PowerSource::Battery).total, 4);
        let s = big.split(&WorkDemand {
            playback: Some(claim(1, 1)),
            export: Some(claim(1, 1)),
            on_screen: 4,
            background: 20,
            playback_at_risk: false,
        });
        // 2 reserved, floors 2 + 2, playback's software decoder takes 15 more (16 in all),
        // one on-screen worker, and the export the last 10.
        assert_eq!(s.playback, share(17, 16));
        assert_eq!(s.on_screen, 1);
        assert_eq!(s.export, share(12, 11));
        assert_eq!(s.background, 0);
        assert_eq!(s.total(), 32);
        // A lone software decode leaves the rest of a big machine idle rather than adding
        // threads that would mostly hold memory.
        for machine in [WORKSTATION, SERVER] {
            let s = budget(machine, PowerSource::Ac).split(&playing(claim(0, 1)));
            let most = DECODE_THREADS_MAX;
            assert_eq!(s.playback, share(most, most), "{machine:?}");
            assert_eq!(
                s.total(),
                u32::from(PLAYBACK_RESERVED + most),
                "{machine:?}"
            );
        }
        // Without playback the export takes what it can, after one on-screen worker.
        let s = big.split(&WorkDemand {
            export: Some(claim(1, 1)),
            on_screen: 4,
            background: 20,
            ..WorkDemand::default()
        });
        assert_eq!(s.export, share(32 - 1, 30));
        assert_eq!((s.on_screen, s.background), (1, 0));
    }

    #[test]
    fn playback_alone() {
        let ac = budget(LAPTOP, PowerSource::Ac);
        assert_eq!(
            ac.split(&playing(claim(0, 1))),
            WorkShares {
                reserved: 2,
                playback: share(6, 6),
                ..WorkShares::default()
            }
        );
        // Battery: today's two decoder threads.
        let battery = budget(LAPTOP, PowerSource::Battery);
        assert_eq!(battery.split(&playing(claim(0, 1))).playback, share(2, 2));
        // Two software sessions split evenly; an odd thread left over goes to other work.
        assert_eq!(ac.split(&playing(claim(0, 2))).playback, share(6, 3));
        let seven = budget(SEVEN_CORES, PowerSource::Ac);
        let s = seven.split(&WorkDemand {
            background: 1,
            ..playing(claim(0, 2))
        });
        assert_eq!(s.playback, share(4, 2));
        assert_eq!(s.background, 1);
        // Playing generated pictures only: presentation and audio, no decoder.
        let s = ac.split(&playing(Claim::default()));
        assert_eq!((s.reserved, s.playback), (2, Share::default()));
        // Nothing running, nothing granted.
        assert_eq!(ac.split(&WorkDemand::default()), WorkShares::default());
    }

    #[test]
    fn hardware_decode_counts_as_one() {
        let ac = budget(LAPTOP, PowerSource::Ac);
        assert_eq!(ac.split(&playing(claim(1, 0))).playback, share(1, 0));
        assert_eq!(ac.split(&playing(claim(2, 0))).playback, share(2, 0));
        // Beside a software session, the hardware one still takes one.
        assert_eq!(ac.split(&playing(claim(1, 1))).playback, share(6, 5));
        // An export with a hardware decoder and conversion on the CPU.
        let s = ac.split(&WorkDemand {
            export: Some(claim(1, 1)),
            ..WorkDemand::default()
        });
        assert_eq!(s.export, share(8, 7));
        // All hardware: one thread per side, however large the export ceiling.
        let s = ac.split(&WorkDemand {
            export: Some(claim(2, 0)),
            ..WorkDemand::default()
        });
        assert_eq!(s.export, share(2, 0));
        // So a hardware-decoded playback leaves the export most of the machine.
        let s = ac.split(&WorkDemand {
            playback: Some(claim(1, 0)),
            export: Some(claim(0, 2)),
            ..WorkDemand::default()
        });
        assert_eq!((s.playback.threads, s.export.threads), (1, 5));
    }

    #[test]
    fn playback_then_export_then_background() {
        let ac = budget(LAPTOP, PowerSource::Ac);
        let everything = WorkDemand {
            playback: Some(claim(0, 1)),
            export: Some(claim(0, 2)),
            on_screen: 2,
            background: 3,
            playback_at_risk: false,
        };
        // Work on screen gets on, however much playback's decoder could use.
        let s = ac.split(&everything);
        assert_eq!(s.playback, share(3, 3));
        assert_eq!(s.export, share(2, 1));
        assert_eq!((s.on_screen, s.background), (1, 0));
        assert_eq!(s.total(), 8);

        // A hardware decode leaves room: one on-screen worker, then the export.
        let s = ac.split(&WorkDemand {
            playback: Some(claim(1, 0)),
            ..everything
        });
        assert_eq!(s.playback, share(1, 0));
        assert_eq!(s.on_screen, 1);
        assert_eq!(s.export, share(4, 2));
        assert_eq!(s.background, 0);

        // Background waits for the export, on-screen work keeps one worker.
        let s = ac.split(&WorkDemand {
            playback: None,
            ..everything
        });
        assert_eq!(s.export, share(7, 3));
        assert_eq!((s.on_screen, s.background), (1, 0));

        // Background alone stays within its own ceiling.
        let s = ac.split(&WorkDemand {
            background: 5,
            ..WorkDemand::default()
        });
        assert_eq!(s.background, 2);
        assert_eq!(s.total(), 2);
    }

    #[test]
    fn at_risk_playback_stops_background_and_holds_export_at_its_floor() {
        let ac = budget(LAPTOP, PowerSource::Ac);
        let healthy = WorkDemand {
            playback: Some(claim(1, 0)),
            export: Some(claim(0, 2)),
            on_screen: 2,
            background: 3,
            playback_at_risk: false,
        };
        let at_risk = WorkDemand {
            playback_at_risk: true,
            ..healthy
        };
        let (h, r) = (ac.split(&healthy), ac.split(&at_risk));
        assert_eq!(h.export.threads, 4);
        assert_eq!(r.export, share(2, 1));
        assert_eq!((r.on_screen, r.background), (0, 0));
        assert!(r.playback.threads >= h.playback.threads);
        // An export without known sides still keeps one thread.
        let r = ac.split(&WorkDemand {
            export: Some(Claim::default()),
            ..at_risk
        });
        assert_eq!(r.export, share(1, 1));
        // A flag left over after playback stopped holds nothing back.
        let stopped = WorkDemand {
            playback: None,
            ..at_risk
        };
        let s = ac.split(&stopped);
        assert_eq!(s.export, share(7, 3));
        assert_eq!(s.on_screen, 1);
    }

    #[test]
    fn extreme_numbers_never_panic_and_keep_the_floors() {
        const NUMBERS: [u16; 5] = [0, 1, 7, u16::MAX - 1, u16::MAX];
        let mut claims = vec![None];
        for hardware in NUMBERS {
            for software in NUMBERS {
                claims.push(Some(claim(hardware, software)));
            }
        }
        let mut budgets = Vec::new();
        for total in [0, 1, 4, u16::MAX] {
            for per_decode in [0, 1, 16, u16::MAX] {
                for export in [0, 1, u16::MAX] {
                    for jobs in [0, u16::MAX] {
                        budgets.push(WorkBudget {
                            total,
                            per_decode,
                            export,
                            on_screen: jobs,
                            background: jobs,
                        });
                    }
                }
            }
        }
        for cores in [0, 256, u16::MAX] {
            let machine = MachineInfo {
                physical_cores: cores,
                logical_cpus: cores,
            };
            for source in [PowerSource::Ac, PowerSource::Battery] {
                budgets.push(budget(machine, source));
            }
        }
        for b in &budgets {
            for &playback in &claims {
                for &export in &claims {
                    for jobs in [0, u16::MAX] {
                        for playback_at_risk in [false, true] {
                            let d = WorkDemand {
                                playback,
                                export,
                                on_screen: jobs,
                                background: jobs,
                                playback_at_risk,
                            };
                            let s = b.split(&d);
                            let play = d.playback.unwrap_or_default();
                            let (hw, sw) = (u32::from(play.hardware), u32::from(play.software));
                            let export_floor = d.export.map_or(0, |e| e.sessions().max(1));
                            let floors = u32::from(s.reserved)
                                + u32::from(play.sessions())
                                + u32::from(export_floor);
                            let reserved = if d.playback.is_some() {
                                PLAYBACK_RESERVED
                            } else {
                                0
                            };
                            assert_eq!(s.reserved, reserved, "{b:?} {d:?} → {s:?}");
                            assert!(
                                s.total() <= floors.max(u32::from(b.total)),
                                "{b:?} {d:?} → {s:?}"
                            );
                            assert!(s.playback.threads >= play.sessions(), "{b:?} {d:?} → {s:?}");
                            assert_eq!(
                                s.playback.per_software == 0,
                                sw == 0,
                                "{b:?} {d:?} → {s:?}"
                            );
                            // Exact while the sessions themselves fit in a u16.
                            if hw + sw <= u32::from(u16::MAX) {
                                assert_eq!(
                                    u32::from(s.playback.threads),
                                    hw + sw * u32::from(s.playback.per_software),
                                    "{b:?} {d:?} → {s:?}"
                                );
                            }
                            match d.export {
                                Some(_) => {
                                    assert!(s.export.threads >= export_floor, "{b:?} {d:?} → {s:?}")
                                }
                                None => assert_eq!(s.export, Share::default()),
                            }
                            assert!(s.on_screen <= d.on_screen.min(b.on_screen));
                            assert!(s.background <= d.background.min(b.background));
                            if d.playback_at_risk && d.playback.is_some() {
                                assert_eq!((s.on_screen, s.background), (0, 0));
                                assert_eq!(s.export.threads, export_floor, "{b:?} {d:?}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn measurement_budgets_are_honored() {
        let custom = WorkBudget {
            total: 6,
            per_decode: 1,
            export: 3,
            on_screen: 1,
            background: 0,
        };
        let s = custom.split(&WorkDemand {
            playback: Some(claim(0, 1)),
            export: Some(claim(0, 2)),
            on_screen: 5,
            background: 5,
            playback_at_risk: false,
        });
        assert_eq!(s.playback, share(1, 1));
        assert_eq!(s.on_screen, 1);
        assert_eq!(s.export, share(2, 1));
        assert_eq!(s.background, 0);
    }

    fn claims() -> Vec<Option<Claim>> {
        let mut v = vec![None];
        for (h, s) in [
            (0, 0),
            (1, 0),
            (0, 1),
            (1, 1),
            (0, 2),
            (2, 0),
            (2, 2),
            (0, 4),
        ] {
            v.push(Some(claim(h, s)));
        }
        v
    }

    fn demands() -> Vec<WorkDemand> {
        let mut v = Vec::new();
        for playback in claims() {
            for export in claims() {
                for on_screen in [0, 1, 3] {
                    for background in [0, 1, 5] {
                        for playback_at_risk in [false, true] {
                            v.push(WorkDemand {
                                playback,
                                export,
                                on_screen,
                                background,
                                playback_at_risk,
                            });
                        }
                    }
                }
            }
        }
        v
    }

    fn budgets() -> Vec<WorkBudget> {
        let mut v = Vec::new();
        for machine in MACHINES {
            for source in [PowerSource::Ac, PowerSource::Battery] {
                for thermal in PRESSURES {
                    let p = profile(machine, source, UserOverride::Automatic, thermal);
                    v.push(WorkBudget::for_profile(&p, machine));
                }
            }
        }
        v
    }

    #[test]
    fn never_exceeds_the_total_and_never_starves_running_work() {
        for b in budgets() {
            for d in demands() {
                let s = b.split(&d);
                let ctx = format!("{b:?} {d:?} → {s:?}");
                let play = d.playback.unwrap_or_default();
                let export_floor = d.export.map_or(0, |e| e.sessions().max(1));
                let reserved = if d.playback.is_some() {
                    PLAYBACK_RESERVED
                } else {
                    0
                };
                let floors = u32::from(reserved + play.sessions() + export_floor);

                assert!(s.total() <= floors.max(u32::from(b.total)), "{ctx}");
                assert_eq!(s.reserved, reserved, "{ctx}");
                // Running work always keeps one thread per session.
                assert!(s.playback.threads >= play.sessions(), "{ctx}");
                assert_eq!(
                    s.playback.threads,
                    play.hardware + play.software * s.playback.per_software,
                    "{ctx}"
                );
                assert_eq!(s.playback.per_software == 0, play.software == 0, "{ctx}");
                assert!(s.playback.per_software <= b.per_decode, "{ctx}");
                match d.export {
                    Some(_) => assert!(s.export.threads >= export_floor, "{ctx}"),
                    None => assert_eq!(s.export, Share::default(), "{ctx}"),
                }
                assert!(s.export.threads <= b.export.max(export_floor), "{ctx}");
                assert!(s.on_screen <= d.on_screen.min(b.on_screen), "{ctx}");
                assert!(s.background <= d.background.min(b.background), "{ctx}");
                // When even the floors don't fit, running work gets exactly them.
                if floors >= u32::from(b.total) {
                    assert_eq!(s.total(), floors, "{ctx}");
                    assert_eq!(s.playback.threads, play.sessions(), "{ctx}");
                    assert_eq!(s.export.threads, export_floor, "{ctx}");
                    assert_eq!((s.on_screen, s.background), (0, 0), "{ctx}");
                }
                if d.playback_at_risk && d.playback.is_none() {
                    // A stale flag with nothing playing changes nothing.
                    let healthy = WorkDemand {
                        playback_at_risk: false,
                        ..d
                    };
                    assert_eq!(s, b.split(&healthy), "{ctx}");
                } else if d.playback_at_risk {
                    assert_eq!((s.on_screen, s.background), (0, 0), "{ctx}");
                    assert_eq!(s.export.threads, export_floor, "{ctx}");
                    let healthy = b.split(&WorkDemand {
                        playback_at_risk: false,
                        ..d
                    });
                    assert!(s.playback.threads >= healthy.playback.threads, "{ctx}");
                } else {
                    // No capacity stays idle while healthy work wants more, except an odd
                    // thread an even split of software decoders can't use.
                    let left = u32::from(b.total).saturating_sub(s.total());
                    if left > 0 {
                        let play_want = play.hardware + play.software * b.per_decode;
                        assert!(
                            s.playback.threads == play_want || left < u32::from(play.software),
                            "{ctx}"
                        );
                        assert_eq!(s.on_screen, d.on_screen.min(b.on_screen), "{ctx}");
                        assert_eq!(s.background, d.background.min(b.background), "{ctx}");
                        if let Some(e) = d.export.filter(|e| e.software > 0) {
                            assert_eq!(s.export.threads, b.export.max(e.sessions()), "{ctx}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn plugged_in_never_lower_and_pressure_never_higher() {
        let at_most = |a: WorkBudget, b: WorkBudget| {
            a.total <= b.total
                && a.per_decode <= b.per_decode
                && a.export <= b.export
                && a.on_screen <= b.on_screen
                && a.background <= b.background
        };
        for machine in MACHINES {
            for user in [
                UserOverride::Automatic,
                UserOverride::AlwaysBattery,
                UserOverride::AlwaysPluggedIn,
            ] {
                for (i, &thermal) in PRESSURES.iter().enumerate() {
                    let of = |source, thermal| {
                        WorkBudget::for_profile(&profile(machine, source, user, thermal), machine)
                    };
                    let (ac, battery) = (
                        of(PowerSource::Ac, thermal),
                        of(PowerSource::Battery, thermal),
                    );
                    assert!(at_most(battery, ac), "{machine:?} {user:?} {thermal:?}");
                    for &more in &PRESSURES[i..] {
                        for source in [PowerSource::Ac, PowerSource::Battery] {
                            let (calm, hot) = (of(source, thermal), of(source, more));
                            assert!(
                                at_most(hot, calm),
                                "{machine:?} {user:?} {source:?} {thermal:?} → {more:?}"
                            );
                            // The same work never gets more threads in all under more
                            // pressure, and playback never more of its own.
                            for d in demands() {
                                let (c, h) = (calm.split(&d), hot.split(&d));
                                assert!(h.total() <= c.total(), "{machine:?} {more:?} {d:?}");
                                assert!(
                                    h.playback.threads <= c.playback.threads,
                                    "{machine:?} {more:?} {d:?}"
                                );
                            }
                        }
                    }
                    // The same work never gets fewer threads in all plugged in, and playback
                    // never fewer of its own.
                    for d in demands() {
                        let (a, b) = (ac.split(&d), battery.split(&d));
                        assert!(a.total() >= b.total(), "{machine:?} {d:?}");
                        assert!(
                            a.playback.threads >= b.playback.threads,
                            "{machine:?} {d:?}"
                        );
                    }
                }
            }
        }
    }
}
