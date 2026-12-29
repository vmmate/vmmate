//! The watchdog and the held commits against a mock event and a mock GPU queue.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use vmmate_gpuwait::{
    Action, Alive, EndOrder, EndWatch, EventSink, FrameEnd, Grace, HeldCommits, MAX_LIMIT,
    Progress, Refused, Release, Serials, Ticket, Watchdog, frame_end,
};

const SHORT: Duration = Duration::from_millis(100);
const LONG: Duration = Duration::from_secs(5);
/// What the brief allows after the limit.
const GRACE: Duration = Duration::from_secs(1);
/// For things that must happen at some point: long, so that a busy machine fails nothing.
const EVENTUALLY: Duration = Duration::from_secs(60);

/// Keeps every value it was given, so a test sees a step back or a repeat.
#[derive(Default)]
struct MockEvent {
    history: Mutex<Vec<u64>>,
    moved: Condvar,
}

impl MockEvent {
    fn wait(&self, value: u64) {
        let mut h = self.history.lock().unwrap();
        while h.last().copied().unwrap_or(0) < value {
            h = self.moved.wait(h).unwrap();
        }
    }

    fn assert_only_rose(&self) {
        let h = self.history.lock().unwrap();
        assert!(h.is_sorted_by(|a, b| a < b), "{h:?}");
    }
}

impl EventSink for MockEvent {
    fn value(&self) -> u64 {
        self.history.lock().unwrap().last().copied().unwrap_or(0)
    }

    fn advance(&self, value: u64) {
        self.history.lock().unwrap().push(value);
        self.moved.notify_all();
    }
}

type Done = mpsc::Receiver<Instant>;

/// Command buffers run one after the other; each first blocks, with no limit, on its waits.
struct MockQueue(mpsc::Sender<(Vec<u64>, mpsc::Sender<Instant>)>);

impl MockQueue {
    fn new(event: Arc<MockEvent>) -> Self {
        let (tx, rx) = mpsc::channel::<(Vec<u64>, mpsc::Sender<Instant>)>();
        std::thread::spawn(move || {
            for (waits, done) in rx {
                for value in waits {
                    event.wait(value);
                }
                let _ = done.send(Instant::now());
            }
        });
        Self(tx)
    }

    fn commit(&self, waits: &[&Ticket]) -> Done {
        let (tx, rx) = mpsc::channel();
        let values = waits.iter().map(|t| t.value()).collect();
        self.0.send((values, tx)).unwrap();
        rx
    }
}

#[test]
fn a_signalled_wait_is_a_normal_frame() {
    let dog = Watchdog::start().unwrap();
    let event = Arc::new(MockEvent::default());
    let line = dog.timeline(event.clone());
    let owner = dog.owner();
    let queue = MockQueue::new(event.clone());
    let (ticket, signaller) = line.register(&owner, LONG).unwrap();
    let done = queue.commit(&[&ticket]);
    assert_eq!(ticket.release(), None);
    assert_eq!(frame_end(true, [&ticket]), FrameEnd::Failed);
    assert_eq!(signaller.signal(), Release::Signalled);
    done.recv_timeout(EVENTUALLY).unwrap();
    assert_eq!(frame_end(true, [&ticket]), FrameEnd::Normal);
    assert_eq!(frame_end(false, [&ticket]), FrameEnd::Failed);
}

#[test]
fn nobody_signals() {
    let dog = Watchdog::start().unwrap();
    let event = Arc::new(MockEvent::default());
    let line = dog.timeline(event.clone());
    let owner = dog.owner();
    let queue = MockQueue::new(event.clone());
    let start = Instant::now();
    let (ticket, _signaller) = line.register(&owner, SHORT).unwrap();
    let done = queue.commit(&[&ticket]);
    let after = done.recv_timeout(EVENTUALLY).unwrap() - start;
    assert!(after >= SHORT, "ended early: {after:?}");
    assert!(after <= SHORT + GRACE, "ended late: {after:?}");
    assert_eq!(
        frame_end(true, [&ticket]),
        FrameEnd::Incomplete(Release::Expired)
    );
    // the queue takes new work, with and without a wait
    queue.commit(&[]).recv_timeout(EVENTUALLY).unwrap();
    let (next, signaller) = line.register(&owner, LONG).unwrap();
    let done = queue.commit(&[&next]);
    signaller.signal();
    done.recv_timeout(EVENTUALLY).unwrap();
    assert_eq!(frame_end(true, [&next]), FrameEnd::Normal);
    event.assert_only_rose();
}

#[test]
fn the_signalling_thread_panics() {
    let dog = Watchdog::start().unwrap();
    let event = Arc::new(MockEvent::default());
    let line = dog.timeline(event.clone());
    let owner = dog.owner();
    let (ticket, signaller) = line.register(&owner, LONG).unwrap();
    let done = MockQueue::new(event).commit(&[&ticket]);
    let thread = std::thread::spawn(move || {
        let _signaller = signaller;
        panic!("expected by the test");
    });
    assert!(thread.join().is_err());
    // released by the unwinding, not by the limit
    assert_eq!(ticket.release(), Some(Release::Abandoned));
    done.recv_timeout(EVENTUALLY).unwrap();
}

