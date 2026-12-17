//! Ceilings for composited playback: the decoder sessions and decoded surfaces the playback
//! engine's ledger may hold at once (`docs/design/compositing.md`, "Scheduling pictures").

use crate::{PowerProfile, Pressure, ProfileKind};

/// Ceilings for the one ledger that covers every decoder session the playback engine keeps
/// (active, opening, ready and idle) and the decoded surfaces they hold. The engine holds only
/// what the timeline needs; these only bound it. Past them it evicts idle sessions first,
/// defers speculative opens, then shortens each run's queue down to
/// [`min_queue_frames`](Self::min_queue_frames), and reports overload when even that does not
/// fit. It never evicts a session a visible picture needs.
///
/// **Unmeasured starting values.** The numbers come from the compositing design, not from
/// measurements. Replace them here, and only here, once decoder-internal pools, uploads and
/// render targets are measured. Those are measured separately from
/// [`PowerProfile::frame_cache_bytes`], which covers decoded-frame history and thumbnails.
///
/// The fields are public so a measurement can run with other ceilings, the way an export can
/// run with its own thread split.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CompositionLimits {
    /// Decoder sessions open at once, counting active, opening, ready and idle ones.
    pub max_sessions: u16,
    /// Decoded surfaces held beyond the decoders' own pools, summed over all sessions. A run
    /// holds [`held_per_run`](Self::held_per_run) of them from the time it opens until it
    /// closes, idle or not.
    pub max_extra_surfaces: u16,
    /// The shortest decoded queue a run may be cut to under pressure. Below this the engine
    /// reports overload and offers a cached range or a lighter proxy instead.
    pub min_queue_frames: u16,
    /// GPU submissions in flight per run (`F` in the design): surfaces a run keeps leased
    /// until the GPU has finished with them.
    pub submissions_in_flight: u16,
}

/// Surfaces a run holds besides its queue: the cursor pair (current and next picture) and the
/// picture retained for redraw.
const CURSOR_PAIR_AND_RETAINED: u16 = 2 + 1;

impl CompositionLimits {
    /// The starting ceilings, the same in both profiles. Four sessions cover a dissolve's two
    /// live runs, the next cut's decoder opening, and one idle decoder kept to switch to a new
    /// file instead of opening one. 48 surfaces cover two live runs at 60 fps with the
    /// engine's default 300 ms queue: 2 × (18 + 2 + 1 + 2) = 46.
    ///
    /// Battery uses the same ceilings: they bound memory held, not work done. The engine
    /// opens and decodes only what the timeline needs in either profile, battery's verified
    /// proxies already make each surface smaller, and closing idle decoders early would cost
    /// reopening them later.
    pub const STARTING: CompositionLimits = CompositionLimits {
        max_sessions: 4,
        max_extra_surfaces: 48,
        min_queue_frames: 3,
        submissions_in_flight: 2,
    };

    /// Under thermal or memory pressure: two sessions, the least a dissolve can play with
    /// (idle and ready decoders go first), and fewer held surfaces. The queue floor and the
    /// submissions in flight stay: below them playback would stall rather than save.
    pub const UNDER_PRESSURE: CompositionLimits = CompositionLimits {
        max_sessions: 2,
        max_extra_surfaces: 32,
        ..CompositionLimits::STARTING
    };

    /// Surfaces one run holds beyond its decoder's own pool with a decoded queue of `queue`
    /// frames (the producer's slot included): the queue, the cursor pair, the retained
    /// picture and the GPU submissions in flight. This is the run's
    /// `DecodePreferences.frames_held`.
    pub fn held_per_run(&self, queue: u16) -> u16 {
        queue
            .saturating_add(CURSOR_PAIR_AND_RETAINED)
            .saturating_add(self.submissions_in_flight)
    }

