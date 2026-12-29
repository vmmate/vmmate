//! BET-STALL S9/S10 (`VMMATE_D3D12_APP_LATENCY`, default on, `0` off; docs/designs/bet-stall.md): a
//! D3D12 swap chain's frame-latency wait runs on the app's thread inside Present, as DXGI's
//! maximum frame latency does, instead of on the device's queue thread.
//!
//! Before: the queue thread runs a queued Present's job, records it and then waits for the GPU to
//! finish the frame `latency` Presents back (stall audit S9). While it waits it replays nothing,
//! so the next frame's ExecuteCommandLists, Signals and copy-queue work wait behind the GPU, and
//! the app's Present waits a second time when `latency` Presents are queued behind it (S10,
//! `present_room`). Two throttles in a row: the app may run up to twice the frame latency ahead
//! of the GPU, and the queue thread feeds the executor in bursts.
//!
//! After: the queue thread records a Present and hands this gate a ticket for that frame's fence,
//! and never waits for the GPU. The app's Present `n` queues its job and then waits, with no
//! lock held, until the queue thread recorded Present `n - latency` (which also bounds the
//! queued Presents, as `present_room` did) and then for that frame's fence. One throttle at the
//! place Windows has it, after the frame is queued as on Windows (DXGI's queue holds frame `n`'s
//! work while Present blocks; DXVK presents before SyncFrameLatency).
//!
//! The gate is generic over the ticket so the tests run on any host.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// `VMMATE_D3D12_APP_LATENCY` (read once): on unless exactly `0` (the kill switch).
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| switch_on(std::env::var("VMMATE_D3D12_APP_LATENCY").ok().as_deref()))
}

fn switch_on(v: Option<&str>) -> bool {
    v != Some("0")
}

/// How long an app's Present waits for the queue thread to record an earlier Present before it
/// goes on without the frame-latency wait (a Present held behind a cross-queue Wait that never
/// comes; `present_room` would wait forever there).
pub const RECORD_TIMEOUT: Duration = Duration::from_secs(10);

/// Tickets a gate keeps: frame latency is at most 16, and Present `n` is queued (and may be
/// recorded) before its wait takes the ticket of `n - 16`, so 17 can be live at once.
const KEEP: usize = 17;

/// Presents recorded ahead of a gap a gate keeps before it gives up on the missing number.
const EARLY: usize = 64;

/// One swap chain's Presents between the app's thread and the queue thread.
pub struct Gate<T> {
    s: Mutex<State<T>>,
    cv: Condvar,
}

struct State<T> {
    /// Presents numbered so far (the last one's number).
    begun: u64,
    /// Every Present up to this number was recorded (or dropped).
    recorded: u64,
    /// Presents recorded out of order, past a gap (one that returned early while an earlier
    /// one's job was still queued), with their tickets.
    early: BTreeMap<u64, Option<T>>,
    /// Tickets of recorded Presents nobody took yet, oldest first.
    tickets: VecDeque<(u64, T)>,
}

impl<T> Default for Gate<T> {
    fn default() -> Self {
        Gate {
            s: Mutex::new(State {
                begun: 0,
                recorded: 0,
                early: BTreeMap::new(),
                tickets: VecDeque::new(),
            }),
            cv: Condvar::new(),
        }
    }
}

impl<T> Gate<T> {
    /// Numbers the app's next Present (1, 2, ...; 0 when the gate's lock is poisoned, which
    /// waits for nothing).
    pub fn begin(&self) -> u64 {
        let Ok(mut s) = self.s.lock() else { return 0 };
        s.begun += 1;
        s.begun
    }

    /// The queue thread recorded Present `n`; `t` waits for its frame (None: nothing to wait
    /// for, or its job was dropped). A Present that returns early records before an earlier
    /// one's queued job: the gate counts a Present as recorded only once every earlier one is,
    /// and keeps the late one's ticket (review B2). A number recorded before is ignored.
    pub fn recorded(&self, n: u64, t: Option<T>) {
        let Ok(mut s) = self.s.lock() else { return };
        if n <= s.recorded || s.early.contains_key(&n) {
            return;
        }
        s.early.insert(n, t);
        // a number that never comes (its job lost without its guard): stop waiting for it
        if s.early.len() > EARLY
            && let Some(&first) = s.early.keys().next()
        {
            s.recorded = first - 1;
        }
        loop {
            let next = s.recorded + 1;
            let Some(t) = s.early.remove(&next) else {
                break;
            };
            s.recorded = next;
            if let Some(t) = t {
                s.tickets.push_back((next, t));
            }
        }
        // tickets nobody takes any more (the app's latency shrank)
        while s.tickets.len() > KEEP {
            s.tickets.pop_front();
        }
        drop(s);
        self.cv.notify_all();
    }