#[test]
fn an_owner_that_ends_releases_only_its_own_waits() {
    let dog = Watchdog::start().unwrap();
    let line = dog.timeline(Arc::new(MockEvent::default()));
    let other_line = dog.timeline(Arc::new(MockEvent::default()));
    let keeper = dog.owner();
    let (kept, kept_signaller) = other_line.register(&keeper, LONG).unwrap();
    let mut left = Vec::new();
    let mut tickets = Vec::new();
    let ended = catch_unwind(AssertUnwindSafe(|| {
        let owner = dog.owner();
        for l in [&line, &other_line] {
            let (t, s) = l.register(&owner, LONG).unwrap();
            tickets.push(t);
            left.push(s);
        }
        panic!("expected by the test");
    }));
    assert!(ended.is_err());
    for t in &tickets {
        assert_eq!(t.release(), Some(Release::Abandoned));
    }
    assert_eq!(kept.release(), None);
    assert_eq!(kept_signaller.signal(), Release::Signalled);
    for s in left {
        assert_eq!(s.signal(), Release::Abandoned);
    }
}

#[test]
fn a_late_signal_changes_nothing() {
    let dog = Watchdog::start().unwrap();
    let event = Arc::new(MockEvent::default());
    let line = dog.timeline(event.clone());
    let owner = dog.owner();
    let (first, late) = line.register(&owner, SHORT).unwrap();
    event.wait(first.value());
    let (second, signaller) = line.register(&owner, LONG).unwrap();
    assert_eq!(late.signal(), Release::Expired);
    assert_eq!(first.release(), Some(Release::Expired));
    assert_eq!(second.release(), None);
    assert_eq!(event.value(), first.value());
    signaller.signal();
    assert_eq!(event.value(), second.value());
    event.assert_only_rose();
}

#[test]
fn a_signal_does_not_release_an_earlier_step() {
    let dog = Watchdog::start().unwrap();
    let event = Arc::new(MockEvent::default());
    let line = dog.timeline(event.clone());
    let owner = dog.owner();
    let (_, first) = line.register(&owner, LONG).unwrap();
    let (second, signaller) = line.register(&owner, LONG).unwrap();
    signaller.signal();
    assert_eq!(event.value(), 0);
    first.signal();
    assert_eq!(event.value(), second.value());
}

#[test]
fn a_short_limit_behind_a_long_one_still_holds() {
    let dog = Watchdog::start().unwrap();
    let event = Arc::new(MockEvent::default());
    let line = dog.timeline(event.clone());
    let owner = dog.owner();
    let start = Instant::now();
    let (first, _never) = line.register(&owner, LONG).unwrap();
    let (second, signaller) = line.register(&owner, SHORT).unwrap();
    signaller.signal();
    event.wait(second.value());
    assert!(start.elapsed() <= SHORT + GRACE);
    assert_eq!(first.release(), Some(Release::Expired));
    assert_eq!(second.release(), Some(Release::Signalled));
}

#[test]
fn a_limit_is_cut_to_the_maximum() {
    let dog = Watchdog::start().unwrap();
    let event = Arc::new(MockEvent::default());
    let line = dog.timeline(event.clone());
    let owner = dog.owner();
    let start = Instant::now();
    let (ticket, _never) = line.register(&owner, Duration::MAX).unwrap();
    event.wait(ticket.value());
    assert!(start.elapsed() <= MAX_LIMIT + GRACE);
}

#[test]
fn shutdown_releases_everything_and_refuses_more() {
    let dog = Watchdog::start().unwrap();
    let event = Arc::new(MockEvent::default());
    let line = dog.timeline(event.clone());
    let owner = dog.owner();
    let waits: Vec<_> = (0..10)
        .map(|_| line.register(&owner, LONG).unwrap())
        .collect();
    dog.shutdown();
    assert_eq!(event.value(), 10);
    for (t, s) in waits {
        assert_eq!(t.release(), Some(Release::Shutdown));
        assert_eq!(s.signal(), Release::Shutdown);
    }
    assert_eq!(line.register(&owner, LONG).err(), Some(Refused::Closed));
    event.assert_only_rose();
}

#[test]
fn an_owner_of_another_watchdog_is_refused() {
    let (a, b) = (Watchdog::start().unwrap(), Watchdog::start().unwrap());
    let line = a.timeline(Arc::new(MockEvent::default()));
    assert_eq!(
        line.register(&b.owner(), LONG).err(),
        Some(Refused::OtherWatchdog)
    );
}

#[test]
fn an_event_that_is_not_new_continues_from_its_value() {
    let dog = Watchdog::start().unwrap();
    let event = Arc::new(MockEvent::default());
    event.advance(41);
    let line = dog.timeline(event.clone());
    let owner = dog.owner();
    let (ticket, signaller) = line.register(&owner, LONG).unwrap();
    assert_eq!(ticket.value(), 42);
    assert_eq!(event.value(), 41);
    assert_eq!(signaller.signal(), Release::Signalled);
    assert_eq!(event.value(), 42);
}

