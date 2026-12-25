//! Holding the daemon still while nobody needs it.
//!
//! A phone that doesn't freeze the apps nobody uses lets them run, at the
//! battery's expense, and ends one that keeps busy. [`rest`] does to this
//! runtime what a freeze does to a process: every worker waits, so no timer
//! fires and no socket is read, while nothing is closed or forgotten. Waking
//! is coming out of a freeze: what ran out meanwhile is due at once, and the
//! network is looked at anew.
//!
//! Whoever sends meanwhile gets no answer, so this is for an embedder that
//! something else wakes (a push).

use super::*;
use std::sync::Condvar;

/// How long the workers get to finish what they are at.
const SETTLE: Duration = Duration::from_secs(1);

#[derive(Default)]
struct State {
    /// Requests being answered, without those that only wait for an event.
    asked: usize,
    /// The rest being taken.
    current: Option<u64>,
    /// How many there were.
    count: u64,
    /// Workers holding still in it.
    held: usize,
}

struct Gate {
    state: Mutex<State>,
    changed: Condvar,
}

// carried-state: scope=process, ends=a rest with wake(), which every request calls; `asked` with each Asked
static GATE: Gate = Gate {
    state: Mutex::new(State {
        asked: 0,
        current: None,
        count: 0,
        held: 0,
    }),
    changed: Condvar::new(),
};

/// A request being answered: the daemon is awake, and stays so until this drops.
pub(super) struct Asked(&'static Gate);

impl Drop for Asked {
    fn drop(&mut self) {
        self.0.lock().asked -= 1;
    }
}

impl Gate {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn rest(&'static self, runtime: &tokio::runtime::Handle) -> bool {
        let workers = runtime.metrics().num_workers();
        let this = {
            let mut state = self.lock();
            if state.asked > 0 || state.current.is_some() {
                return state.current.is_some();
            }
            state.count += 1;
            state.held = 0;
            state.current = Some(state.count);
            state.count
        };
        for _ in 0..workers {
            // Blocks its worker on purpose, so the next one lands on another.
            runtime.spawn(async move { self.hold(this) });
        }
        let (mut state, _) = self
            .changed
            .wait_timeout_while(self.lock(), SETTLE, |state| {
                state.current == Some(this) && state.held < workers
            })
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let rests = state.current == Some(this) && state.held == workers;
        if !rests && state.current == Some(this) {
            state.current = None;
            self.changed.notify_all();
        }
        rests
    }

    fn hold(&self, this: u64) {
        let mut state = self.lock();
        if state.current != Some(this) {
            return;
        }
        state.held += 1;
        self.changed.notify_all();
        while state.current == Some(this) {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Whether it was resting.
    fn wake(&self) -> bool {
        let was = self.lock().current.take().is_some();
        if was {
            self.changed.notify_all();
        }
        was
    }
}

/// Holds the daemon in this process still until [`wake`] or the next
/// request. False when it isn't running, is answering a request, or didn't
/// come to rest within a second.
pub fn rest() -> bool {
    let Some(live) = LIVE.read().expect("live lock poisoned").clone() else {
        return false;
    };
    let pushes = || {
        let store = live.store.lock();
        store.unwrap_or_else(std::sync::PoisonError::into_inner).events.pushes()
    };
    // Who waits for an event gets it [`EVENT_SETTLE`] after it was added. A
    // message that came just now must not lie here unseen, its sender told
    // that it arrived.
    let before = pushes();
    std::thread::sleep(EVENT_SETTLE * 10);
    let rests = GATE.rest(&live.runtime);
    if rests && pushes() != before {
        wake();
        return false;
    }
    rests
}

/// Ends a [`rest`]; harmless without one.
pub fn wake() {
    if !GATE.wake() {
        return;
    }
    let live = LIVE.read().expect("live lock poisoned").clone();
    if let Some((runtime, transport)) = live.and_then(|live| Some((live.runtime, live.transport?))) {
        if let TransportMode::Iroh(manager) = transport.as_ref() {
            let manager = Arc::clone(manager);
            runtime.spawn(async move { manager.network_change().await });
        }
    }
}

/// Wakes the daemon for a request and keeps it awake while the answer is
/// held. One that only waits for an event does neither: it waits on through
/// a rest, or its callers, who ask again at once, would never let it rest.
pub(super) fn asked(method: &str) -> Option<Asked> {
    if method == "event.wait" {
        return None;
    }
    GATE.lock().asked += 1;
    let asked = Asked(&GATE);
    wake();
    Some(asked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn gate() -> &'static Gate {
        Box::leak(Box::new(Gate {
            state: Mutex::default(),
            changed: Condvar::new(),
        }))
    }

    /// Leans on how tokio hands tasks to its workers: worth a look at each
    /// tokio update.
    #[test]
    fn nothing_runs_during_a_rest_and_all_goes_on_after() {
        let gate = gate();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        let ticks = Arc::new(AtomicUsize::new(0));
        for _ in 0..8 {
            let ticks = Arc::clone(&ticks);
            runtime.spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_millis(5));
                loop {
                    interval.tick().await;
                    ticks.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(20));
            assert!(gate.rest(runtime.handle()));
            let before = ticks.load(Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!(ticks.load(Ordering::Relaxed), before);
            assert!(gate.wake());
            std::thread::sleep(Duration::from_millis(20));
            assert!(ticks.load(Ordering::Relaxed) > before);
        }
        assert!(!gate.wake());
    }

    #[test]
    fn a_worker_that_stays_busy_gives_the_rest_up() {
        let gate = gate();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.spawn(async { std::thread::sleep(SETTLE * 2) });
        std::thread::sleep(Duration::from_millis(20));
        assert!(!gate.rest(runtime.handle()));
        // The other worker is free again.
        let done = runtime.block_on(async { tokio::time::timeout(SETTLE / 2, tokio::spawn(async { 7 })).await });
        assert_eq!(done.unwrap().unwrap(), 7);
    }

    #[test]
    fn no_rest_while_a_request_is_answered() {
        let gate = gate();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .build()
            .unwrap();
        gate.lock().asked += 1;
        let asked = Asked(gate);
        assert!(!gate.rest(runtime.handle()));
        drop(asked);
        assert!(gate.rest(runtime.handle()));
        gate.wake();
    }
}
