//! Who may use how much of the CPU.
//!
//! Playback, the running export, thumbnails, waveforms and imports each run threads of their
//! own. Here they come together: whenever one of them starts or ends, the power profile
//! changes or playback falls behind, [`fc_power::WorkBudget`] divides the machine again and
//! each takes its share while it runs ([`Workspace::share_work`]). Nothing here runs for a
//! frame, a job of many or by the clock: the services say how much they could use only when
//! that changes, and a share is handed out only when it is another one.
//!
//! Playback itself keeps the decoder threads of the profile (see `fc_power`'s `work` module
//! for why); what the others get is what it leaves.

use fc_core::Rational;
use fc_export::ExportWork;
use fc_power::{Claim, MachineInfo, PowerProfile, WorkBudget, WorkDemand, Workers};
use futures::StreamExt;
use futures::channel::mpsc::unbounded;
use gpui::{Context, Task};

use crate::library::Library;
use crate::ui::timeline::TimelineDrag;
use crate::waveforms::Waveforms;
use crate::workspace::Workspace;

/// What a service has to do now, from whichever thread noticed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    Thumbnails(Workers),
    Waveforms(Workers),
    /// Imports under way.
    Imports(u16),
}

/// What wants the CPU now besides the services.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Demand {
    /// Playback plays or is scrubbed, by the playhead or an edge that is trimmed, with this
    /// decoder.
    playback: Option<Claim>,
    at_risk: bool,
    export: Option<Claim>,
}

/// What the services asked for last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Services {
    thumbnails: Workers,
    waveforms: Workers,
    imports: u16,
}

/// What everything but playback may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Shares {
    /// Both sides of the export together, 0 without one.
    export: u16,
    thumbnails: Workers,
    waveforms: Workers,
    /// All imports together, at least one if there are any: the user waits for them.
    imports: u16,
}

fn divide(
    power: &PowerProfile,
    machine: MachineInfo,
    demand: &Demand,
    services: &Services,
) -> Shares {
    let Services {
        thumbnails,
        waveforms,
        imports,
    } = *services;
    let on_screen = [
        thumbnails.on_screen,
        waveforms.on_screen,
        imports.saturating_mul(power.background_threads.max(1)),
    ];
    let allowed = |allowed: bool, wanted: u16| if allowed { wanted } else { 0 };
    let background = [
        allowed(power.background.thumbnails_offscreen, thumbnails.background),
        allowed(power.background.waveforms, waveforms.background),
    ];
    let shares = WorkBudget::for_profile(power, machine).split(&WorkDemand {
        playback: demand.playback,
        export: demand.export,
        on_screen: on_screen.into_iter().fold(0, u16::saturating_add),
        background: background.into_iter().fold(0, u16::saturating_add),
        playback_at_risk: demand.at_risk,
    });
    let [thumbnails, waveforms, importing] = deal(shares.on_screen, on_screen);
    let [thumbnails_behind, waveforms_behind] = deal(shares.background, background);
    Shares {
        export: shares.export.threads,
        thumbnails: Workers {
            on_screen: thumbnails,
            background: thumbnails_behind,
        },
        waveforms: Workers {
            on_screen: waveforms,
            background: waveforms_behind,
        },
        imports: importing.max(imports.min(1)),
    }
}

/// Deals `threads` out one at a time, in order, none more than it `wanted`.
fn deal<const N: usize>(mut threads: u16, wanted: [u16; N]) -> [u16; N] {
    let mut dealt = [0; N];
    while threads > 0 && dealt != wanted {
        for (dealt, wanted) in dealt.iter_mut().zip(wanted) {
            if threads > 0 && *dealt < wanted {
                *dealt += 1;
                threads -= 1;
            }
        }
    }
    dealt
}

/// What playback keeps busy: nothing while it stands still. The timeline and the source viewer
/// share one engine, so only one of them moves (`rates`) or is scrubbed at a time. Until a frame
/// was shown (`on_gpu`) its decoder counts as one on the CPU.
fn playing(rates: [Rational; 2], scrubbing: bool, on_gpu: Option<bool>) -> Option<Claim> {
    let moves = scrubbing || rates.iter().any(|rate| !rate.is_zero());
    let hardware = u16::from(on_gpu == Some(true));
    moves.then_some(Claim {
        hardware,
        software: 1 - hardware,
    })
}