/// Many waits on several queues, a fifth of them never signalled, then a shutdown with some open.
#[test]
fn random_missing_signals_on_several_queues() {
    let dog = Watchdog::start().unwrap();
    std::thread::scope(|s| {
        for q in 0..4u64 {
            let dog = &dog;
            s.spawn(move || {
                let event = Arc::new(MockEvent::default());
                let line = dog.timeline(event.clone());
                let queue = MockQueue::new(event.clone());
                let owner = dog.owner();
                let mut rng = 0x9e37_79b9_7f4a_7c15 ^ (q + 1);
                let mut never = Vec::new();
                let mut frames = Vec::new();
                for _ in 0..200 {
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    let limit = Duration::from_millis(5 + rng % 40);
                    let (ticket, signaller) = line.register(&owner, limit).unwrap();
                    let done = queue.commit(&[&ticket]);
                    let signalled = !rng.is_multiple_of(5);
                    if signalled {
                        signaller.signal();
                    } else {
                        never.push(signaller);
                    }
                    frames.push((ticket, done, signalled));
                }
                for (ticket, done, signalled) in &frames {
                    done.recv_timeout(EVENTUALLY).unwrap();
                    let end = frame_end(true, [ticket]);
                    assert_ne!(end, FrameEnd::Failed);
                    if !signalled {
                        assert_eq!(end, FrameEnd::Incomplete(Release::Expired));
                    }
                }
                event.assert_only_rose();
            });
        }
    });
    let event = Arc::new(MockEvent::default());
    let line = dog.timeline(event.clone());
    let owner = dog.owner();
    let open: Vec<_> = (0..50)
        .map(|_| line.register(&owner, LONG).unwrap())
        .collect();
    dog.shutdown();
    assert_eq!(event.value(), 50);
    drop(open);
}

/// Work of a held queue, as the names that ran.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<String>>>);

impl Log {
    fn add(&self, s: impl Into<String>) {
        self.0.lock().unwrap().push(s.into());
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

#[test]
fn held_commits_keep_the_queue_in_order() {
    let held = HeldCommits::start().unwrap();
    let owner = held.owner();
    let log = Log::default();
    let add = |name: &'static str| {
        let log = log.clone();
        move || log.add(name)
    };
    held.submit(add("before"));
    assert_eq!(log.take(), ["before"]);
    let l = log.clone();
    let (_, first) = held
        .hold(&owner, LONG, move |r| l.add(format!("first {r:?}")))
        .unwrap();
    held.submit(add("between"));
    let l = log.clone();
    let (_, second) = held
        .hold(&owner, LONG, move |r| l.add(format!("second {r:?}")))
        .unwrap();
    held.submit(add("after"));
    second.signal();
    assert!(log.take().is_empty());
    assert!(!held.wait_idle(Duration::from_millis(10)));
    first.signal();
    assert!(held.wait_idle(EVENTUALLY));
    assert_eq!(
        log.take(),
        ["first Signalled", "between", "second Signalled", "after"]
    );
}

#[test]
fn a_held_commit_nobody_releases_is_told_so() {
    let held = HeldCommits::start().unwrap();
    let owner = held.owner();
    let (tx, rx) = mpsc::channel();
    let start = Instant::now();
    let (_, _never) = held
        .hold(&owner, SHORT, move |r| tx.send(r).unwrap())
        .unwrap();
    assert_eq!(rx.recv_timeout(EVENTUALLY).unwrap(), Release::Expired);
    assert!(start.elapsed() <= SHORT + GRACE);
    assert!(held.wait_idle(EVENTUALLY));
    let ran = Arc::new(AtomicBool::new(false));
    let r = ran.clone();
    held.submit(move || r.store(true, Ordering::SeqCst));
    assert!(ran.load(Ordering::SeqCst));
}

#[test]
fn a_held_commit_that_panics_does_not_stop_the_queue() {
    let held = HeldCommits::start().unwrap();
    let owner = held.owner();
    let log = Log::default();
    let (_, signaller) = held
        .hold(&owner, LONG, |_| panic!("expected by the test"))
        .unwrap();
    let l = log.clone();
    held.submit(move || l.add("next"));
    signaller.signal();
    assert!(held.wait_idle(EVENTUALLY));
    assert_eq!(log.take(), ["next"]);
}

#[test]
fn shutdown_runs_what_is_held() {
    let held = HeldCommits::start().unwrap();
    let owner = held.owner();
    let log = Log::default();
    let l = log.clone();
    let (_, _open) = held
        .hold(&owner, LONG, move |r| l.add(format!("{r:?}")))
        .unwrap();
    held.shutdown();
    assert_eq!(log.take(), ["Shutdown"]);
    assert_eq!(held.hold(&owner, LONG, |_| {}).err(), Some(Refused::Closed));
    let l = log.clone();
    held.submit(move || l.add("after"));
    assert_eq!(log.take(), ["after"]);
}

struct SharedSink {
    event: Arc<MockEvent>,
    advanced: Arc<Mutex<Vec<u64>>>,
}

impl EventSink for SharedSink {
    fn value(&self) -> u64 {
        self.event.value()
    }

    fn advance(&self, value: u64) {
        self.event.advance(value);
    }

    fn advanced(&self) {
        self.advanced.lock().unwrap().push(self.event.value());
    }
}

#[test]
fn end_order_runs_actions_in_push_order_when_ended_out_of_order() {
    let order = EndOrder::default();
    let log = Log::default();
    let add = |name: &'static str| -> Action {
        let log = log.clone();
        Box::new(move || log.add(name))
    };
    let a = order.push(vec![add("a1"), add("a2")]);
    let b = order.push(Vec::new());
    let c = order.push(vec![add("c")]);
    order.end(0);
    order.end(999);
    order.end(c);
    order.end(c);
    assert!(log.take().is_empty());
    order.end(b);
    assert!(log.take().is_empty());
    order.end(a);
    assert_eq!(log.take(), ["a1", "a2", "c"]);
    order.end(a);
    order.end(c);
    assert!(log.take().is_empty());
}

