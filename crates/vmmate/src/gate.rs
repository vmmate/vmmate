//! Which MCP calls may run at the same time. Per environment: reads run
//! alongside anything but an exclusive call; mutating calls run one at a time in the
//! order they arrived; exclusive calls (the environment's files are replaced or deleted)
//! run alone. Calls on different environments never wait for each other.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

/// How a call uses its environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Looks only (windows, status, screenshot, ...): never waits for other reads or for
    /// mutating calls, only for an exclusive one.
    Read,
    /// Changes the environment or its app (launch, run, click, ...): one at a time, in
    /// arrival order, alongside reads.
    Ordered,
    /// Replaces or deletes the environment's files (env_reset, env_destroy,
    /// base_snapshot): in arrival order among the mutating calls, and alone.
    Exclusive,
}

#[derive(Default)]
struct State {
    /// Next ticket handed to a mutating call, and the one whose turn it is.
    next: u64,
    serving: u64,
    /// Reads and the ordered call running now.
    shared: usize,
    exclusive: bool,
    /// An exclusive call has its turn and waits for the running reads: new reads wait.
    draining: bool,
}

#[derive(Default)]
struct Gate {
    st: Mutex<State>,
    cv: Condvar,
}

impl Gate {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn wait<'a>(&self, g: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.cv.wait(g).unwrap_or_else(|e| e.into_inner())
    }
}

/// The gates of one MCP session, by key (environment id).
#[derive(Default)]
pub struct Gates {
    map: Mutex<HashMap<String, Arc<Gate>>>,
}

impl Gates {
    /// Take a place for a call: call this in arrival order (the reader thread), then
    /// `enter` on the thread that runs the call. `key` None: no gate (a call that names
    /// no environment, e.g. env_create).
    pub fn ticket(&self, key: Option<&str>, kind: Kind) -> Ticket {
        let Some(key) = key else {
            return Ticket {
                gate: None,
                kind,
                n: 0,
            };
        };
        let gate = self
            .map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.to_string())
            .or_default()
            .clone();
        let n = if kind == Kind::Read {
            0
        } else {
            let mut st = gate.lock();
            st.next += 1;
            st.next - 1
        };
        Ticket {
            gate: Some(gate),
            kind,
            n,
        }
    }
}

impl Gates {
    /// An exclusive pass on `key` right now, or None when anything is queued on it or running
    /// there (work that must never wait: the idle reaper). Calls that arrive later queue behind
    /// it as behind any exclusive call.
    pub fn try_exclusive(&self, key: &str) -> Option<Pass> {
        let gate = self
            .map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.to_string())
            .or_default()
            .clone();
        {
            let mut st = gate.lock();
            if st.next != st.serving || st.shared > 0 || st.exclusive || st.draining {
                return None;
            }
            st.next += 1;
            st.exclusive = true;
        }
        Some(Pass::new(Some(gate), Kind::Exclusive))
    }
}

/// A call's place; `enter` waits for its turn.
pub struct Ticket {
    gate: Option<Arc<Gate>>,
    kind: Kind,
    n: u64,
}

impl Ticket {
    pub fn enter(self) -> Pass {
        if let Some(g) = &self.gate {
            let mut st = g.lock();
            match self.kind {
                Kind::Read => {
                    while st.exclusive || st.draining {
                        st = g.wait(st);
                    }
                    st.shared += 1;
                }
                Kind::Ordered => {
                    while st.serving != self.n || st.exclusive {
                        st = g.wait(st);
                    }
                    st.shared += 1;
                }
                Kind::Exclusive => {
                    while st.serving != self.n {
                        st = g.wait(st);
                    }
                    st.draining = true;
                    while st.shared > 0 {
                        st = g.wait(st);
                    }
                    st.draining = false;
                    st.exclusive = true;
                }
            }
        }
        Pass::new(self.gate, self.kind)
    }
}