    /// [`Self::turn_unless`] on a device that stays.
    #[cfg(test)]
    pub fn turn(&self, n: u64, latency: u32, timeout: Duration) -> Option<T> {
        self.turn_unless(n, latency, timeout, || false)
    }

    /// The app's Present `n`, after its job is queued: waits until the queue thread recorded
    /// Present `n - latency` and takes its ticket (None: there is no such Present, it had no
    /// ticket, `timeout` passed, or `gone` says the device was removed). The caller waits on the
    /// ticket with no lock held. `gone` runs under the lock and must only read.
    pub fn turn_unless(
        &self,
        n: u64,
        latency: u32,
        timeout: Duration,
        gone: impl Fn() -> bool,
    ) -> Option<T> {
        let want = n.checked_sub(u64::from(latency.max(1)))?;
        if want == 0 {
            return None;
        }
        let mut s = self.s.lock().ok()?;
        let end = Instant::now() + timeout;
        while s.recorded < want {
            if gone() {
                return None;
            }
            let left = end
                .checked_duration_since(Instant::now())?
                .min(vmmate_d3d12::qwait::RECHECK);
            s = self.cv.wait_timeout(s, left).ok()?.0;
        }
        while s.tickets.front().is_some_and(|&(m, _)| m < want) {
            s.tickets.pop_front();
        }
        match s.tickets.front() {
            Some(&(m, _)) if m == want => s.tickets.pop_front().map(|(_, t)| t),
            _ => None,
        }
    }
}

/// Records Present `n` in its gate when dropped, with the ticket [`Self::set`] gave (none by
/// default): a queued Present's job holds it, so the app's wait ends even when the job panics
/// or is dropped unrun.
pub struct Recorded<T> {
    gate: std::sync::Arc<Gate<T>>,
    n: u64,
    t: Option<T>,
}

impl<T> Recorded<T> {
    pub fn new(gate: std::sync::Arc<Gate<T>>, n: u64) -> Self {
        Recorded { gate, n, t: None }
    }

    /// The ticket for this Present's frame.
    pub fn set(&mut self, t: Option<T>) {
        self.t = t;
    }
}

impl<T> Drop for Recorded<T> {
    fn drop(&mut self) {
        self.gate.recorded(self.n, self.t.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn switch_is_on_unless_zero() {
        assert!(switch_on(None));
        assert!(switch_on(Some("1")));
        assert!(switch_on(Some("")));
        assert!(!switch_on(Some("0")));
    }

    #[test]
    fn the_first_presents_of_a_chain_do_not_wait() {
        let g = Gate::<u64>::default();
        for n in 1..=3 {
            assert_eq!(g.begin(), n);
            assert_eq!(g.turn(n, 3, Duration::ZERO), None);
        }
    }

    #[test]
    fn present_n_takes_the_ticket_of_present_n_minus_latency() {
        let g = Gate::<u64>::default();
        for n in 1..=5 {
            g.begin();
            g.recorded(n, Some(100 + n));
        }
        assert_eq!(g.turn(6, 3, Duration::ZERO), Some(103));
        assert_eq!(g.turn(7, 3, Duration::ZERO), Some(104));
        // taken once
        assert_eq!(g.turn(7, 3, Duration::ZERO), None);
        assert_eq!(g.turn(8, 3, Duration::ZERO), Some(105));
        // a dropped Present's job left no ticket: nothing to wait for
        g.recorded(6, None);
        // a duplicate record changes nothing
        g.recorded(6, Some(999));
        assert_eq!(g.turn(9, 3, Duration::ZERO), None);
    }

    /// Review B2: Present 3 returns early (no back buffer) while Present 2's job is still
    /// queued. Present 5 (latency 3) must still wait for Present 2 and its frame.
    #[test]
    fn an_early_present_does_not_skip_the_one_queued_before_it() {
        let g = Arc::new(Gate::<u64>::default());
        for _ in 1..=5 {
            g.begin();
        }
        g.recorded(1, Some(101));
        g.recorded(3, None);
        assert_eq!(g.turn(4, 3, Duration::ZERO), Some(101));
        let late = g.clone();
        let queue = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            late.recorded(2, Some(102));
        });
        let t0 = Instant::now();
        assert_eq!(
            g.turn(5, 3, RECORD_TIMEOUT),
            Some(102),
            "Present 2's late ticket"
        );
        assert!(
            t0.elapsed() >= Duration::from_millis(15),
            "waited for Present 2's job"
        );
        queue.join().unwrap();
        // Present 3 had no ticket; 2 and 3 count as recorded now
        assert_eq!(g.turn(6, 3, Duration::ZERO), None);
        g.recorded(3, Some(999));
        assert_eq!(
            g.turn(6, 3, Duration::ZERO),
            None,
            "a duplicate changes nothing"
        );
    }