/// What a running export keeps busy: decoding, and converting and encoding. The second side
/// always converts on the CPU. One that didn't say yet (it reads its files) counts as one.
pub fn export_claim(work: Option<ExportWork>) -> Claim {
    match work {
        Some(work) => Claim {
            hardware: u16::from(!work.software_decode),
            software: 1 + u16::from(work.software_decode),
        },
        None => Claim {
            hardware: 0,
            software: 1,
        },
    }
}

/// Knows what the services asked for and what everybody got last.
#[derive(Debug, Default)]
struct Book {
    services: Services,
    given: Shares,
}

impl Book {
    fn note(&mut self, asked: Asked) {
        match asked {
            Asked::Thumbnails(workers) => self.services.thumbnails = workers,
            Asked::Waveforms(workers) => self.services.waveforms = workers,
            Asked::Imports(imports) => self.services.imports = imports,
        }
    }

    /// The shares to hand out now, or `None` if everybody has them already.
    fn settle(
        &mut self,
        power: &PowerProfile,
        machine: MachineInfo,
        demand: &Demand,
    ) -> Option<Shares> {
        let shares = divide(power, machine, demand, &self.services);
        (shares != self.given).then(|| {
            self.given = shares;
            shares
        })
    }
}

/// The workspace's part of it.
pub struct SharedWork {
    machine: MachineInfo,
    book: Book,
    _asked: Task<()>,
}

impl SharedWork {
    /// From now on the services get what [`Workspace::share_work`] gives them, nothing at
    /// first.
    pub fn new(
        machine: MachineInfo,
        library: &mut Library,
        waves: &Waveforms,
        cx: &mut Context<Workspace>,
    ) -> SharedWork {
        let (tx, mut rx) = unbounded();
        library.set_workers(Workers::default(), 0);
        waves.set_workers(Workers::default());
        library.follow_demand(&tx);
        waves.follow_demand(&tx);
        let asked = cx.spawn(async move |this, cx| {
            while let Some(asked) = rx.next().await {
                let told = this.update(cx, |this, _| {
                    this.work.book.note(asked);
                    while let Ok(asked) = rx.try_recv() {
                        this.work.book.note(asked);
                    }
                    this.share_work();
                });
                if told.is_err() {
                    break;
                }
            }
        });
        SharedWork {
            machine,
            book: Book::default(),
            _asked: asked,
        }
    }
}

impl Workspace {
    /// What playback keeps busy ([`playing`]).
    pub(crate) fn playback_claim(&self) -> Option<Claim> {
        let drag = self.tl.drag.as_ref();
        let scrubbing = self.scrubbing_source || drag.is_some_and(TimelineDrag::shows_frames);
        let rates = [self.timeline_rate, self.source_rate];
        playing(rates, scrubbing, self.decode_detail)
    }

