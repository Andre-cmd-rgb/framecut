//! The live policy: current profile plus change notifications.

use std::fmt;
use std::sync::{Arc, Mutex, Weak};

use crate::{MachineInfo, PowerMonitor, PowerObservation, PowerProfile, UserOverride, decide};

type Listener = Box<dyn Fn(&PowerProfile) + Send + Sync>;

struct State {
    observation: PowerObservation,
    user: UserOverride,
    profile: PowerProfile,
    listeners: Vec<(u64, Arc<Listener>)>,
    next_listener: u64,
    /// Bumped on every profile change.
    generation: u64,
    /// The last generation the listeners were told about.
    delivered: u64,
    /// A thread is calling listeners. Changes made meanwhile are delivered by that thread.
    notifying: bool,
}

/// Holds the current profile. Cheap to clone; all clones share state.
///
/// Changes are applied by consumers at their next safe point (next frame request, decoder
/// session or background job). Listeners are called on the thread that reported the change
/// and must not block. Notifications never overlap: when changes arrive from several threads
/// at once, one thread delivers them in order, and each listener's last call carries the
/// current profile. A listener may read the policy or change it; such a change is delivered
/// after the current round.
#[derive(Clone)]
pub struct PowerPolicy {
    machine: MachineInfo,
    state: Arc<Mutex<State>>,
    /// Held while [`refresh`](Self::refresh) reads the monitor and applies the reading, so
    /// a reading never replaces a newer one. Never held while listeners run.
    reading: Arc<Mutex<()>>,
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
                generation: 0,
                delivered: 0,
                notifying: false,
            })),
            reading: Arc::default(),
        }
    }

    pub fn current(&self) -> PowerProfile {
        self.lock().profile
    }

    /// The machine the profiles are for.
    pub fn machine(&self) -> MachineInfo {
        self.machine
    }

    pub fn observation(&self) -> PowerObservation {
        self.lock().observation
    }

    /// Feeds a new observation. Returns the new profile if it changed; listeners are notified
    /// only on change.
    pub fn observe(&self, observation: PowerObservation) -> Option<PowerProfile> {
        self.update(|s| s.observation = observation)
    }

    /// Reads `monitor` and applies what it says: what its change callback should call.
    ///
    /// The monitor may call back from several threads at once. Readings applied through here
    /// never overlap, so the last one read is the last one applied; reading first and then
    /// calling [`observe`](Self::observe) could leave the older of two readings in place
    /// until the next change.
    pub fn refresh(&self, monitor: &dyn PowerMonitor) -> Option<PowerProfile> {
        let reading = self.reading.lock().unwrap_or_else(|e| e.into_inner());
        let observation = monitor.observe();
        let next = self.apply(|s| s.observation = observation);
        drop(reading);
        self.deliver(next)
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
        let next = self.apply(change);
        self.deliver(next)
    }

    /// Changes the inputs. Returns the new profile if it changed, for
    /// [`deliver`](Self::deliver).
    fn apply(&self, change: impl FnOnce(&mut State)) -> Option<PowerProfile> {
        let mut s = self.lock();
        change(&mut s);
        let next = decide(&s.observation, s.user, self.machine);
        if next == s.profile {
            return None;
        }
        s.profile = next;
        s.generation += 1;
        Some(next)
    }

    /// Tells the listeners about `changed`, unless another thread already did, or is telling
    /// them something: it delivers this after its current round.
    fn deliver(&self, changed: Option<PowerProfile>) -> Option<PowerProfile> {
        let next = changed?;
        let mut s = self.lock();
        if s.notifying {
            return Some(next);
        }
        s.notifying = true;
        let mut delivering = Delivering(Some(&self.state));
        while s.delivered != s.generation {
            s.delivered = s.generation;
            let profile = s.profile;
            let listeners: Vec<_> = s.listeners.iter().map(|(_, l)| Arc::clone(l)).collect();
            // Notify outside the lock so listeners may read or change the policy.
            drop(s);
            for l in listeners {
                l(&profile);
            }
            s = self.lock();
        }
        s.notifying = false;
        delivering.0 = None;
        Some(next)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Clears `notifying` if a listener panics, so later changes are still delivered.
struct Delivering<'a>(Option<&'a Mutex<State>>);

