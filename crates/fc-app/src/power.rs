//! Startup wiring for the power policy: the platform monitor feeds the policy, and profile
//! changes reach the UI through a channel. The monitor calls back on change; nothing polls.

use std::sync::Arc;

use fc_power::{PowerMonitor, PowerPolicy, PowerProfile, Subscription, UserOverride, WatchGuard};
use futures::channel::mpsc::UnboundedSender;

/// Keeps the platform watch and the policy subscription alive.
pub struct PowerWatch {
    pub policy: PowerPolicy,
    _subscription: Subscription,
    _guard: Option<Box<dyn WatchGuard>>,
}

impl std::fmt::Debug for PowerWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PowerWatch")
            .field("profile", &self.policy.current().kind)
            .finish()
    }
}

/// Starts watching power changes. Every new profile is sent to `changes`.
pub fn watch(changes: UnboundedSender<PowerProfile>) -> PowerWatch {
    let monitor: Arc<dyn PowerMonitor> = Arc::from(fc_platform::power_monitor());
    let policy = PowerPolicy::new(
        monitor.observe(),
        UserOverride::Automatic,
        fc_platform::machine_info(),
    );
    let subscription = policy.subscribe(move |profile| {
        let _ = changes.unbounded_send(*profile);
    });
    let (m, p) = (Arc::clone(&monitor), policy.clone());
    let guard = match monitor.watch(Box::new(move || {
        p.observe(m.observe());
    })) {
        Ok(g) => Some(g),
        Err(e) => {
            eprintln!("framecut: power changes will not be followed ({e})");
            None
        }
    };
    PowerWatch {
        policy,
        _subscription: subscription,
        _guard: guard,
    }
}