    /// Divides the CPU again. Called when something that counts changed: playback started or
    /// stopped, an export did, a service has other work, the power profile or playback's
    /// health is another. Does nothing when that leaves every share as it is.
    pub(crate) fn share_work(&mut self) {
        let demand = Demand {
            playback: self.playback_claim(),
            at_risk: self.health.at_risk,
            export: self.deliver.export_claim(),
        };
        let Some(shares) = self
            .work
            .book
            .settle(&self.power, self.work.machine, &demand)
        else {
            return;
        };
        let asked = self.work.book.services;
        log::debug!("the CPU is divided: {shares:?} for {demand:?}, {asked:?}");
        self.library.set_workers(shares.thumbnails, shares.imports);
        self.waves.set_workers(shares.waveforms);
        self.deliver.share_export(shares.export);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_power::{PowerObservation, PowerSource, UserOverride, decide};

    const LAPTOP: MachineInfo = MachineInfo {
        physical_cores: 8,
        logical_cpus: 16,
    };
    const CPU: Claim = Claim {
        hardware: 0,
        software: 1,
    };
    const GPU: Claim = Claim {
        hardware: 1,
        software: 0,
    };

    fn power(source: PowerSource) -> PowerProfile {
        let observed = PowerObservation {
            source,
            ..PowerObservation::DESKTOP
        };
        decide(&observed, UserOverride::Automatic, LAPTOP)
    }

    fn workers(on_screen: u16, background: u16) -> Workers {
        Workers {
            on_screen,
            background,
        }
    }

    fn settle(book: &mut Book, source: PowerSource, demand: Demand) -> Option<Shares> {
        book.settle(&power(source), LAPTOP, &demand)
    }

    fn exporting() -> Option<Claim> {
        Some(export_claim(Some(ExportWork {
            software_decode: true,
            software_encode: true,
        })))
    }

    #[test]
    fn threads_are_dealt_one_at_a_time_to_those_who_want_them() {
        assert_eq!(deal(0, [4, 4]), [0, 0]);
        assert_eq!(deal(1, [4, 4]), [1, 0]);
        assert_eq!(deal(5, [4, 1, 4]), [2, 1, 2]);
        assert_eq!(deal(9, [0, 2]), [0, 2], "the rest stays idle");
        assert_eq!(deal(u16::MAX, [u16::MAX, 0]), [u16::MAX, 0]);
    }

    /// Alone, everybody has what the profile allows, as if there were nobody to share with.
    #[test]
    fn alone_nobody_has_less_than_the_profile_allows() {
        let ac = power(PowerSource::Ac);
        let mut book = Book::default();
        let export = Demand {
            export: exporting(),
            ..Demand::default()
        };
        let alone = settle(&mut book, PowerSource::Ac, export).unwrap();
        assert_eq!(alone.export, fc_export::export_threads(&ac));
        assert_eq!(
            settle(&mut book, PowerSource::Battery, export)
                .unwrap()
                .export,
            fc_export::export_threads(&power(PowerSource::Battery))
        );
        book.note(Asked::Thumbnails(workers(4, 4)));
        let alone = settle(&mut book, PowerSource::Ac, Demand::default()).unwrap();
        assert_eq!(alone.thumbnails, Workers::alone(&ac, true));
        book.note(Asked::Thumbnails(workers(0, 0)));
        book.note(Asked::Imports(1));
        let alone = settle(&mut book, PowerSource::Ac, Demand::default()).unwrap();
        assert_eq!(alone.imports, ac.background_threads);
    }

    /// Playing, exporting, struggling and stopping in turn, with every service busy.
    #[test]
    fn playback_comes_first_and_gives_everything_back() {
        let mut book = Book::default();
        book.note(Asked::Thumbnails(workers(4, 4)));
        book.note(Asked::Waveforms(workers(4, 4)));
        book.note(Asked::Imports(2));
        let idle = settle(&mut book, PowerSource::Ac, Demand::default()).unwrap();
        let threads = |s: &Shares| {
            let service = |w: Workers| w.on_screen + w.background;
            s.export + service(s.thumbnails) + service(s.waveforms) + s.imports
        };
        assert_eq!(threads(&idle), 8);

        // A film decoded on the CPU and an export: the export has a thread per side, and one
        // picture on screen at a time still gets made, beside one file of the import.
        let playing = Demand {
            playback: Some(CPU),
            export: exporting(),
            ..Demand::default()
        };
        let beside = settle(&mut book, PowerSource::Ac, playing).unwrap();
        assert_eq!((beside.export, beside.thumbnails), (2, workers(1, 0)));
        assert_eq!((beside.waveforms, beside.imports), (workers(0, 0), 1));

        // Decoded on the GPU it leaves more.
        let on_gpu = Demand {
            playback: Some(GPU),
            ..playing
        };
        assert!(settle(&mut book, PowerSource::Ac, on_gpu).unwrap().export > 2);

        // Frames are at risk: only what must not stop goes on.
        let at_risk = Demand {
            at_risk: true,
            ..on_gpu
        };
        let least = Shares {
            export: 2,
            imports: 1,
            ..Shares::default()
        };
        assert_eq!(settle(&mut book, PowerSource::Ac, at_risk), Some(least));

        // Playback stops and the export was cancelled: as before, though the engine's last
        // word was that frames are at risk.
        let stopped = Demand {
            at_risk: true,
            ..Demand::default()
        };
        assert_eq!(settle(&mut book, PowerSource::Ac, stopped), Some(idle));
    }

    /// Somebody goes on editing while an export runs, on any machine: every picture and waveform
    /// on screen appears, however little there is, and then the export has everything back.
    #[test]
    fn what_is_on_screen_appears_beside_an_export_on_any_machine() {
        for cores in [1, 2, 4, 8, 16] {
            let machine = MachineInfo {
                physical_cores: cores,
                logical_cpus: 2 * cores,
            };
            for (source, export) in [PowerSource::Ac, PowerSource::Battery]
                .into_iter()
                .flat_map(|source| [None, exporting(), Some(CPU)].map(|export| (source, export)))
            {
                let observed = PowerObservation {
                    source,
                    ..PowerObservation::DESKTOP
                };
                let power = decide(&observed, UserOverride::Automatic, machine);
                let exports = |playback| Demand {
                    playback,
                    export,
                    ..Demand::default()
                };
                let mut book = Book::default();
                book.settle(&power, machine, &exports(None));
                let alone = book.given;
                let mut left = [20, 6, 3];
                for step in 0.. {
                    let context = format!("{cores} cores, {source:?}, step {step}: {left:?}");
                    assert!(step < 60, "{context}");
                    let [pictures, sounds, files] = left;
                    book.note(Asked::Thumbnails(workers(pictures.min(4), 4)));
                    book.note(Asked::Waveforms(workers(sounds.min(4), 4)));
                    book.note(Asked::Imports(files.min(1)));
                    book.settle(&power, machine, &exports(None));
                    let paused = book.given;
                    // Playback in between holds things up and leaves no trace. Each side of the
                    // export goes on beside it.
                    book.settle(&power, machine, &exports(Some(CPU)));
                    let sides = export.map_or(0, |e| e.hardware + e.software);
                    assert!(book.given.export >= sides, "{context}");
                    book.settle(&power, machine, &exports(None));
                    assert_eq!(book.given, paused, "{context}");
                    if left == [0; 3] {
                        break;
                    }
                    let made = paused.thumbnails.on_screen + paused.waveforms.on_screen;
                    assert!(pictures + sounds == 0 || made > 0, "{context}");
                    assert!(files == 0 || paused.imports > 0, "{context}");
                    left = [
                        pictures.saturating_sub(paused.thumbnails.on_screen),
                        sounds.saturating_sub(paused.waveforms.on_screen),
                        files.saturating_sub(paused.imports),
                    ];
                }
                book.note(Asked::Thumbnails(Workers::default()));
                book.note(Asked::Waveforms(Workers::default()));
                book.settle(&power, machine, &exports(None));
                assert_eq!(book.given, alone);
            }
        }
    }

    #[test]
    fn playback_counts_while_something_moves() {
        let (still, one) = (Rational::ZERO, Rational::ONE);
        assert_eq!(playing([still, still], false, Some(true)), None);
        for rates in [[one, still], [still, one], [Rational::new(-2, 1), still]] {
            assert_eq!(playing(rates, false, Some(false)), Some(CPU));
            assert_eq!(playing(rates, false, Some(true)), Some(GPU));
        }
        // Scrubbed while paused, before any frame was shown.
        assert_eq!(playing([still, still], true, None), Some(CPU));
    }

    #[test]
    fn a_share_is_handed_out_only_when_it_is_another_one() {
        let mut book = Book::default();
        assert_eq!(settle(&mut book, PowerSource::Ac, Demand::default()), None);
        book.note(Asked::Waveforms(workers(1, 0)));
        assert!(settle(&mut book, PowerSource::Ac, Demand::default()).is_some());
        assert_eq!(settle(&mut book, PowerSource::Ac, Demand::default()), None);
        // Playback on the GPU leaves enough for the one job there is.
        let playing = Demand {
            playback: Some(GPU),
            ..Demand::default()
        };
        assert_eq!(settle(&mut book, PowerSource::Ac, playing), None);
    }

    /// Unplugged during an export: it goes on with less, and work nobody sees waits.
    #[test]
    fn a_running_export_follows_the_plug() {
        let mut book = Book::default();
        book.note(Asked::Waveforms(workers(0, 4)));
        let demand = Demand {
            export: exporting(),
            ..Demand::default()
        };
        let mains = settle(&mut book, PowerSource::Ac, demand).unwrap();
        let battery = settle(&mut book, PowerSource::Battery, demand).unwrap();
        assert!(battery.export < mains.export);
        assert_eq!(battery.waveforms, workers(0, 0));
        assert_eq!(settle(&mut book, PowerSource::Ac, demand), Some(mains));
    }

    #[test]
    fn the_export_says_what_it_keeps_busy() {
        assert_eq!(export_claim(None), CPU);
        let decoded_on = |software_decode| {
            export_claim(Some(ExportWork {
                software_decode,
                software_encode: false,
            }))
        };
        assert_eq!(
            (decoded_on(false).hardware, decoded_on(false).software),
            (1, 1)
        );
        assert_eq!(
            (decoded_on(true).hardware, decoded_on(true).software),
            (0, 2)
        );
    }
}