    /// Review A1: at the largest latency (16) Present 17 is queued, and may be recorded, before
    /// its wait takes Present 1's ticket: 17 tickets are live and none may be pruned.
    #[test]
    fn the_largest_latency_keeps_the_ticket_its_wait_needs() {
        let g = Gate::<u64>::default();
        for n in 1..=17 {
            assert_eq!(g.begin(), n);
            g.recorded(n, Some(100 + n));
        }
        assert_eq!(g.turn(17, 16, Duration::ZERO), Some(101));
    }

    /// Review A2: com.rs `present_queued` queues Present `n`'s job before the app's frame-latency
    /// wait (the first night A/B's p99 came from waiting first, bet-stall.md section 4.1).
    #[test]
    fn present_queued_queues_before_it_waits() {
        let src = include_str!("com.rs");
        let start = src
            .find("fn present_queued(")
            .expect("present_queued in com.rs");
        let body = &src[start..];
        let body = &body[..body.find("\n    fn ").unwrap_or(body.len())];
        let code = |pat: &str| {
            body.lines()
                .scan(0, |at, l| {
                    let here = *at;
                    *at += l.len() + 1;
                    Some((here, l))
                })
                .find(|(_, l)| !l.trim_start().starts_with("//") && l.contains(pat))
                .map(|(at, _)| at)
                .unwrap_or_else(|| panic!("{pat} in present_queued"))
        };
        assert!(
            code(".queue_op(") < code(".turn_unless(n, latency"),
            "Present n is queued before the app waits for frame n - latency"
        );
    }

    #[test]
    fn a_number_that_never_comes_stops_holding_the_gate() {
        let g = Gate::<u64>::default();
        let last = EARLY as u64 + 2;
        for n in 2..=last {
            g.recorded(n, Some(n));
        }
        assert_eq!(g.turn(last + 1, 1, Duration::ZERO), Some(last));
    }

    #[test]
    fn a_dropped_job_still_records_its_present() {
        let g = Arc::new(Gate::<u64>::default());
        let mut r = Recorded::new(g.clone(), 1);
        r.set(Some(7));
        drop(r);
        drop(Recorded::new(g.clone(), 2));
        assert_eq!(g.turn(4, 3, Duration::ZERO), Some(7));
        assert_eq!(
            g.turn(5, 3, Duration::ZERO),
            None,
            "recorded without a ticket"
        );
    }

    #[test]
    fn a_present_the_queue_thread_never_records_times_out() {
        let g = Gate::<u64>::default();
        let t0 = Instant::now();
        assert_eq!(g.turn(4, 3, Duration::from_millis(30)), None);
        assert!(t0.elapsed() >= Duration::from_millis(30));
    }

    /// How the frame loop of [`run`] throttles the app.
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Mode {
        /// Switch off: the queue thread waits for frame `n - latency` after recording Present
        /// `n`, behind `present_room`.
        Queue,
        /// The gate as first shipped: the app waits for frame `n - latency`, then queues
        /// Present `n`.
        WaitThenQueue,
        /// The gate (com.rs `present_queued`): the app queues Present `n`, then waits for
        /// frame `n - latency`, as DXGI and DXVK do.
        QueueThenWait,
    }

    /// What one run of [`run`] saw.
    struct Seen {
        /// Time the queue thread spent blocked on the GPU.
        blocked: Duration,
        /// Most frames the app was ahead of the GPU when a Present returned.
        ahead: u64,
        /// Most frames the queue thread had recorded past the one the app's wait ended on, when
        /// that wait ended (the work the GPU holds as it frees a frame).
        lead: u64,
    }