#[test]
fn end_order_action_may_push_and_end() {
    let order = Arc::new(EndOrder::default());
    let log = Log::default();
    let o = order.clone();
    let l = log.clone();
    let first = order.push(vec![Box::new(move || {
        l.add("first");
        let l2 = l.clone();
        let nested = o.push(vec![Box::new(move || l2.add("nested"))]);
        o.end(nested);
    })]);
    let l = log.clone();
    let second = order.push(vec![Box::new(move || l.add("second"))]);
    order.end(second);
    order.end(first);
    assert_eq!(log.take(), ["first", "second", "nested"]);
}

#[test]
fn end_order_panicking_action_does_not_stop_later_ones() {
    let order = EndOrder::default();
    let log = Log::default();
    let l1 = log.clone();
    let l2 = log.clone();
    let a = order.push(vec![
        Box::new(|| panic!("expected by the test")),
        Box::new(move || l1.add("same-entry")),
    ]);
    let b = order.push(vec![Box::new(move || l2.add("next-entry"))]);
    order.end(b);
    order.end(a);
    assert_eq!(log.take(), ["same-entry", "next-entry"]);
}

#[test]
fn end_order_waits_for_the_entries_before_one() {
    let order = Arc::new(EndOrder::default());
    let a = order.push(Vec::new());
    let b = order.push(Vec::new());
    let c = order.push(Vec::new());
    assert!(order.wait_before(a, Duration::ZERO));
    assert!(!order.wait_before(b, SHORT));
    order.end(b);
    assert!(!order.wait_before(c, SHORT), "a is still open");
    let o = order.clone();
    let ender = std::thread::spawn(move || {
        std::thread::sleep(SHORT);
        o.end(a);
    });
    assert!(order.wait_before(c, MAX_LIMIT));
    ender.join().unwrap();
}

#[test]
fn dropped_entries_share_one_limit() {
    let limit = Duration::from_millis(200);
    let order = EndOrder::default();
    let stuck = order.push(Vec::new());
    let ids: Vec<u64> = (0..5).map(|_| order.push(Vec::new())).collect();
    let grace = Grace::default();
    let t = Instant::now();
    for &id in &ids {
        assert!(!grace.wait_before(&order, id, limit));
        order.end(id);
    }
    assert!(t.elapsed() >= limit, "the first one waits");
    assert!(
        t.elapsed() < limit * 2,
        "the others add nothing: {:?}",
        t.elapsed()
    );

    // once the stuck work ended, a new limit starts for the next trouble
    order.end(stuck);
    let next = order.push(Vec::new());
    assert!(grace.wait_before(&order, next, limit));
    let after = order.push(Vec::new());
    let t = Instant::now();
    assert!(!grace.wait_before(&order, after, limit));
    assert!(t.elapsed() >= limit);

    // a shutdown caps every wait that starts after it
    let closing = Grace::default();
    closing.close(Instant::now());
    let t = Instant::now();
    assert!(!closing.wait_before(&order, after, MAX_LIMIT));
    assert!(t.elapsed() < limit);
}

#[test]
fn a_later_dropped_entry_gets_a_limit_of_its_own() {
    let limit = Duration::from_millis(300);
    let order = Arc::new(EndOrder::default());
    let grace = Grace::default();
    let stuck = order.push(Vec::new());
    let dropped = order.push(Vec::new());
    assert!(!grace.wait_before(&order, dropped, limit));
    order.end(dropped);

    // the GPU recovered, and nothing waited in the meantime
    order.end(stuck);
    std::thread::sleep(limit);
    let running = order.push(Vec::new());
    let late = order.push(Vec::new());
    let o = order.clone();
    let ender = std::thread::spawn(move || {
        std::thread::sleep(limit);
        o.end(running);
    });
    assert!(
        grace.wait_before(&order, late, MAX_LIMIT),
        "work that still runs is waited for"
    );
    ender.join().unwrap();
}

/// The limit of the tests below. Frames of a quarter of it, so that a busy machine fails nothing.
const LIMIT: Duration = Duration::from_secs(2);
const FRAMES: u64 = 7;

/// Queues `FRAMES` slow frames, each with a held batch that waits for its end, lets the frames end
/// one after the other and gives how each batch was released. The last batch waits for much longer
/// than the limit.
fn slow_frames(counts_work: bool, moves_event: bool) -> Vec<Release> {
    let commits = HeldCommits::start().unwrap();
    let owner = commits.owner();
    let progress = Progress::new();
    let event = Arc::new(MockEvent::default());
    let ends = Arc::new(Mutex::new(Vec::new()));
    let frames: Vec<_> = (0..FRAMES)
        .map(|_| {
            let work = progress.begin();
            let e = event.clone();
            let alive = Alive::new(progress.mark(), move || e.value(), LIMIT);
            let ends = ends.clone();
            let (_, signaller) = commits
                .hold_alive(&owner, alive, move |how| ends.lock().unwrap().push(how))
                .unwrap();
            (work, signaller)
        })
        .collect();
    for (value, (work, signaller)) in (1..).zip(frames) {
        std::thread::sleep(LIMIT / 4);
        if counts_work {
            progress.ended(work);
        }
        if moves_event {
            event.advance(value);
        }
        signaller.signal();
    }
    assert!(commits.wait_idle(EVENTUALLY));
    let ends = ends.lock().unwrap();
    ends.clone()
}

