//! Startup wiring for the power policy: the platform monitor feeds the policy, and profile
//! changes reach the UI through a channel, as does the machine going to sleep. The monitor
//! calls back on change; nothing polls.

use std::sync::Arc;

use fc_power::{
    PowerMonitor, PowerPolicy, PowerProfile, SleepEvent, Subscription, UserOverride, WatchGuard,
};
use futures::StreamExt;
use futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use gpui::{Context, Task};

use crate::workspace::Workspace;

/// Keeps the platform watches and the policy subscription alive.
pub struct PowerWatch {
    pub policy: PowerPolicy,
    /// Sleep and resume, until [`follow_sleep`](Self::follow_sleep) takes them.
    sleep: Option<UnboundedReceiver<SleepEvent>>,
    _subscription: Subscription,
    _guards: Vec<Box<dyn WatchGuard>>,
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
    follow(Arc::from(fc_platform::power_monitor()), changes)
}

fn follow(monitor: Arc<dyn PowerMonitor>, changes: UnboundedSender<PowerProfile>) -> PowerWatch {
    let policy = PowerPolicy::new(
        monitor.observe(),
        UserOverride::Automatic,
        fc_platform::machine_info(),
    );
    let subscription = policy.subscribe(move |profile| {
        let _ = changes.unbounded_send(*profile);
    });
    let mut guards = Vec::new();
    let (m, p) = (Arc::clone(&monitor), policy.clone());
    match monitor.watch(Box::new(move || {
        p.refresh(&*m);
    })) {
        Ok(guard) => {
            guards.push(guard);
            // Nobody was called back for a change between the first reading and the watch.
            policy.refresh(&*monitor);
        }
        Err(e) => log::warn!("power changes will not be followed ({e})"),
    }
    let (sleep_tx, sleep) = mpsc::unbounded();
    guards.extend(monitor.watch_sleep(Box::new(move |event| {
        let _ = sleep_tx.unbounded_send(event);
    })));
    PowerWatch {
        policy,
        sleep: Some(sleep),
        _subscription: subscription,
        _guards: guards,
    }
}

impl PowerWatch {
    /// Pauses playback when the machine goes to sleep, so that it doesn't start talking when
    /// the lid opens, nor jump ahead by the time it slept.
    pub fn follow_sleep(&mut self, cx: &mut Context<Workspace>) -> Task<()> {
        let events = self.sleep.take();
        cx.spawn(async move |this, cx| {
            let Some(mut events) = events else { return };
            while let Some(event) = events.next().await {
                log::info!("power: {event:?}");
                if event == SleepEvent::Suspending
                    && this.update(cx, |ws, cx| ws.pause_all(cx)).is_err()
                {
                    break;
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    use fc_power::{PowerObservation, PowerSource, ProfileKind};

    /// Unplugged between the first reading and the moment the watch starts.
    #[derive(Debug, Default)]
    struct UnpluggedEarly {
        watched: AtomicBool,
    }

    #[derive(Debug)]
    struct Guard;
    impl WatchGuard for Guard {}

    impl PowerMonitor for UnpluggedEarly {
        fn observe(&self) -> PowerObservation {
            PowerObservation {
                source: if self.watched.load(Ordering::SeqCst) {
                    PowerSource::Battery
                } else {
                    PowerSource::Ac
                },
                ..PowerObservation::DESKTOP
            }
        }

        fn watch(&self, _: Box<dyn Fn() + Send + Sync>) -> Result<Box<dyn WatchGuard>, String> {
            self.watched.store(true, Ordering::SeqCst);
            Ok(Box::new(Guard))
        }

        fn watch_sleep(
            &self,
            on_event: Box<dyn Fn(SleepEvent) + Send + Sync>,
        ) -> Option<Box<dyn WatchGuard>> {
            on_event(SleepEvent::Suspending);
            Some(Box::new(Guard))
        }
    }

    #[test]
    fn a_change_while_the_watch_starts_is_not_missed() {
        let (tx, mut rx) = mpsc::unbounded();
        let mut watch = follow(Arc::new(UnpluggedEarly::default()), tx);
        assert_eq!(watch.policy.current().kind, ProfileKind::Battery);
        assert_eq!(rx.try_recv().unwrap().kind, ProfileKind::Battery);
        let sleep = watch.sleep.as_mut().unwrap().try_recv();
        assert_eq!(sleep.unwrap(), SleepEvent::Suspending);
    }
}
