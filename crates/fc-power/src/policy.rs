//! The live policy: current profile plus change notifications.

use std::fmt;
use std::sync::{Arc, Mutex, Weak};

use crate::{MachineInfo, PowerObservation, PowerProfile, UserOverride, decide};

type Listener = Box<dyn Fn(&PowerProfile) + Send + Sync>;

struct State {
    observation: PowerObservation,
    user: UserOverride,
    profile: PowerProfile,
    listeners: Vec<(u64, Arc<Listener>)>,
    next_listener: u64,
}

/// Holds the current profile. Cheap to clone; all clones share state.
///
/// Changes are applied by consumers at their next safe point (next frame request, decoder
/// session or background job). Listeners are called on the thread that reported the change
/// and must not block.
#[derive(Clone)]
pub struct PowerPolicy {
    machine: MachineInfo,
    state: Arc<Mutex<State>>,
}

impl fmt::Debug for PowerPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("PowerPolicy")
            .field("machine", &self.machine)
            .field("observation", &s.observation)
            .field("user", &s.user)
            .field("profile", &s.profile.kind)
            .field("listeners", &s.listeners.len())
            .finish()
    }
}

/// Unsubscribes when dropped.
pub struct Subscription {
    id: u64,
    state: Weak<Mutex<State>>,
}

impl fmt::Debug for Subscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Subscription({})", self.id)
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(state) = self.state.upgrade() {
            let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
            s.listeners.retain(|(id, _)| *id != self.id);
        }
    }
}

impl PowerPolicy {
    pub fn new(
        observation: PowerObservation,
        user: UserOverride,
        machine: MachineInfo,
    ) -> PowerPolicy {
        let profile = decide(&observation, user, machine);
        PowerPolicy {
            machine,
            state: Arc::new(Mutex::new(State {
                observation,
                user,
                profile,
                listeners: Vec::new(),
                next_listener: 1,
            })),
        }
    }

    pub fn current(&self) -> PowerProfile {
        self.lock().profile
    }

    pub fn observation(&self) -> PowerObservation {
        self.lock().observation
    }

    /// Feeds a new observation. Returns the new profile if it changed; listeners are notified
    /// only on change.
    pub fn observe(&self, observation: PowerObservation) -> Option<PowerProfile> {
        self.update(|s| s.observation = observation)
    }

    pub fn set_user_override(&self, user: UserOverride) -> Option<PowerProfile> {
        self.update(|s| s.user = user)
    }

    /// Calls `listener` with every future profile change.
    pub fn subscribe(
        &self,
        listener: impl Fn(&PowerProfile) + Send + Sync + 'static,
    ) -> Subscription {
        let mut s = self.lock();
        let id = s.next_listener;
        s.next_listener += 1;
        s.listeners.push((id, Arc::new(Box::new(listener))));
        Subscription {
            id,
            state: Arc::downgrade(&self.state),
        }
    }

    fn update(&self, change: impl FnOnce(&mut State)) -> Option<PowerProfile> {
        let (profile, listeners) = {
            let mut s = self.lock();
            change(&mut s);
            let next = decide(&s.observation, s.user, self.machine);
            if next == s.profile {
                return None;
            }
            s.profile = next;
            (
                next,
                s.listeners
                    .iter()
                    .map(|(_, l)| Arc::clone(l))
                    .collect::<Vec<_>>(),
            )
        };
        // Notify outside the lock so listeners may read the policy.
        for l in listeners {
            l(&profile);
        }
        Some(profile)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PowerSource, ProfileKind};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const LAPTOP: MachineInfo = MachineInfo {
        physical_cores: 8,
        logical_cpus: 16,
    };

    #[test]
    fn notifies_only_on_change() {
        let policy = PowerPolicy::new(PowerObservation::DESKTOP, UserOverride::Automatic, LAPTOP);
        let calls = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&calls);
        let p2 = policy.clone();
        let _sub = policy.subscribe(move |profile| {
            // Listeners may read the policy without deadlocking.
            assert_eq!(p2.current(), *profile);
            c.fetch_add(1, Ordering::SeqCst);
        });

        assert!(policy.observe(PowerObservation::DESKTOP).is_none());
        let unplugged = PowerObservation {
            source: PowerSource::Battery,
            ..PowerObservation::DESKTOP
        };
        assert_eq!(
            policy.observe(unplugged).unwrap().kind,
            ProfileKind::Battery
        );
        assert!(policy.observe(unplugged).is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            policy
                .set_user_override(UserOverride::AlwaysPluggedIn)
                .unwrap()
                .kind,
            ProfileKind::PluggedIn
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn dropping_subscription_stops_notifications() {
        let policy = PowerPolicy::new(PowerObservation::DESKTOP, UserOverride::Automatic, LAPTOP);
        let calls = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&calls);
        let sub = policy.subscribe(move |_| {
            c.fetch_add(1, Ordering::SeqCst);
        });
        drop(sub);
        policy.set_user_override(UserOverride::AlwaysBattery);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}