#[test]
fn slow_frames_ahead_do_not_use_up_the_limit() {
    let all = vec![Release::Signalled; FRAMES as usize];
    assert_eq!(slow_frames(true, false), all, "earlier work ends");
    assert_eq!(slow_frames(false, true), all, "the event moves");
}

#[test]
fn a_real_hang_is_noticed_after_slow_frames_and_beside_later_work() {
    let limit = Duration::from_millis(800);
    let commits = HeldCommits::start().unwrap();
    let owner = commits.owner();
    let progress = Arc::new(Progress::new());
    let (first, _hangs) = (progress.begin(), progress.begin());
    let (tx, rx) = mpsc::channel();
    let start = Instant::now();
    let alive = Alive::new(progress.mark(), || 0, limit);
    let (_, _never) = commits
        .hold_alive(&owner, alive, move |how| {
            tx.send((how, Instant::now())).unwrap();
        })
        .unwrap();
    std::thread::sleep(limit / 4);
    progress.ended(first);
    let last = Instant::now();
    // another queue goes on with work handed over later: no sign of life for this wait
    let stop = Arc::new(AtomicBool::new(false));
    let (p, s) = (progress.clone(), stop.clone());
    let other = std::thread::spawn(move || {
        while !s.load(Ordering::SeqCst) {
            p.ended(p.begin());
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let (how, at) = rx.recv_timeout(EVENTUALLY).unwrap();
    stop.store(true, Ordering::SeqCst);
    other.join().unwrap();
    assert_eq!(how, Release::Expired);
    assert!(at - start >= limit);
    assert!(at - last <= limit + GRACE, "{:?}", at - last);
}

const LAST_LOOK: Duration = Duration::from_millis(500);

#[test]
fn a_long_healthy_job_is_waited_for() {
    let short = Duration::from_millis(200);
    let long = LONG;
    let commits = HeldCommits::start().unwrap();
    let owner = commits.owner();
    let progress = Progress::new();
    let event = Arc::new(MockEvent::default());
    let handed = Arc::new(AtomicBool::new(true));
    let mark = progress.mark();
    let work = progress.begin();
    progress.committed(work);
    let (e, h) = (event.clone(), handed.clone());
    let alive = Alive::new(mark, move || e.value(), short)
        .handed(move || h.load(Ordering::Acquire), move || long);
    let (tx, rx) = mpsc::channel();
    let (_, signaller) = commits
        .hold_alive(&owner, alive, move |how| tx.send(how).unwrap())
        .unwrap();
    std::thread::sleep(short * 3 + LAST_LOOK);
    assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));
    progress.ended(work);
    event.advance(1);
    signaller.signal();
    assert_eq!(rx.recv_timeout(EVENTUALLY).unwrap(), Release::Signalled);
}

#[test]
fn a_long_job_that_fails_ends_the_wait() {
    let short = Duration::from_millis(200);
    let long = LONG;
    let commits = HeldCommits::start().unwrap();
    let owner = commits.owner();
    let progress = Progress::new();
    let order = EndOrder::default();
    let event = Arc::new(MockEvent::default());
    let work = progress.begin();
    progress.committed(work);
    let mark = progress.mark();
    let e = event.clone();
    let alive = Alive::new(mark, move || e.value(), short).handed(|| false, move || long);
    let (tx, rx) = mpsc::channel();
    let start = Instant::now();
    let (_, signaller) = commits
        .hold_alive(&owner, alive, move |how| {
            tx.send((how, Instant::now())).unwrap();
        })
        .unwrap();
    let e = event.clone();
    let id = order.push(vec![Box::new(move || {
        e.advance(1);
        signaller.signal();
    })]);
    let on_completed = || {
        progress.ended(work);
        order.end(id);
    };
    std::thread::sleep(short * 3 + LAST_LOOK);
    assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));
    let failed_at = Instant::now();
    on_completed();
    let (how, at) = rx.recv_timeout(EVENTUALLY).unwrap();
    assert_eq!(how, Release::Signalled);
    assert!(
        at.saturating_duration_since(failed_at) < GRACE,
        "released late after failure: {:?}",
        at.saturating_duration_since(failed_at)
    );
    assert!(
        at.saturating_duration_since(start) < long,
        "waited past the long limit: {:?}",
        at.saturating_duration_since(start)
    );
}

#[test]
fn a_job_that_never_ends_runs_out_after_the_long_limit() {
    let short = Duration::from_millis(200);
    let long = short * 5;
    let commits = HeldCommits::start().unwrap();
    let owner = commits.owner();
    let progress = Progress::new();
    let event = Arc::new(MockEvent::default());
    let handed = Arc::new(AtomicBool::new(true));
    let (e, h) = (event.clone(), handed.clone());
    let start = Instant::now();
    let alive = Alive::new(progress.mark(), move || e.value(), short)
        .handed(move || h.load(Ordering::Acquire), move || long);
    let (tx, rx) = mpsc::channel();
    let (_, _never) = commits
        .hold_alive(&owner, alive, move |how| {
            tx.send((how, Instant::now())).unwrap();
        })
        .unwrap();
    let (how, at) = rx.recv_timeout(EVENTUALLY).unwrap();
    let took = at.saturating_duration_since(start);
    assert_eq!(how, Release::Expired);
    assert!(took >= long, "expired early: {took:?}");
    assert!(took <= long + LAST_LOOK + GRACE, "expired late: {took:?}");
}