    /// One run of the frame loop against a fake GPU (frames of `gpu` each, back to back from the
    /// start, so the app is always ahead: GPU-bound), the app building a frame in 2 ms.
    fn run(mode: Mode, frames: u64, latency: u32, gpu: Duration) -> Seen {
        let start = Instant::now();
        let done = Arc::new(AtomicU64::new(0));
        let wait_frame = move |done: &AtomicU64, n: u64| {
            if let Some(d) = (start + gpu * n as u32).checked_duration_since(Instant::now()) {
                std::thread::sleep(d);
            }
            done.fetch_max(n, Ordering::Relaxed);
        };
        let gate = Arc::new(Gate::<u64>::default());
        let queued = Arc::new((Mutex::new(0u64), Condvar::new()));
        let recorded = Arc::new(AtomicU64::new(0));
        let (tx, rx) = std::sync::mpsc::channel::<Recorded<u64>>();
        let (d2, q2, r2) = (done.clone(), queued.clone(), recorded.clone());
        let queue = std::thread::spawn(move || {
            let mut blocked = Duration::ZERO;
            for mut r in rx {
                let n = r.n;
                if mode != Mode::Queue {
                    r.set(Some(n));
                }
                drop(r);
                r2.store(n, Ordering::Release);
                if mode == Mode::Queue
                    && let Some(w) = n.checked_sub(u64::from(latency)).filter(|&w| w > 0)
                {
                    let t0 = Instant::now();
                    wait_frame(&d2, w);
                    blocked += t0.elapsed();
                }
                let (m, cv) = &*q2;
                *m.lock().unwrap() -= 1;
                cv.notify_all();
            }
            blocked
        });
        let (mut ahead, mut lead) = (0, 0);
        let send = |n: u64| {
            *queued.0.lock().unwrap() += 1;
            tx.send(Recorded::new(gate.clone(), n)).unwrap();
        };
        let mut wait = |n: u64| {
            if let Some(t) = gate.turn(n, latency, RECORD_TIMEOUT) {
                wait_frame(&done, t);
                lead = lead.max(recorded.load(Ordering::Acquire).saturating_sub(t));
            }
        };
        for _ in 0..frames {
            std::thread::sleep(Duration::from_millis(2));
            let n = gate.begin();
            match mode {
                Mode::Queue => {
                    // present_room: at most `latency` Presents queued
                    let (m, cv) = &*queued;
                    let mut q = m.lock().unwrap();
                    while *q >= u64::from(latency) {
                        q = cv.wait(q).unwrap();
                    }
                    drop(q);
                    send(n);
                }
                Mode::WaitThenQueue => {
                    wait(n);
                    send(n);
                }
                Mode::QueueThenWait => {
                    send(n);
                    wait(n);
                }
            }
            // frames the fake GPU finished by now (it runs back to back from the start)
            let finished = (start.elapsed().as_nanos() / gpu.as_nanos()) as u64;
            ahead = ahead.max(n.saturating_sub(finished));
        }
        drop(tx);
        Seen {
            blocked: queue.join().unwrap(),
            ahead,
            lead,
        }
    }

    /// The stall the switch removes (S9/S10), reproduced with a GPU-bound frame loop: today the
    /// queue thread spends most of the run blocked on the GPU (it replays nothing meanwhile) and
    /// the app runs up to twice the frame latency ahead; with the gate the queue thread never
    /// waits for the GPU and the app stays within the frame latency, as on Windows.
    #[test]
    fn the_queue_thread_no_longer_waits_for_the_gpu() {
        let (frames, latency, gpu) = (24, 3, Duration::from_millis(8));
        let before = run(Mode::Queue, frames, latency, gpu);
        let after = run(Mode::QueueThenWait, frames, latency, gpu);
        assert!(
            before.blocked > gpu * 8,
            "today's queue thread waits for the GPU: {:?}",
            before.blocked
        );
        assert!(
            before.ahead > u64::from(latency),
            "today the app runs {} frames ahead",
            before.ahead
        );
        assert!(
            after.blocked < Duration::from_millis(2),
            "with the gate the queue thread never waits: {:?}",
            after.blocked
        );
        assert!(
            after.ahead <= u64::from(latency),
            "the app runs {} frames ahead (latency {latency})",
            after.ahead
        );
    }

    /// The p99 regression of the first night A/B (SS12 p99 1.038): the app waited for frame
    /// `n - latency` before it queued Present `n`, so when the GPU freed a frame the queue thread
    /// held at most `latency - 1` frames past it, one fewer than with the switch off. Queued
    /// first, frame `n` is recorded while the app waits, and the GPU has `latency` frames when the
    /// wait ends; the app still returns within the latency.
    #[test]
    fn present_n_is_queued_before_the_app_waits_for_its_frame() {
        let (frames, latency, gpu) = (24, 3, Duration::from_millis(8));
        let late = run(Mode::WaitThenQueue, frames, latency, gpu);
        let first = run(Mode::QueueThenWait, frames, latency, gpu);
        assert!(
            late.lead < u64::from(latency),
            "waiting first leaves {} frames past the freed one",
            late.lead
        );
        assert!(
            first.lead >= u64::from(latency),
            "queued first, the queue thread holds the latency's frames: {}",
            first.lead
        );
        assert!(
            first.ahead <= u64::from(latency),
            "the app runs {} frames ahead (latency {latency})",
            first.ahead
        );
    }
}
