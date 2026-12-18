//! Energy per playback minute from the machine's energy counters.
//!
//! A run reads one named rail ([`fc_platform::EnergyMeter::headline`]: the platform rail,
//! else the processor package, else the battery) while the app sits idle with its first
//! frame shown, then while it plays. Net energy is the playing energy minus idle watts times
//! the playing time, per minute of playback. Two runs are compared only on the same rail and
//! the same power source; anything else is refused with the reason, never reported as a
//! regression.

use std::time::Instant;

use fc_platform::{EnergyMeter, EnergyReading, Rail};
use serde::{Deserialize, Serialize};

/// Energy a run used on one rail.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnergyReport {
    /// The channel's platform name, such as `RAPL_Package0_PKG` or `battery`.
    pub rail: String,
    /// What it measures: `Platform`, `Package` or `Battery`.
    pub kind: String,
    /// Joules while playing, over `seconds`.
    pub joules: f64,
    pub seconds: f64,
    /// Average power while idle before playing, over `idle_seconds`. `None` when idle was
    /// not measured or the counter failed.
    pub idle_watts: Option<f64>,
    pub idle_seconds: f64,
}

/// The shortest idle or playing measurement on the battery rail that says anything: its
/// gauge updates in steps of tens of seconds and tens of mWh, so a few seconds of idle read
/// zero or a whole step, and idle watts from them are noise.
pub const MIN_BATTERY_SECONDS: f64 = 60.0;

impl EnergyReport {
    /// Joules above idle while playing. `None` when [`EnergyReport::unmeasured`] says why.
    pub fn net_joules(&self) -> Option<f64> {
        if self.unmeasured().is_some() {
            return None;
        }
        Some(self.joules - self.idle_watts? * self.seconds)
    }

    /// Net joules per minute of playback.
    pub fn net_per_minute(&self) -> Option<f64> {
        Some(self.net_joules()? * 60.0 / self.seconds)
    }

    /// Why net energy is unknown, if it is.
    pub fn unmeasured(&self) -> Option<String> {
        if self.idle_watts.is_none() {
            return Some("idle power unknown".into());
        }
        if self.seconds.is_nan() || self.seconds <= 0.0 {
            return Some("no playing time measured".into());
        }
        if self.kind == "Battery" && self.idle_seconds.min(self.seconds) < MIN_BATTERY_SECONDS {
            return Some(format!(
                "the battery gauge needs at least {MIN_BATTERY_SECONDS:.0} s idle and playing \
                 (measured {:.0} s idle, {:.0} s playing; see --idle-seconds)",
                self.idle_seconds, self.seconds
            ));
        }
        None
    }
}

/// How the energy of two runs compares.
#[derive(Debug, Clone, PartialEq)]
pub enum EnergyVerdict {
    /// Same rail and power source: `now` used `ratio` times the net energy per minute of
    /// `base`.
    Compared { ratio: f64, base: f64, now: f64 },
    /// Measured on different rails or power sources: not comparable.
    Refused(String),
    /// Missing on one side, idle unknown, or a nonpositive base.
    Unverified(String),
}

impl EnergyVerdict {
    /// Over `budget` (1.10 is 10% more), as a readable reason.
    pub fn over(&self, budget: f64, against: &str) -> Option<String> {
        match self {
            EnergyVerdict::Compared { ratio, base, now } if *ratio > budget => Some(format!(
                "net energy vs {against}: {base:.1} -> {now:.1} J per playback minute ({:+.0}%, budget {:+.0}%)",
                (ratio - 1.0) * 100.0,
                (budget - 1.0) * 100.0
            )),
            _ => None,
        }
    }

    /// A line for the log.
    pub fn describe(&self, against: &str) -> String {
        match self {
            EnergyVerdict::Compared { ratio, base, now } => format!(
                "energy vs {against}: {base:.1} -> {now:.1} J per playback minute ({:+.1}%)",
                (ratio - 1.0) * 100.0
            ),
            EnergyVerdict::Refused(why) => format!("energy not compared with {against}: {why}"),
            EnergyVerdict::Unverified(why) => format!("energy unverified against {against}: {why}"),
        }
    }
}