#[test]
fn work_never_handed_over_runs_out_after_the_short_limit() {
    let short = Duration::from_millis(200);
    let long = LONG;
    let commits = HeldCommits::start().unwrap();
    let owner = commits.owner();
    let progress = Progress::new();
    let event = Arc::new(MockEvent::default());
    let handed = Arc::new(AtomicBool::new(false));
    let (e, h) = (event.clone(), handed.clone());
    let start = Instant::now();
    let alive = Alive::new(progress.mark(), move || e.value(), short)
        .handed(move || h.load(Ordering::Acquire), move || long);
    let (tx, rx) = mpsc::channel();
    let (_, _never) = commits
        .hold_alive(&owner, alive, move |how| {
            tx.send((how, Instant::now())).unwrap();
        })
        .unwrap();
    let (how, at) = rx.recv_timeout(EVENTUALLY).unwrap();
    let took = at.saturating_duration_since(start);
    assert_eq!(how, Release::Expired);
    assert!(took >= short, "expired early: {took:?}");
    assert!(took <= short + LAST_LOOK + GRACE, "expired late: {took:?}");
    assert!(took < long, "got the long limit: {took:?}");
}

#[test]
fn handing_over_late_still_gets_the_long_limit() {
    let short = Duration::from_millis(200);
    let long = LONG;
    let commits = HeldCommits::start().unwrap();
    let owner = commits.owner();
    let progress = Progress::new();
    let event = Arc::new(MockEvent::default());
    let handed = Arc::new(AtomicBool::new(false));
    let (e, h) = (event.clone(), handed.clone());
    let alive = Alive::new(progress.mark(), move || e.value(), short)
        .handed(move || h.load(Ordering::Acquire), move || long);
    let (tx, rx) = mpsc::channel();
    let (_, signaller) = commits
        .hold_alive(&owner, alive, move |how| tx.send(how).unwrap())
        .unwrap();
    std::thread::sleep(short / 2);
    handed.store(true, Ordering::Release);
    std::thread::sleep(short * 3 + LAST_LOOK - short / 2);
    assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));
    event.advance(1);
    signaller.signal();
    assert_eq!(rx.recv_timeout(EVENTUALLY).unwrap(), Release::Signalled);
}

#[test]
fn a_wait_behind_held_work_lasts_as_long_as_the_job_it_waits_for() {
    let short = Duration::from_millis(200);
    let long = LONG;
    let commits = HeldCommits::start().unwrap();
    let owner = commits.owner();
    let progress = Progress::new();
    let event = Arc::new(MockEvent::default());
    let handed = Arc::new(AtomicBool::new(false));
    let job = progress.begin();
    progress.committed(job);
    let _held = progress.begin();
    let (e, h) = (event.clone(), handed.clone());
    let alive = Alive::new(progress.mark(), move || e.value(), short)
        .handed(move || h.load(Ordering::Acquire), move || long);
    let (tx, rx) = mpsc::channel();
    let (_, _never) = commits
        .hold_alive(&owner, alive, move |how| {
            tx.send((how, Instant::now())).unwrap();
        })
        .unwrap();
    std::thread::sleep(short * 3 + LAST_LOOK);
    assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));
    let ended_at = Instant::now();
    progress.ended(job);
    let (how, at) = rx.recv_timeout(EVENTUALLY).unwrap();
    let after = at.saturating_duration_since(ended_at);
    assert_eq!(how, Release::Expired);
    assert!(after >= short, "expired early after job ended: {after:?}");
    assert!(
        after <= short + LAST_LOOK + GRACE,
        "expired late after job ended: {after:?}"
    );
}

#[test]
fn a_moved_event_counts_for_the_long_limit() {
    let short = Duration::from_millis(200);
    let long = Duration::from_millis(2500);
    let commits = HeldCommits::start().unwrap();
    let owner = commits.owner();
    let progress = Progress::new();
    let event = Arc::new(MockEvent::default());
    let e = event.clone();
    let alive = Alive::new(progress.mark(), move || e.value(), short).handed(|| true, move || long);
    let (tx, rx) = mpsc::channel();
    let (_, signaller) = commits
        .hold_alive(&owner, alive, move |how| tx.send(how).unwrap())
        .unwrap();
    std::thread::sleep(Duration::from_millis(2000));
    event.advance(1);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));
    event.advance(2);
    signaller.signal();
    assert_eq!(rx.recv_timeout(EVENTUALLY).unwrap(), Release::Signalled);
}