impl Drop for Delivering<'_> {
    fn drop(&mut self) {
        if let Some(state) = self.0 {
            state.lock().unwrap_or_else(|e| e.into_inner()).notifying = false;
        }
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

    #[test]
    fn changes_made_by_a_listener_arrive_after_the_current_one() {
        let policy = PowerPolicy::new(PowerObservation::DESKTOP, UserOverride::Automatic, LAPTOP);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (p2, s2) = (policy.clone(), Arc::clone(&seen));
        let _sub = policy.subscribe(move |profile| {
            s2.lock().unwrap().push(profile.kind);
            if profile.kind == ProfileKind::Battery {
                // Delivered after this call returns: no nesting, no deadlock.
                p2.set_user_override(UserOverride::AlwaysPluggedIn);
                assert_eq!(s2.lock().unwrap().len(), 1);
            }
        });
        policy.set_user_override(UserOverride::AlwaysBattery);
        assert_eq!(
            *seen.lock().unwrap(),
            [ProfileKind::Battery, ProfileKind::PluggedIn]
        );
        assert_eq!(policy.current().kind, ProfileKind::PluggedIn);
    }

    #[test]
    fn last_notification_matches_current_under_concurrent_changes() {
        let policy = PowerPolicy::new(PowerObservation::DESKTOP, UserOverride::Automatic, LAPTOP);
        let last = Arc::new(Mutex::new(None));
        let busy = Arc::new(AtomicUsize::new(0));
        let (l2, b2) = (Arc::clone(&last), Arc::clone(&busy));
        let _sub = policy.subscribe(move |profile| {
            assert_eq!(b2.fetch_add(1, Ordering::SeqCst), 0, "overlapping calls");
            std::thread::yield_now();
            *l2.lock().unwrap() = Some(profile.kind);
            b2.fetch_sub(1, Ordering::SeqCst);
        });
        let threads: Vec<_> = (0..4)
            .map(|t| {
                let p = policy.clone();
                std::thread::spawn(move || {
                    for i in 0..200 {
                        p.set_user_override(if (i + t) % 2 == 0 {
                            UserOverride::AlwaysBattery
                        } else {
                            UserOverride::AlwaysPluggedIn
                        });
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(*last.lock().unwrap(), Some(policy.current().kind));
    }

    /// A machine whose charger is pulled between two callbacks: the first one's reading says
    /// plugged in and takes long, the second one's says battery.
    #[derive(Debug)]
    struct Unplugging {
        reads: AtomicUsize,
        first_started: std::sync::mpsc::SyncSender<()>,
        first_may_end: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl PowerMonitor for Unplugging {
        fn observe(&self) -> PowerObservation {
            if self.reads.fetch_add(1, Ordering::SeqCst) == 0 {
                self.first_started.send(()).unwrap();
                // Ends once the other callback had every chance to get ahead.
                let _ = self
                    .first_may_end
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_millis(200));
                return PowerObservation::DESKTOP;
            }
            PowerObservation {
                source: PowerSource::Battery,
                ..PowerObservation::DESKTOP
            }
        }

        fn watch(
            &self,
            _: Box<dyn Fn() + Send + Sync>,
        ) -> Result<Box<dyn crate::WatchGuard>, String> {
            Err("not watched here".to_string())
        }
    }

    #[test]
    fn an_older_reading_never_replaces_a_newer_one() {
        let policy = PowerPolicy::new(PowerObservation::DESKTOP, UserOverride::Automatic, LAPTOP);
        let (first_started, started) = std::sync::mpsc::sync_channel(1);
        let (may_end, first_may_end) = std::sync::mpsc::channel();
        let monitor = Arc::new(Unplugging {
            reads: AtomicUsize::new(0),
            first_started,
            first_may_end: Mutex::new(first_may_end),
        });
        let (p, m) = (policy.clone(), Arc::clone(&monitor));
        let slow = std::thread::spawn(move || p.refresh(&*m));
        started.recv().unwrap();
        policy.refresh(&*monitor);
        let _ = may_end.send(());
        slow.join().unwrap();
        assert_eq!(policy.observation().source, PowerSource::Battery);
        assert_eq!(policy.current().kind, ProfileKind::Battery);
    }

    #[test]
    fn a_panicking_listener_does_not_stop_later_notifications() {
        let policy = PowerPolicy::new(PowerObservation::DESKTOP, UserOverride::Automatic, LAPTOP);
        let calls = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&calls);
        let _sub = policy.subscribe(move |_| {
            if c.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("first call panics");
            }
        });
        let p2 = policy.clone();
        let first = std::thread::spawn(move || p2.set_user_override(UserOverride::AlwaysBattery));
        assert!(first.join().is_err());
        policy.set_user_override(UserOverride::AlwaysPluggedIn);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