/// Compares the net energy per minute of `now` with `base`, measured on power sources
/// `base_source` and `now_source`.
pub fn compare(
    base: Option<&EnergyReport>,
    base_source: &str,
    now: Option<&EnergyReport>,
    now_source: &str,
) -> EnergyVerdict {
    let (Some(b), Some(n)) = (base, now) else {
        return EnergyVerdict::Unverified(match (base, now) {
            (None, None) => "no energy counter on either run".into(),
            (None, _) => "the earlier run has no energy reading".into(),
            _ => "this run has no energy reading".into(),
        });
    };
    if b.rail != n.rail || b.kind != n.kind {
        return EnergyVerdict::Refused(format!(
            "mismatched rails: {} ({}) then {} ({})",
            b.rail, b.kind, n.rail, n.kind
        ));
    }
    if base_source != now_source {
        return EnergyVerdict::Refused(format!(
            "mismatched power sources: {base_source} then {now_source}"
        ));
    }
    match (b.net_per_minute(), n.net_per_minute()) {
        (Some(base), Some(now)) if base > 0.0 => EnergyVerdict::Compared {
            ratio: now / base,
            base,
            now,
        },
        (Some(_), Some(_)) => {
            EnergyVerdict::Unverified("nonpositive net energy in the earlier run".into())
        }
        (None, _) => EnergyVerdict::Unverified(format!(
            "the earlier run: {}",
            b.unmeasured().unwrap_or_default()
        )),
        (_, None) => {
            EnergyVerdict::Unverified(format!("this run: {}", n.unmeasured().unwrap_or_default()))
        }
    }
}

/// Accumulates one rail's energy from readings a few seconds apart (so wrapping counters
/// wrap at most once between two).
pub struct RailMeter {
    meter: EnergyMeter,
    channel: usize,
    last: EnergyReading,
    started: Instant,
    joules: f64,
    failed: bool,
}

impl RailMeter {
    /// The headline rail of `meter`. The battery rail counts only `on_battery`: on AC its
    /// gauge measures charging. `None` when no usable rail exists.
    pub fn open(meter: EnergyMeter, on_battery: bool) -> Option<RailMeter> {
        let channel = meter.headline()?;
        if meter.channels()[channel].rail == Rail::Battery && !on_battery {
            return None;
        }
        let last = meter.read();
        last.joules.get(channel).copied().flatten()?;
        Some(RailMeter {
            started: last.at,
            meter,
            channel,
            last,
            joules: 0.0,
            failed: false,
        })
    }

    pub fn name(&self) -> &str {
        &self.meter.channels()[self.channel].name
    }

    pub fn kind(&self) -> String {
        format!("{:?}", self.meter.channels()[self.channel].rail)
    }

    /// Starts counting from now.
    pub fn restart(&mut self) {
        self.last = self.meter.read();
        self.started = self.last.at;
        self.joules = 0.0;
        self.failed = false;
    }

    /// Reads the rail and adds what it counted since the last reading.
    pub fn sample(&mut self) {
        let now = self.meter.read();
        match self.meter.used(&self.last, &now).joules.get(self.channel) {
            Some(Some(j)) => self.joules += j,
            _ => self.failed = true,
        }
        self.last = now;
    }