#[test]
fn a_shortened_long_limit_ends_a_blocking_wait() {
    let short = Duration::from_millis(200);
    let progress = Progress::new();
    let flag = Arc::new(AtomicBool::new(false));
    let (started_tx, started_rx) = mpsc::channel();
    let f = flag.clone();
    let mark = progress.mark();
    let waiter = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        let alive = Alive::new(mark, || 0, short).handed(
            || true,
            move || {
                if f.load(Ordering::Acquire) {
                    short
                } else {
                    Duration::from_secs(30)
                }
            },
        );
        alive.wait(|left| {
            std::thread::sleep(left);
            false
        })
    });
    started_rx.recv_timeout(EVENTUALLY).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let shortened = Instant::now();
    flag.store(true, Ordering::Release);
    let ok = waiter.join().unwrap();
    let took = shortened.elapsed();
    assert!(!ok);
    assert!(
        took <= short + LAST_LOOK + GRACE,
        "wait lasted {took:?} after shortening"
    );
}

#[test]
fn closing_the_grace_ends_a_blocking_wait() {
    let order = Arc::new(EndOrder::default());
    let grace = Arc::new(Grace::default());
    let _stuck = order.push(Vec::new());
    let after = order.push(Vec::new());
    let (started_tx, started_rx) = mpsc::channel();
    let (o, g) = (order.clone(), grace.clone());
    let waiter = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        g.wait_before(&o, after, Duration::from_secs(30))
    });
    started_rx.recv_timeout(EVENTUALLY).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let closed = Instant::now();
    grace.close(closed + Duration::from_millis(100));
    let ok = waiter.join().unwrap();
    let took = closed.elapsed();
    assert!(!ok);
    assert!(took < LONG, "wait lasted {took:?}");
}

#[test]
fn a_blocking_wait_lasts_while_the_event_moves() {
    let limit = Duration::from_secs(1);
    let event = Arc::new(MockEvent::default());
    let progress = Progress::new();
    let e = event.clone();
    let mover = std::thread::spawn(move || {
        for v in 1..=6 {
            std::thread::sleep(limit / 4);
            e.advance(v);
        }
    });
    let poll = |e: &MockEvent, value: u64, left: Duration| {
        let end = Instant::now() + left;
        while e.value() < value && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(2));
        }
        e.value() >= value
    };
    let e = event.clone();
    let alive = Alive::new(progress.mark(), move || e.value(), limit);
    assert!(alive.wait(|left| poll(&event, 6, left)));
    mover.join().unwrap();

    let start = Instant::now();
    let e = event.clone();
    let alive = Alive::new(progress.mark(), move || e.value(), SHORT);
    assert!(!alive.wait(|left| poll(&event, 7, left)), "nobody moves it");
    assert!(start.elapsed() >= SHORT);
    assert!(start.elapsed() <= SHORT + GRACE);
}

#[test]
fn serials_with_gaps_and_duplicates() {
    let event = Arc::new(MockEvent::default());
    let advanced = Arc::new(Mutex::new(Vec::new()));
    let serials = Serials::new(SharedSink {
        event: event.clone(),
        advanced: advanced.clone(),
    });
    serials.finish(0);
    serials.finish(3);
    serials.finish(3);
    serials.finish(5);
    assert_eq!(event.value(), 0);
    serials.finish(2);
    assert_eq!(event.value(), 0);
    serials.finish(1);
    assert_eq!(event.value(), 3);
    serials.finish(1);
    serials.finish(2);
    serials.finish(3);
    assert_eq!(event.value(), 3);
    serials.finish(4);
    assert_eq!(event.value(), 5);
    event.assert_only_rose();
    assert_eq!(*advanced.lock().unwrap(), vec![3, 5]);
}

#[test]
fn concurrent_end_order_and_serials_shuffled() {
    const N: usize = 1000;
    let order = Arc::new(EndOrder::default());
    let seen = Arc::new(Mutex::new(Vec::with_capacity(N)));
    let mut ids = Vec::with_capacity(N);
    for i in 0..N {
        let seen = seen.clone();
        ids.push(order.push(vec![Box::new(move || seen.lock().unwrap().push(i))]));
    }
    let event = Arc::new(MockEvent::default());
    let advanced = Arc::new(Mutex::new(Vec::new()));
    let serials = Arc::new(Serials::new(SharedSink {
        event: event.clone(),
        advanced: advanced.clone(),
    }));
    let mut nums: Vec<u64> = (1..=N as u64).collect();
    let mut rng = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng as usize
    };
    for i in (1..N).rev() {
        ids.swap(i, next() % (i + 1));
        nums.swap(i, next() % (i + 1));
    }
    std::thread::scope(|s| {
        for (id_chunk, num_chunk) in ids.chunks(N / 4).zip(nums.chunks(N / 4)) {
            let order = order.clone();
            let serials = serials.clone();
            s.spawn(move || {
                for (&id, &num) in id_chunk.iter().zip(num_chunk) {
                    order.end(id);
                    serials.finish(num);
                }
            });
        }
    });
    assert_eq!(*seen.lock().unwrap(), (0..N).collect::<Vec<_>>());
    assert_eq!(event.value(), N as u64);
    event.assert_only_rose();
    let adv = advanced.lock().unwrap();
    assert!(!adv.is_empty() && *adv.last().unwrap() == N as u64);
}

