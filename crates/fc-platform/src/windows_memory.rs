//! Memory pressure from the OS memory resource notifications.
//!
//! Windows signals a low-memory object while available physical memory is below its low
//! threshold (about 32 MiB per 4 GiB, at most 64 MiB) and a high-memory object while it is
//! above three times that. One thread sleeps on the objects without a timeout and wakes only
//! when the state changes:
//!
//! | State | Meaning | Waits for |
//! |---|---|---|
//! | [`Pressure::None`] | Memory was high when last seen | low |
//! | [`Pressure::Moderate`] | Neither low nor high at start | low or high |
//! | [`Pressure::Severe`] | Memory is low (the system is paging) | high |
//!
//! Each state waits only for objects that are unsignaled when it is entered, so the thread
//! never spins, and the gap between the thresholds works as hysteresis.

use std::sync::Arc;
use std::thread::JoinHandle;

use fc_power::Pressure;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Memory::{
    CreateMemoryResourceNotification, HighMemoryResourceNotification,
    LowMemoryResourceNotification, QueryMemoryResourceNotification,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects,
};

/// A kernel object handle, closed on drop.
struct Owned(HANDLE);

// SAFETY: kernel object handles may be waited on, signaled and closed from any thread.
unsafe impl Send for Owned {}
unsafe impl Sync for Owned {}

impl Owned {
    fn new(h: HANDLE) -> Option<Owned> {
        (!h.is_null()).then_some(Owned(h))
    }

    fn signaled(&self) -> Option<bool> {
        let mut state = 0;
        // SAFETY: `self.0` is a memory resource notification handle.
        let ok = unsafe { QueryMemoryResourceNotification(self.0, &mut state) };
        (ok != 0).then_some(state != 0)
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: closing a handle this value owns, once.
        unsafe { CloseHandle(self.0) };
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Signal {
    Low,
    High,
}

fn initial(low: bool, high: bool) -> Pressure {
    if low {
        Pressure::Severe
    } else if high {
        Pressure::None
    } else {
        Pressure::Moderate
    }
}

fn waits_for(state: Pressure) -> &'static [Signal] {
    match state {
        Pressure::None => &[Signal::Low],
        Pressure::Moderate => &[Signal::Low, Signal::High],
        Pressure::Severe => &[Signal::High],
    }
}

fn after(signal: Signal) -> Pressure {
    match signal {
        Signal::Low => Pressure::Severe,
        Signal::High => Pressure::None,
    }
}

/// The watching thread. Stops when dropped.
pub struct MemoryWatch {
    stop: Arc<Owned>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for MemoryWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MemoryWatch")
    }
}

impl MemoryWatch {
    /// Reports the current pressure through `changed` right away, on this thread, then each
    /// change from the watching thread. `None` if the OS objects or the thread are
    /// unavailable; nothing is reported then.
    pub fn start(changed: impl Fn(Pressure) + Send + 'static) -> Option<MemoryWatch> {
        // SAFETY: plain object creation; ownership passes to `Owned`.
        let (low, high, stop) = unsafe {
            (
                Owned::new(CreateMemoryResourceNotification(
                    LowMemoryResourceNotification,
                ))?,
                Owned::new(CreateMemoryResourceNotification(
                    HighMemoryResourceNotification,
                ))?,
                Owned::new(CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()))?,
            )
        };
        let state = initial(low.signaled()?, high.signaled()?);
        changed(state);
        let stop = Arc::new(stop);
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("framecut-memory-pressure".into())
            .spawn(move || run(&thread_stop, &low, &high, state, changed))
            .ok()?;
        Some(MemoryWatch {
            stop,
            thread: Some(thread),
        })
    }
}

fn run(stop: &Owned, low: &Owned, high: &Owned, mut state: Pressure, changed: impl Fn(Pressure)) {
    loop {
        let signals = waits_for(state);
        let mut handles = [stop.0; 3];
        for (slot, s) in handles[1..].iter_mut().zip(signals) {
            *slot = match s {
                Signal::Low => low.0,
                Signal::High => high.0,
            };
        }
        let count = 1 + signals.len();
        // SAFETY: `count` valid handles that outlive the wait; no timeout.
        let woke = unsafe { WaitForMultipleObjects(count as u32, handles.as_ptr(), 0, INFINITE) };
        let index = woke.wrapping_sub(WAIT_OBJECT_0) as usize;
        if index == 0 {
            return;
        }
        let Some(&signal) = signals.get(index - 1) else {
            eprintln!("framecut: memory pressure wait failed ({woke}); no longer watching");
            return;
        };
        let next = after(signal);
        if next != state {
            state = next;
            changed(state);
        }
    }
}

impl Drop for MemoryWatch {
    fn drop(&mut self) {
        // SAFETY: signaling an event this value keeps alive.
        unsafe { SetEvent(self.stop.0) };
        if let Some(thread) = self.thread.take() {
            // A listener running on the watching thread may drop the last owner; that thread
            // exits on its own once the listener returns.
            if thread.thread().id() != std::thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_conditions_with_hysteresis() {
        assert_eq!(initial(true, false), Pressure::Severe);
        assert_eq!(initial(false, true), Pressure::None);
        assert_eq!(initial(false, false), Pressure::Moderate);
        // Each state waits only for the condition that would change it, never for the one
        // that put it there (that would spin while it stays signaled).
        for signal in [Signal::Low, Signal::High] {
            assert!(!waits_for(after(signal)).contains(&signal), "{signal:?}");
        }
        assert_eq!(waits_for(Pressure::Moderate), [Signal::Low, Signal::High]);
    }

    #[test]
    fn watches_this_machine_and_stops() {
        let (tx, rx) = std::sync::mpsc::channel();
        let watch = MemoryWatch::start(move |p| {
            let _ = tx.send(p);
        })
        .expect("memory resource notifications");
        // The current state arrives right away, before any change.
        let first = rx.try_recv().expect("initial state reported synchronously");
        eprintln!("memory pressure now: {first:?}");
        drop(watch);
    }
}
