//! Prints the current power observation and profile, then each change until Ctrl+C.
//! Unplug or plug in the charger, or toggle battery saver, to see live switching.

use std::sync::Arc;

use fc_power::{PowerPolicy, UserOverride};

fn main() {
    let monitor: Arc<dyn fc_power::PowerMonitor> = Arc::from(fc_platform::power_monitor());
    let machine = fc_platform::machine_info();
    let policy = PowerPolicy::new(monitor.observe(), UserOverride::Automatic, machine);
    println!("{machine:?}");
    println!("{:?}", monitor.observe());
    println!("{:#?}", policy.current());
    println!("battery: {:?}", monitor.battery());

    let _sub = policy.subscribe(|p| println!("profile changed -> {:?} ({p:?})", p.kind));
    let (m, p) = (Arc::clone(&monitor), policy.clone());
    let _watch = monitor
        .watch(Box::new(move || {
            let o = m.observe();
            println!("observation: {o:?}");
            p.observe(o);
        }))
        .expect("watch power changes");
    if std::env::args().any(|a| a == "--once") {
        return;
    }
    println!("watching for changes (Ctrl+C to stop)...");
    loop {
        std::thread::park();
    }
}