    /// The decoded queue each of `runs` runs live at the same time may have, `wanted` frames
    /// when it fits (`ceil(ahead × rate)`), raised to [`min_queue_frames`](Self::min_queue_frames).
    /// Size it against the peak overlap before opening, with idle sessions already evicted;
    /// zero runs size it as one. `None` is overload: more runs than sessions, or not even the
    /// minimum queue fits. Every answer fits: `runs × held_per_run(depth)` stays within
    /// [`max_extra_surfaces`](Self::max_extra_surfaces).
    pub fn queue_depth(&self, runs: u16, wanted: u16) -> Option<u16> {
        let wanted = wanted.max(self.min_queue_frames);
        let runs = runs.max(1);
        if runs > self.max_sessions {
            return None;
        }
        let per_run = self.max_extra_surfaces / runs;
        // In u32: held_per_run saturates, which would let an absurd F pass as fitting.
        let overhead = u32::from(CURSOR_PAIR_AND_RETAINED) + u32::from(self.submissions_in_flight);
        let fits = u32::from(per_run).checked_sub(overhead)?;
        let fits = u16::try_from(fits).unwrap_or(u16::MAX);
        (fits >= self.min_queue_frames).then_some(wanted.min(fits))
    }

    /// Each ceiling the lower of the two.
    fn min(self, other: CompositionLimits) -> CompositionLimits {
        CompositionLimits {
            max_sessions: self.max_sessions.min(other.max_sessions),
            max_extra_surfaces: self.max_extra_surfaces.min(other.max_extra_surfaces),
            min_queue_frames: self.min_queue_frames.min(other.min_queue_frames),
            submissions_in_flight: self.submissions_in_flight.min(other.submissions_in_flight),
        }
    }
}