#[test]
fn an_early_end_runs_the_actions_and_the_handler_adds_nothing() {
    let order = Arc::new(EndOrder::default());
    let watch = EndWatch::start(order.clone()).unwrap();
    let (tx, rx) = mpsc::channel();
    let t1 = tx.clone();
    let first = order.push(vec![Box::new(move || t1.send(1).unwrap())]);
    let t2 = tx.clone();
    let second = order.push(vec![Box::new(move || t2.send(2).unwrap())]);
    drop(tx);

    watch.push(first, Box::new(|_| true));
    assert_eq!(rx.recv_timeout(EVENTUALLY).unwrap(), 1);

    order.end(first);
    watch.push(second, Box::new(|_| true));
    assert_eq!(rx.recv_timeout(EVENTUALLY).unwrap(), 2);
    order.end(second);
    assert_eq!(
        rx.recv_timeout(EVENTUALLY),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
}

#[test]
fn ends_seen_early_keep_the_order() {
    let order = Arc::new(EndOrder::default());
    let watch = EndWatch::start(order.clone()).unwrap();
    let (tx, rx) = mpsc::channel();
    let ids: Vec<u64> = (1..=3)
        .map(|n| {
            let tx = tx.clone();
            order.push(vec![Box::new(move || tx.send(n).unwrap())])
        })
        .collect();
    drop(tx);

    order.end(ids[2]);
    assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));

    let (go1_tx, go1_rx) = mpsc::channel();
    let (go2_tx, go2_rx) = mpsc::channel();
    watch.push(
        ids[0],
        Box::new(move |_| go1_rx.recv_timeout(EVENTUALLY).is_ok()),
    );
    watch.push(
        ids[1],
        Box::new(move |_| go2_rx.recv_timeout(EVENTUALLY).is_ok()),
    );

    go2_tx.send(()).unwrap();
    assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));
    go1_tx.send(()).unwrap();

    let got: Vec<u32> = (0..3)
        .map(|_| rx.recv_timeout(EVENTUALLY).unwrap())
        .collect();
    assert_eq!(got, [1, 2, 3]);
    assert_eq!(
        rx.recv_timeout(EVENTUALLY),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
}

#[test]
fn an_end_the_watch_misses_comes_from_the_handler() {
    let order = Arc::new(EndOrder::default());
    let watch = EndWatch::start(order.clone()).unwrap();
    let (tx, rx) = mpsc::channel();
    let ids: Vec<u64> = (1..=3)
        .map(|n| {
            let tx = tx.clone();
            order.push(vec![Box::new(move || tx.send(n).unwrap())])
        })
        .collect();
    drop(tx);

    let (ran3_tx, ran3_rx) = mpsc::channel();
    watch.push(ids[0], Box::new(|_| false));
    watch.push(ids[1], Box::new(|_| panic!("expected by the test")));
    watch.push(ids[2], Box::new(|_| true));
    watch.push(
        0,
        Box::new(move |_| {
            ran3_tx.send(()).unwrap();
            false
        }),
    );

    ran3_rx.recv_timeout(EVENTUALLY).unwrap();
    assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));

    order.end(ids[0]);
    assert_eq!(rx.recv_timeout(EVENTUALLY).unwrap(), 1);
    assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));

    order.end(ids[1]);
    assert_eq!(rx.recv_timeout(EVENTUALLY).unwrap(), 2);
    assert_eq!(rx.recv_timeout(EVENTUALLY).unwrap(), 3);
    assert_eq!(
        rx.recv_timeout(EVENTUALLY),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
}

#[test]
fn a_closed_watch_works_off_what_it_has() {
    let order = Arc::new(EndOrder::default());
    let watch = EndWatch::start(order.clone()).unwrap();
    let (tx, rx) = mpsc::channel();
    let ids: Vec<u64> = (1..=3)
        .map(|n| {
            let tx = tx.clone();
            order.push(vec![Box::new(move || tx.send(n).unwrap())])
        })
        .collect();
    drop(tx);

    let (go1_tx, go1_rx) = mpsc::channel();
    let (go2_tx, go2_rx) = mpsc::channel();
    let (go3_tx, go3_rx) = mpsc::channel();
    let (started_tx, started_rx) = mpsc::channel();
    let (dropped_tx, dropped_rx) = mpsc::channel::<()>();

    watch.push(
        ids[0],
        Box::new(move |_| {
            started_tx.send(()).unwrap();
            go1_rx.recv_timeout(EVENTUALLY).is_ok()
        }),
    );
    watch.push(
        ids[1],
        Box::new(move |_| go2_rx.recv_timeout(EVENTUALLY).is_ok()),
    );
    watch.push(
        ids[2],
        Box::new(move |_| {
            let _owned = dropped_tx;
            go3_rx.recv_timeout(EVENTUALLY).is_ok()
        }),
    );

    started_rx.recv_timeout(EVENTUALLY).unwrap();
    let order_weak = Arc::downgrade(&order);
    drop(order);
    drop(watch);

    go1_tx.send(()).unwrap();
    go2_tx.send(()).unwrap();
    go3_tx.send(()).unwrap();

    let got: Vec<u32> = (0..3)
        .map(|_| rx.recv_timeout(EVENTUALLY).unwrap())
        .collect();
    assert_eq!(got, [1, 2, 3]);
    assert_eq!(
        dropped_rx.recv_timeout(EVENTUALLY),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    let deadline = Instant::now() + EVENTUALLY;
    while order_weak.strong_count() > 0 {
        assert!(Instant::now() < deadline, "watch thread did not exit");
        std::thread::yield_now();
    }
}