    /// Joules and seconds since [`RailMeter::restart`], after a final sample. `None` when a
    /// reading failed in between.
    pub fn total(&mut self) -> Option<(f64, f64)> {
        self.sample();
        let seconds = self
            .last
            .at
            .saturating_duration_since(self.started)
            .as_secs_f64();
        (!self.failed).then_some((self.joules, seconds))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(rail: &str, joules: f64, idle_watts: Option<f64>) -> EnergyReport {
        EnergyReport {
            rail: rail.into(),
            kind: "Package".into(),
            joules,
            seconds: 60.0,
            idle_watts,
            idle_seconds: 5.0,
        }
    }

    #[test]
    fn net_energy_subtracts_idle_and_is_per_minute() {
        let r = EnergyReport {
            seconds: 30.0,
            ..report("PKG", 150.0, Some(2.0))
        };
        // 150 J in 30 s, 60 J of it idle: 90 J net, 180 J per minute.
        assert_eq!(r.net_joules(), Some(90.0));
        assert_eq!(r.net_per_minute(), Some(180.0));
        assert_eq!(report("PKG", 150.0, None).net_per_minute(), None);
    }

    #[test]
    fn same_rail_compares_and_flags_over_budget() {
        let base = report("RAPL_Package0_PKG", 300.0, Some(2.0)); // 180 J net
        let same = report("RAPL_Package0_PKG", 318.0, Some(2.0)); // 198 J: +10%
        let more = report("RAPL_Package0_PKG", 330.0, Some(2.0)); // 210 J: +16.7%
        let v = compare(Some(&base), "Ac", Some(&same), "Ac");
        assert!(matches!(v, EnergyVerdict::Compared { .. }));
        assert_eq!(v.over(1.10, "baseline"), None);
        let v = compare(Some(&base), "Ac", Some(&more), "Ac");
        assert!(v.over(1.10, "baseline").unwrap().contains("+17%"));
    }

    #[test]
    fn mismatched_rails_are_refused_not_regressions() {
        let base = report("RAPL_Package0_PKG", 300.0, Some(2.0));
        let other = report("battery", 900.0, Some(2.0));
        let v = compare(Some(&base), "Ac", Some(&other), "Ac");
        let EnergyVerdict::Refused(why) = &v else {
            panic!("{v:?}");
        };
        assert!(why.contains("mismatched rails") && why.contains("RAPL_Package0_PKG"));
        assert_eq!(v.over(1.10, "baseline"), None);
        assert!(v.describe("baseline").contains("not compared"));
        // Same rail on another power source is refused too.
        let v = compare(Some(&base), "Ac", Some(&base), "Battery");
        assert!(matches!(v, EnergyVerdict::Refused(w) if w.contains("power sources")));
    }

    #[test]
    fn missing_or_unusable_readings_leave_energy_unverified() {
        let base = report("PKG", 300.0, Some(2.0));
        for v in [
            compare(None, "Ac", Some(&base), "Ac"),
            compare(Some(&base), "Ac", None, "Ac"),
            compare(None, "Ac", None, "Ac"),
            compare(Some(&report("PKG", 300.0, None)), "Ac", Some(&base), "Ac"),
            // Idle above playing: nothing to compare with.
            compare(
                Some(&report("PKG", 60.0, Some(2.0))),
                "Ac",
                Some(&base),
                "Ac",
            ),
        ] {
            assert!(matches!(v, EnergyVerdict::Unverified(_)), "{v:?}");
            assert_eq!(v.over(1.10, "x"), None);
        }
    }

    /// The battery gauge steps every tens of seconds: five idle seconds on it give idle watts
    /// of zero or of a whole step, so the net is left unverified, never compared.
    #[test]
    fn short_battery_measurements_are_unverified() {
        let battery = |idle_seconds: f64, joules: f64| EnergyReport {
            kind: "Battery".into(),
            idle_seconds,
            seconds: 90.0,
            ..report("battery", joules, Some(36.0))
        };
        // A 180 J gauge step landed in 5 s of idle: 36 W, more than playing.
        let short = battery(5.0, 900.0);
        assert_eq!(short.net_per_minute(), None);
        assert!(short.unmeasured().unwrap().contains("battery gauge"));
        let v = compare(Some(&short), "Battery", Some(&short), "Battery");
        let EnergyVerdict::Unverified(why) = &v else {
            panic!("{v:?}");
        };
        assert!(why.contains("battery gauge"), "{why}");
        // Long enough on both sides, it counts.
        let long = EnergyReport {
            idle_watts: Some(5.0),
            ..battery(60.0, 900.0)
        };
        assert_eq!(long.unmeasured(), None);
        assert_eq!(long.net_per_minute(), Some((900.0 - 450.0) * 60.0 / 90.0));
        // Package counters are exact: a short idle is fine there.
        assert_eq!(report("PKG", 300.0, Some(2.0)).unmeasured(), None);
    }
}