/// The composition ceilings under `profile`.
///
/// `pressure` is pressure the caller sees itself, such as the GPU refusing a surface
/// allocation. The OS's thermal and memory pressure already reached the profile
/// ([`PowerProfile::constrained`]), so a caller without its own signal passes
/// [`Pressure::None`]. Either one at [`Pressure::Moderate`] or above lowers the ceilings to
/// [`CompositionLimits::UNDER_PRESSURE`].
///
/// Pure: the engine asks again when the profile or its pressure changes and applies the
/// answer at its next safe boundary (a session opening or a queue being sized). Lowered
/// ceilings trim idle reservations first; live runs keep their sessions.
pub fn composition_limits(profile: &PowerProfile, pressure: Pressure) -> CompositionLimits {
    let limits = match profile.kind {
        ProfileKind::Battery | ProfileKind::PluggedIn => CompositionLimits::STARTING,
    };
    if profile.constrained || pressure >= Pressure::Moderate {
        limits.min(CompositionLimits::UNDER_PRESSURE)
    } else {
        limits
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MachineInfo, PowerObservation, PowerSource, UserOverride, decide};

    const LAPTOP: MachineInfo = MachineInfo {
        physical_cores: 8,
        logical_cpus: 16,
    };

    const PRESSURES: [Pressure; 3] = [Pressure::None, Pressure::Moderate, Pressure::Severe];

    fn profile(source: PowerSource, user: UserOverride, os: Pressure) -> PowerProfile {
        let obs = PowerObservation {
            source,
            thermal: os,
            ..PowerObservation::DESKTOP
        };
        decide(&obs, user, LAPTOP)
    }

    fn at_most(a: CompositionLimits, b: CompositionLimits) -> bool {
        a.max_sessions <= b.max_sessions
            && a.max_extra_surfaces <= b.max_extra_surfaces
            && a.min_queue_frames <= b.min_queue_frames
            && a.submissions_in_flight <= b.submissions_in_flight
    }

    #[test]
    fn both_profiles_start_at_the_design_ceilings() {
        for source in [PowerSource::Ac, PowerSource::Battery] {
            let p = profile(source, UserOverride::Automatic, Pressure::None);
            let limits = composition_limits(&p, Pressure::None);
            assert_eq!(limits, CompositionLimits::STARTING, "{source:?}");
            assert_eq!(
                (limits.max_sessions, limits.max_extra_surfaces),
                (4, 48),
                "{source:?}"
            );
            assert_eq!(limits.min_queue_frames, 3);
            assert_eq!(limits.submissions_in_flight, 2);
        }
    }

    #[test]
    fn pressure_lowers_sessions_and_surfaces_in_both_profiles() {
        for source in [PowerSource::Ac, PowerSource::Battery] {
            // The caller's own pressure.
            let p = profile(source, UserOverride::Automatic, Pressure::None);
            for pressure in [Pressure::Moderate, Pressure::Severe] {
                let limits = composition_limits(&p, pressure);
                assert_eq!(limits, CompositionLimits::UNDER_PRESSURE, "{source:?}");
                assert_eq!((limits.max_sessions, limits.max_extra_surfaces), (2, 32));
                assert_eq!(limits.min_queue_frames, 3);
            }
            // The OS's pressure, through the profile.
            for os in [Pressure::Moderate, Pressure::Severe] {
                let p = profile(source, UserOverride::Automatic, os);
                assert!(p.constrained);
                assert_eq!(
                    composition_limits(&p, Pressure::None),
                    CompositionLimits::UNDER_PRESSURE,
                    "{source:?} {os:?}"
                );
            }
        }
    }

    #[test]
    fn user_overrides_choose_the_profile_and_the_ceilings_follow() {
        let forced_battery = profile(PowerSource::Ac, UserOverride::AlwaysBattery, Pressure::None);
        assert_eq!(forced_battery.kind, ProfileKind::Battery);
        let forced_ac = profile(
            PowerSource::Battery,
            UserOverride::AlwaysPluggedIn,
            Pressure::None,
        );
        assert_eq!(forced_ac.kind, ProfileKind::PluggedIn);
        for p in [forced_battery, forced_ac] {
            assert_eq!(
                composition_limits(&p, Pressure::None),
                CompositionLimits::STARTING
            );
            assert_eq!(
                composition_limits(&p, Pressure::Moderate),
                CompositionLimits::UNDER_PRESSURE
            );
        }
        // Pressure still applies under an override.
        let hot = profile(
            PowerSource::Battery,
            UserOverride::AlwaysPluggedIn,
            Pressure::Severe,
        );
        assert_eq!(
            composition_limits(&hot, Pressure::None),
            CompositionLimits::UNDER_PRESSURE
        );
    }

    #[test]
    fn plugged_in_never_lower_and_pressure_never_higher() {
        for user in [
            UserOverride::Automatic,
            UserOverride::AlwaysBattery,
            UserOverride::AlwaysPluggedIn,
        ] {
            for os in PRESSURES {
                for (i, &caller) in PRESSURES.iter().enumerate() {
                    let ac = composition_limits(&profile(PowerSource::Ac, user, os), caller);
                    let battery =
                        composition_limits(&profile(PowerSource::Battery, user, os), caller);
                    assert!(at_most(battery, ac), "{user:?} {os:?} {caller:?}");
                    for &more in &PRESSURES[i..] {
                        for source in [PowerSource::Ac, PowerSource::Battery] {
                            let less = composition_limits(&profile(source, user, os), caller);
                            let higher = composition_limits(&profile(source, user, os), more);
                            assert!(at_most(higher, less), "{source:?} {caller:?} → {more:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_run_holds_its_queue_cursor_pair_retained_picture_and_submissions() {
        let limits = CompositionLimits::STARTING;
        // 60 fps × 300 ms = 18 queued frames.
        assert_eq!(limits.held_per_run(18), 23);
        // Two runs at 60 fps reserve 46 extras, within 48.
        assert_eq!(limits.queue_depth(2, 18), Some(18));
        assert!(2 * limits.held_per_run(18) <= limits.max_extra_surfaces);
        assert_eq!(limits.held_per_run(u16::MAX), u16::MAX);
    }

    #[test]
    fn queues_shorten_to_fit_and_overload_below_the_floor() {
        let normal = CompositionLimits::STARTING;
        let pressed = CompositionLimits::UNDER_PRESSURE;
        // A lone run gets what it wants, and never less than the floor.
        assert_eq!(normal.queue_depth(1, 18), Some(18));
        assert_eq!(normal.queue_depth(1, 1), Some(3));
        assert_eq!(normal.queue_depth(0, 1), Some(3));
        // Four runs share 48: 12 each, 7 of them queue.
        assert_eq!(normal.queue_depth(4, 18), Some(7));
        assert_eq!(normal.queue_depth(5, 18), None);
        // Under pressure two runs share 32: 16 each, 11 of them queue.
        assert_eq!(pressed.queue_depth(2, 18), Some(11));
        assert_eq!(pressed.queue_depth(3, 18), None);
        // Whatever fits, every run's holding stays within the ceiling and above the floor.
        for limits in [normal, pressed] {
            for runs in 1..=limits.max_sessions {
                for wanted in 0..40 {
                    let q = limits.queue_depth(runs, wanted).unwrap();
                    assert!(q >= limits.min_queue_frames);
                    assert!(q <= wanted.max(limits.min_queue_frames));
                    assert!(runs * limits.held_per_run(q) <= limits.max_extra_surfaces);
                }
            }
        }
        // Not even the floor fits.
        let tight = CompositionLimits {
            max_extra_surfaces: 7,
            ..normal
        };
        assert_eq!(tight.queue_depth(1, 18), None);
        // Zero runs size a queue as one would, so the answer always fits.
        for wanted in [0, 18, 43, 44, 1000] {
            assert_eq!(normal.queue_depth(0, wanted), normal.queue_depth(1, wanted));
        }
        assert_eq!(normal.queue_depth(0, 1000), Some(43));
    }

    #[test]
    fn held_per_run_is_the_designs_formula() {
        // frames_held = Q + 2 (cursor pair) + 1 (retained) + F (submissions in flight).
        for f in [0, 1, 2, 7, u16::MAX] {
            let limits = CompositionLimits {
                submissions_in_flight: f,
                ..CompositionLimits::STARTING
            };
            for q in [0, 1, 3, 18, 36, 1000, u16::MAX - 3, u16::MAX] {
                let expected = (u32::from(q) + 2 + 1 + u32::from(f)).min(u32::from(u16::MAX));
                assert_eq!(u32::from(limits.held_per_run(q)), expected, "Q {q} F {f}");
            }
        }
    }

    #[test]
    fn queue_depth_never_panics_never_goes_below_the_floor_and_always_fits() {
        const NUMBERS: [u16; 7] = [0, 1, 2, 3, 7, 48, u16::MAX];
        for max_sessions in NUMBERS {
            for max_extra_surfaces in [0, 1, 7, 8, 32, 48, 1000, u16::MAX] {
                for min_queue_frames in NUMBERS {
                    for submissions_in_flight in NUMBERS {
                        let limits = CompositionLimits {
                            max_sessions,
                            max_extra_surfaces,
                            min_queue_frames,
                            submissions_in_flight,
                        };
                        for runs in [0, 1, 2, 3, 4, 5, 1000, u16::MAX] {
                            for wanted in [0, 1, 3, 18, 36, 1000, u16::MAX] {
                                let depth = limits.queue_depth(runs, wanted);
                                let runs = u32::from(runs.max(1));
                                let overhead = 2 + 1 + u32::from(submissions_in_flight);
                                let per_run = u32::from(max_extra_surfaces) / runs;
                                let floor = u32::from(min_queue_frames);
                                let ctx = || format!("{limits:?} runs {runs} wanted {wanted}");
                                match depth {
                                    Some(q) => {
                                        let q = u32::from(q);
                                        assert!(runs <= u32::from(max_sessions), "{}", ctx());
                                        assert!(q >= floor, "{}", ctx());
                                        assert!(
                                            runs * (q + overhead) <= u32::from(max_extra_surfaces),
                                            "{}",
                                            ctx()
                                        );
                                        // Cut only as far as needed.
                                        let fits = per_run - overhead;
                                        assert_eq!(
                                            q,
                                            u32::from(wanted).max(floor).min(fits),
                                            "{}",
                                            ctx()
                                        );
                                    }
                                    None => assert!(
                                        runs > u32::from(max_sessions)
                                            || per_run < overhead + floor,
                                        "{}",
                                        ctx()
                                    ),
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