thread_local! {
    /// The gate and kind of the pass the call running on this thread holds.
    static CURRENT: std::cell::RefCell<Option<(Arc<Gate>, Kind)>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` alone on the environment of the call running on this thread (R2: a launch's
/// automatic snapshot stops and clones the environment): an ordered call's pass is upgraded
/// for `f` only. New reads wait, running ones are waited for; mutating calls wait anyway (the
/// ordered call has the turn). With an exclusive pass, or none (an in-process call), `f` runs
/// as it is.
pub fn exclusive_section<R>(f: impl FnOnce() -> R) -> R {
    let Some((g, Kind::Ordered)) = CURRENT.with(|c| c.borrow().clone()) else {
        return f();
    };
    struct Undo(Arc<Gate>);
    impl Drop for Undo {
        fn drop(&mut self) {
            self.0.lock().draining = false;
            self.0.cv.notify_all();
        }
    }
    {
        let mut st = g.lock();
        st.draining = true;
        // the ordered call itself is one of `shared`
        while st.shared > 1 {
            st = g.wait(st);
        }
    }
    let _undo = Undo(g);
    f()
}

/// Held while the call runs; dropping it lets the next one in.
pub struct Pass {
    gate: Option<Arc<Gate>>,
    kind: Kind,
    /// The thread's pass before this one (restored on drop).
    prev: Option<(Arc<Gate>, Kind)>,
}

impl Pass {
    fn new(gate: Option<Arc<Gate>>, kind: Kind) -> Pass {
        let prev = gate
            .as_ref()
            .and_then(|g| CURRENT.with(|c| c.borrow_mut().replace((g.clone(), kind))));
        Pass { gate, kind, prev }
    }
}

impl Drop for Pass {
    fn drop(&mut self) {
        if self.gate.is_some() {
            let prev = self.prev.take();
            CURRENT.with(|c| *c.borrow_mut() = prev);
        }
        if let Some(g) = &self.gate {
            let mut st = g.lock();
            match self.kind {
                Kind::Read => st.shared -= 1,
                Kind::Ordered => {
                    st.shared -= 1;
                    st.serving += 1;
                }
                Kind::Exclusive => {
                    st.exclusive = false;
                    st.serving += 1;
                }
            }
            drop(st);
            g.cv.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    #[test]
    fn try_exclusive_never_waits_and_later_calls_queue_behind_it() {
        let gates = Gates::default();
        // a running call or a queued one: no pass
        let running = gates.ticket(Some("e"), Kind::Ordered).enter();
        assert!(gates.try_exclusive("e").is_none());
        let queued = gates.ticket(Some("e"), Kind::Ordered);
        drop(running);
        assert!(gates.try_exclusive("e").is_none(), "a call is queued");
        drop(queued.enter());
        let read = gates.ticket(Some("e"), Kind::Read).enter();
        assert!(gates.try_exclusive("e").is_none(), "a read runs");
        drop(read);
        // idle: a pass; a launch arriving meanwhile waits for it
        let pass = gates.try_exclusive("e").expect("idle gate");
        assert!(gates.try_exclusive("e").is_none());
        let t = gates.ticket(Some("e"), Kind::Ordered);
        let t0 = Instant::now();
        std::thread::scope(|s| {
            let h = s.spawn(move || {
                let _p = t.enter();
                t0.elapsed()
            });
            std::thread::sleep(Duration::from_millis(60));
            drop(pass);
            assert!(h.join().unwrap() >= Duration::from_millis(50));
        });
        assert!(gates.try_exclusive("e").is_some(), "idle again");
        assert!(gates.try_exclusive("other").is_some());
    }

    /// Run `calls` (kind, ms) on threads, tickets taken in order; returns each call's
    /// (start, end) in ms since the start. Later calls reach `enter` first, so an order
    /// must come from the tickets, not from thread scheduling.
    fn run(calls: &[(&str, Kind, u64)]) -> Vec<(u128, u128)> {
        run_staggered(calls, |i| (calls.len() - i) as u64 * 3)
    }

    fn run_staggered(
        calls: &[(&str, Kind, u64)],
        delay: impl Fn(usize) -> u64 + Sync,
    ) -> Vec<(u128, u128)> {
        let gates = Gates::default();
        let t0 = Instant::now();
        let tickets: Vec<Ticket> = calls
            .iter()
            .map(|(k, kind, _)| gates.ticket(Some(k), *kind))
            .collect();
        std::thread::scope(|s| {
            let hs: Vec<_> = tickets
                .into_iter()
                .zip(calls)
                .enumerate()
                .map(|(i, (t, (_, _, ms)))| {
                    let delay = &delay;
                    s.spawn(move || {
                        std::thread::sleep(Duration::from_millis(delay(i)));
                        let _p = t.enter();
                        let a = t0.elapsed().as_millis();
                        std::thread::sleep(Duration::from_millis(*ms));
                        (a, t0.elapsed().as_millis())
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        })
    }

    #[test]
    fn reads_do_not_wait_for_slow_reads_or_writes() {
        let r = run(&[
            ("a", Kind::Read, 300),
            ("a", Kind::Ordered, 300),
            ("a", Kind::Read, 0),
        ]);
        assert!(r[2].1 < 150, "the quick read waited: {r:?}");
    }

    #[test]
    fn mutating_calls_on_one_environment_keep_their_order() {
        let r = run(&[
            ("a", Kind::Ordered, 120),
            ("a", Kind::Ordered, 0),
            ("a", Kind::Ordered, 30),
        ]);
        assert!(
            r[1].0 >= r[0].1,
            "second started before the first ended: {r:?}"
        );
        assert!(r[2].0 >= r[1].1, "{r:?}");
    }

    #[test]
    fn environments_do_not_wait_for_each_other() {
        let r = run(&[("a", Kind::Ordered, 300), ("b", Kind::Ordered, 0)]);
        assert!(r[1].1 < 150, "{r:?}");
    }

    #[test]
    fn exclusive_runs_alone_and_in_turn() {
        // The read is running when the exclusive call and the others arrive.
        let r = run_staggered(
            &[
                ("a", Kind::Read, 150),
                ("a", Kind::Exclusive, 50),
                ("a", Kind::Read, 0),
                ("a", Kind::Ordered, 0),
            ],
            |i| i as u64 * 20,
        );
        // waits for the running read, and what came after waits for it
        assert!(r[1].0 >= r[0].1, "{r:?}");
        assert!(r[2].0 >= r[1].1 && r[3].0 >= r[1].1, "{r:?}");
    }

    /// R2: an ordered call's exclusive section waits for the running read and holds new reads
    /// back until it ends; outside it, reads run alongside the call. Channels, no sleeps.
    #[test]
    fn an_exclusive_section_drains_reads_only_while_it_runs() {
        use std::sync::atomic::AtomicBool;
        use std::sync::mpsc;
        let gates = Gates::default();
        let read = gates.ticket(Some("e"), Kind::Read).enter();
        let call = gates.ticket(Some("e"), Kind::Ordered);
        let (read_gone, over) = (AtomicBool::new(false), AtomicBool::new(false));
        let (read_gone, over) = (&read_gone, &over);
        let (in_tx, in_rx) = mpsc::channel::<()>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let (end_tx, end_rx) = mpsc::channel::<()>();
        std::thread::scope(|s| {
            let caller = s.spawn(move || {
                let _p = call.enter();
                exclusive_section(|| {
                    // the read that was running has ended before the section starts
                    assert!(read_gone.load(Ordering::SeqCst));
                    in_tx.send(()).unwrap();
                    go_rx.recv().unwrap();
                    over.store(true, Ordering::SeqCst);
                });
                // the call goes on after its section until the main thread has read again
                end_rx.recv().unwrap();
            });
            read_gone.store(true, Ordering::SeqCst);
            drop(read);
            in_rx.recv().unwrap();
            // a read arriving during the section enters only once it has ended
            let gates = &gates;
            let reader = s.spawn(move || {
                let _p = gates.ticket(Some("e"), Kind::Read).enter();
                assert!(over.load(Ordering::SeqCst));
            });
            go_tx.send(()).unwrap();
            reader.join().unwrap();
            // after the section, with the call still running, a read does not wait
            drop(gates.ticket(Some("e"), Kind::Read).enter());
            end_tx.send(()).unwrap();
            caller.join().unwrap();
        });
        // no pass on this thread: f runs as it is
        assert_eq!(exclusive_section(|| 7), 7);
    }

    #[test]
    fn no_key_means_no_gate() {
        let gates = Gates::default();
        let n = AtomicUsize::new(0);
        let t0 = Instant::now();
        std::thread::scope(|s| {
            for _ in 0..4 {
                let t = gates.ticket(None, Kind::Exclusive);
                s.spawn(|| {
                    let _p = t.enter();
                    n.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(100));
                });
            }
        });
        assert_eq!(n.load(Ordering::SeqCst), 4);
        assert!(t0.elapsed() < Duration::from_millis(350), "ran one by one");
    }
}
