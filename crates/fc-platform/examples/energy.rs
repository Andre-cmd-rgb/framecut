//! Lists the energy channels this machine exposes, then prints each channel's average power
//! over a few seconds. Headless; reads counters only.
//!
//! ```text
//! cargo run -p fc-platform --example energy -- [seconds]
//! ```

use std::time::Duration;

fn main() {
    let seconds: f64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .filter(|s: &f64| s.is_finite() && *s > 0.0)
        .unwrap_or(5.0);
    let meter = fc_platform::energy_meter();
    if meter.is_empty() {
        println!("no energy counters on this machine");
        return;
    }
    let headline = meter.headline();
    for (i, c) in meter.channels().iter().enumerate() {
        let mark = if Some(i) == headline {
            " (headline)"
        } else {
            ""
        };
        println!("{i:2}  {:<28} {:?}{mark}", c.name, c.rail);
    }
    let start = meter.read();
    std::thread::sleep(Duration::from_secs_f64(seconds));
    let end = meter.read();
    let used = meter.used(&start, &end);
    println!("over {:.2} s:", used.seconds);
    for (i, c) in meter.channels().iter().enumerate() {
        match (used.joules[i], used.watts(i)) {
            (Some(j), Some(w)) => println!("{i:2}  {:<28} {j:9.3} J  {w:7.3} W", c.name),
            _ => println!("{i:2}  {:<28} read failed", c.name),
        }
    }
    for rail in [
        fc_platform::Rail::Cores,
        fc_platform::Rail::Gpu,
        fc_platform::Rail::Memory,
    ] {
        if let Some(j) = meter.rail_joules(&used, rail) {
            println!("    all {rail:?}: {j:9.3} J  {:7.3} W", j / used.seconds);
        }
    }
    println!("power state: {:?}", fc_platform::power_monitor().observe());
}
