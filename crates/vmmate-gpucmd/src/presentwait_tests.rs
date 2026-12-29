//! [`super`]'s tests, and the producer/reader model of PC1 (docs/designs/present-cap.md).

use super::*;
use alloc::vec::Vec;

#[test]
fn mode_parses_only_its_words() {
    assert_eq!(Mode::parse(None), Mode::Quiet, "on since the all-on build");
    assert!(Mode::Quiet.counts() && Mode::Quiet.uncapped() && !Mode::Quiet.lines());
    assert!(Mode::On.lines() && Mode::Log.lines() && !Mode::Off.lines());
    assert_eq!(Mode::parse(Some("0")), Mode::Off, "the kill switch");
    assert_eq!(Mode::parse(Some("1")), Mode::On);
    assert_eq!(Mode::parse(Some("log")), Mode::Log);
    assert_eq!(Mode::parse(Some(" log ")), Mode::Log);
    for v in ["", "2", "on", "LOG", "true", "yes"] {
        assert_eq!(Mode::parse(Some(v)), Mode::Off, "{v:?}");
    }
    assert!(Mode::Log.counts() && !Mode::Log.uncapped());
    assert!(Mode::On.counts() && Mode::On.uncapped());
    assert!(!Mode::Off.counts() && !Mode::Off.uncapped());
}

#[test]
fn only_sync0_presents_waiting_on_a_slow_saturated_publish_side_are_dropped_and_only_when_on() {
    let slow = PUBLISH_STALL_NS;
    let sat = SATURATED_GAP_NS;
    for mode in [Mode::Off, Mode::Log, Mode::On] {
        for sync in 0..=4 {
            for inflight in 0..5 {
                for typical in [0, slow - 1, slow, 20 * slow] {
                    for gap in [0, 1, sat - 1, sat, 10 * sat] {
                        let want = if mode == Mode::On
                            && sync == 0
                            && inflight >= 2
                            && typical >= slow
                            && gap != 0
                            && gap < sat
                        {
                            Admit::Drop
                        } else {
                            Admit::Copy
                        };
                        assert_eq!(
                            admit(mode, sync, inflight, 2, typical, gap),
                            want,
                            "{mode:?} {sync} {inflight} {typical} {gap}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn the_publish_average_follows_its_samples() {
    assert_eq!(publish_average(0, 5_000), 5_000);
    let mut a = 1_000_000;
    for _ in 0..64 {
        a = publish_average(a, 9_000_000);
    }
    assert!((8_900_000..=9_000_000).contains(&a), "{a}");
    assert_eq!(
        publish_average(u64::MAX, u64::MAX),
        u64::MAX - u64::MAX / 8 + u64::MAX / 8
    );
}

#[test]
fn counters_take_a_window_a_second_and_reset() {
    let c = Counters::new();
    assert_eq!(c.take(5), None, "the first call starts the window");
    c.present(0);
    c.present(0);
    c.present(1);
    c.present(9);
    c.wait(Cause::Queue, 3_000_000);
    c.wait(Cause::Pace, 1_000_000);
    c.wait(Cause::Seq, 0);
    c.dropped();
    c.published(2_000_000);
    assert_eq!(c.take(5 + LINE_NS - 1), None);
    let s = c.take(5 + LINE_NS).expect("a second passed");
    assert_eq!(s.ns, LINE_NS);
    assert_eq!(s.sync, [2, 1, 0, 0, 1]);
    assert_eq!(s.presents(), 4);
    assert_eq!(s.wait_ns[Cause::Queue as usize], 3_000_000);
    assert_eq!(
        s.waits[Cause::Seq as usize],
        0,
        "zero waits are not counted"
    );
    assert_eq!(s.top(), Some(Cause::Queue));
    assert_eq!((s.dropped, s.published, s.publish_ns), (1, 1, 2_000_000));
    let line = s.line("d3d hwnd=1a");
    assert!(
        line.starts_with(
            "present-wait: d3d hwnd=1a 1.0s: presents 4.0/s (sync 0:2 1:1 2:0 3:0 4:1); \
             ms/frame pace 0.25 queue 0.75 seq 0.00 waitable 0.00 feed 0.00 other 0.00;"
        ),
        "{line}"
    );
    assert!(
        line.ends_with("dropped 1.0/s published 1.0/s publish 2.00ms; top queue"),
        "{line}"
    );
    // reset: the next window starts empty
    let s = c.take(5 + 2 * LINE_NS).expect("next window");
    assert_eq!(
        s,
        Snapshot {
            ns: LINE_NS,
            ..Snapshot::default()
        }
    );
    assert_eq!(s.top(), None);
    assert!(s.line("x").ends_with("top none"));
}

#[test]
fn counters_lose_nothing_across_threads() {
    let c = std::sync::Arc::new(Counters::new());
    let hs: Vec<_> = (0..4)
        .map(|_| {
            let c = c.clone();
            std::thread::spawn(move || {
                for i in 0..10_000u64 {
                    c.present((i % 3) as u32);
                    c.wait(Cause::Feed, 1);
                }
            })
        })
        .collect();
    hs.into_iter().for_each(|h| h.join().unwrap());
    assert_eq!(c.take(1), None);
    let s = c.take(1 + LINE_NS).unwrap();
    assert_eq!(s.presents(), 40_000);
    assert_eq!(s.wait_ns[Cause::Feed as usize], 40_000);
}

/// The producer/reader model. The app records a frame in `cpu_ns` and presents it; the GPU
/// renders frames serially in `gpu_ns` each (dropped Presents are still rendered) and the app
/// runs at most [`LATENCY`] frames ahead of it (DXGI frame latency); the presenter thread takes
/// each admitted Present once its frame is rendered and publishes it serially in `copy_ns`
/// (`coupled`: the publication completes only at the reader's next refresh, the 60 Hz coupling
/// G-PC looks for); the executor, and through it the app, waits while [`MAX_QUEUED`]
/// publications are outstanding; the reader (the on-screen presenter) shows the newest
/// published frame at each of its refreshes. Admission sees what the display core sees: the
/// outstanding count, the averages of released publications and the [`Backstop`] they feed.
struct Sim {
    cpu_ns: u64,
    gpu_ns: u64,
    sync: u32,
    reader_ns: u64,
    copy_ns: u64,
    coupled: bool,
    mode: Mode,
    dur_ns: u64,
}

#[derive(Debug, Default)]
struct Out {
    produced: u64,
    published: u64,
    dropped: u64,
    /// The app's waits for the publication backlog.
    backlog_wait_ns: u64,
    /// Every refresh showed the newest frame published by then, never going back.
    newest_shown: bool,
    /// Presents after [`STEADY`] (the backstop's first window has given its baseline).
    steady_produced: u64,
    /// Times the backstop turned drops off.
    trips: u64,
}

/// From here on the backstop knows the publication rate: its first window ends at the first
/// release after one second.
const STEADY: u64 = 2 * SEC;

const MAX_QUEUED: u64 = 2;
const LATENCY: usize = 3;

struct Pub {
    id: u64,
    begin: u64,
    done: u64,
}

impl Sim {
    fn next_tick(&self, t: u64) -> u64 {
        t.div_ceil(self.reader_ns) * self.reader_ns
    }

    fn run(&self) -> Out {
        let mut out = Out {
            newest_shown: true,
            ..Out::default()
        };
        let mut pubs: Vec<Pub> = Vec::new();
        let mut rendering: std::collections::VecDeque<u64> = Default::default();
        let (mut t, mut last_gpu, mut last_done, mut next_vblank, mut id) = (0u64, 0, 0, 0, 0);
        let backstop = Backstop::new();
        let mut fed = 0;
        while t < self.dur_ns {
            t += self.cpu_ns;
            if self.sync > 0 {
                // One Present per `sync` refreshes of the display (the reader's clock)
                t = t.max(next_vblank);
                next_vblank = self.next_tick(t + 1) + (u64::from(self.sync) - 1) * self.reader_ns;
            }
            id += 1;
            out.produced += 1;
            if t >= STEADY {
                out.steady_produced += 1;
            }
            let rendered = t.max(last_gpu) + self.gpu_ns;
            last_gpu = rendered;
            let released: Vec<&Pub> = pubs.iter().filter(|p| p.done <= t).collect();
            let typical = released
                .iter()
                .fold(0, |a, p| publish_average(a, p.done - p.begin));
            let gap = released.windows(2).fold(0, |a, w| {
                publish_average(a, w[1].begin.saturating_sub(w[0].done) + 1)
            });
            let inflight = pubs.iter().filter(|p| p.done > t).count() as u64;
            while fed < pubs.len() && pubs[fed].done <= t {
                backstop.published(pubs[fed].done);
                fed += 1;
            }
            match admit(self.mode, self.sync, inflight, MAX_QUEUED, typical, gap) {
                Admit::Drop if backstop.allows(t) => {
                    out.dropped += 1;
                    backstop.dropped();
                }
                _ => {
                    if inflight >= MAX_QUEUED {
                        // wait until only MAX_QUEUED - 1 are outstanding
                        let mut pending: Vec<u64> =
                            pubs.iter().map(|p| p.done).filter(|&d| d > t).collect();
                        pending.sort_unstable();
                        let free_at = pending[pending.len() - MAX_QUEUED as usize];
                        out.backlog_wait_ns += free_at - t;
                        t = free_at;
                    }
                    let begin = rendered.max(last_done);
                    let mut done = begin + self.copy_ns;
                    if self.coupled {
                        done = self.next_tick(done);
                    }
                    last_done = done;
                    pubs.push(Pub { id, begin, done });
                }
            }
            rendering.push_back(rendered);
            while rendering.len() > LATENCY {
                let oldest = rendering.pop_front().unwrap_or(0);
                t = t.max(oldest);
            }
        }
        out.published = pubs.iter().filter(|p| p.done <= self.dur_ns).count() as u64;
        out.trips = backstop.trips();
        let mut shown = 0u64;
        let mut tick = self.reader_ns;
        while tick <= self.dur_ns {
            let done: Vec<&Pub> = pubs.iter().filter(|p| p.done <= tick).collect();
            let newest = done.iter().map(|p| p.id).max().unwrap_or(0);
            // the frame holds the publication released last
            let frame = done.iter().max_by_key(|p| p.done).map_or(0, |p| p.id);
            if frame != newest || frame < shown {
                out.newest_shown = false;
            }
            shown = frame;
            tick += self.reader_ns;
        }
        out
    }
}

const SEC: u64 = 1_000_000_000;
const MS: u64 = 1_000_000;
const HZ60: u64 = SEC / 60;

fn sim(cpu_ns: u64, gpu_ns: u64, sync: u32, coupled: bool, mode: Mode) -> Out {
    sim_for(4 * SEC, cpu_ns, gpu_ns, sync, coupled, mode)
}

fn sim_for(dur_ns: u64, cpu_ns: u64, gpu_ns: u64, sync: u32, coupled: bool, mode: Mode) -> Out {
    Sim {
        cpu_ns,
        gpu_ns,
        sync,
        reader_ns: HZ60,
        copy_ns: MS / 2,
        coupled,
        mode,
        dur_ns,
    }
    .run()
}

fn per_s(n: u64) -> f64 {
    n as f64 / 4.0
}

/// Spaceship's shape: ~12 ms of GPU work a frame (83 FPS headless), a light app thread.
const SPACESHIP: (u64, u64) = (2 * MS, 12 * MS);

#[test]
fn model_a_reader_coupled_publish_side_caps_titles_at_the_refresh_today() {
    // gate-pr1 on the default desktop: 59.8 FPS for a title that runs 83 headless
    let headless = sim(SPACESHIP.0, SPACESHIP.1, 0, false, Mode::Off);
    assert!(per_s(headless.produced) > 80.0, "{headless:?}");
    for (cpu, gpu) in [SPACESHIP, (SEC / 83, MS), (SEC / 500, MS)] {
        for mode in [Mode::Off, Mode::Log] {
            let o = sim(cpu, gpu, 0, true, mode);
            let rate = per_s(o.produced);
            assert!(
                (55.0..=62.0).contains(&rate),
                "{mode:?} {cpu}: capped at {rate}"
            );
            assert!(o.backlog_wait_ns > 0);
            assert_eq!(o.dropped, 0);
        }
    }
}

#[test]
fn model_with_the_switch_cpu_bound_titles_leave_a_coupled_reader_and_newest_wins() {
    for fps in [83, 97, 144, 240, 500] {
        let o = sim(SEC / fps, MS, 0, true, Mode::On);
        // the first window learns the publication rate without drops
        let rate = o.steady_produced as f64 / 2.0;
        assert!(rate >= fps as f64 * 0.95, "{fps} FPS runs at {rate}: {o:?}");
        assert_eq!(
            o.trips, 0,
            "{fps}: drops cost no shown frame, the backstop stays out"
        );
        // the reader still gets a new frame at (nearly) every refresh; the rest are dropped
        assert!(per_s(o.published) >= 59.0, "{fps}: {o:?}");
        assert!(o.newest_shown, "{fps}: newest frame wins");
        assert!(o.published + o.dropped <= o.produced);
        assert!(o.produced - o.published - o.dropped <= MAX_QUEUED);
    }
}

#[test]
fn model_titles_below_the_refresh_are_never_dropped() {
    for (cpu, gpu) in [(SEC / 30, MS), (SEC / 59, MS), (MS, 30 * MS)] {
        for coupled in [false, true] {
            let off = sim(cpu, gpu, 0, coupled, Mode::Off);
            let on = sim(cpu, gpu, 0, coupled, Mode::On);
            assert_eq!(on.dropped, 0, "{cpu} {gpu} {coupled}");
            assert_eq!(
                (on.produced, on.published),
                (off.produced, off.published),
                "{cpu} {gpu} {coupled}"
            );
        }
    }
}

#[test]
fn model_without_a_coupling_the_switch_changes_nothing() {
    // headless-like: CPU-bound and GPU-bound titles, half-millisecond copies
    for (cpu, gpu) in [
        (SEC / 30, MS),
        (SEC / 83, MS),
        (SEC / 500, MS),
        SPACESHIP,
        (MS, 4 * MS),
        (MS, 30 * MS),
    ] {
        let off = sim(cpu, gpu, 0, false, Mode::Off);
        let on = sim(cpu, gpu, 0, false, Mode::On);
        assert_eq!(on.dropped, 0, "{cpu} {gpu}");
        assert_eq!(
            (on.produced, on.published, on.backlog_wait_ns),
            (off.produced, off.published, off.backlog_wait_ns),
            "{cpu} {gpu}"
        );
    }
}

/// The limit of a rule at the encoding side: Spaceship's shape behind a coupled publish side
/// gains app frames but would show fewer (the `MAX_QUEUED` backlog holds frames the GPU still
/// renders, so a drop leaves a refresh without a new frame). The backstop sees the publication
/// rate fall in the first window with drops and turns them off, retrying after a cooldown that
/// grows four times each time: over 30 s the title shows as many frames as at `=0` but for
/// the three windows that try (each costs a few refreshes of half a second), and later tries
/// come a minute apart. The shape's fix is its cause's (G-PC), not a drop.
#[test]
fn model_a_gpu_bound_title_behind_a_coupled_reader_keeps_its_shown_frames() {
    let dur = 30 * SEC;
    let off = sim_for(dur, SPACESHIP.0, SPACESHIP.1, 0, true, Mode::Off);
    let on = sim_for(dur, SPACESHIP.0, SPACESHIP.1, 0, true, Mode::On);
    assert_eq!(off.trips, 0);
    assert!((1..=3).contains(&on.trips), "the backstop tripped: {on:?}");
    assert!(
        on.published * 100 >= off.published * 99,
        "shown frames kept: {on:?} vs {off:?}"
    );
    assert!(
        on.dropped <= 3 * 15,
        "drops only in the windows that try: {on:?}"
    );
    assert!(on.produced >= off.produced, "{on:?} vs {off:?}");
    assert!(on.newest_shown);
}

#[test]
fn backstop_learns_the_rate_trips_on_a_loss_and_backs_off() {
    let b = Backstop::new();
    assert!(!b.allows(1), "no baseline yet");
    // 60 publications a second (30 a window), no drops: the baseline
    let mut t = SEC;
    // one window: `drops`, then `n` releases spread over it, the last one ending it
    fn window(b: &Backstop, n: u64, drops: u64, t: &mut u64) {
        for _ in 0..drops {
            b.dropped();
        }
        let start = *t;
        for i in 1..=n {
            *t = start + BACKSTOP_WINDOW_NS * i / n;
            b.published(*t);
        }
    }
    b.published(t);
    window(&b, 30, 0, &mut t);
    assert!(b.allows(t));
    // drops that cost nothing: allowed on
    window(&b, 30, 20, &mut t);
    assert!(b.allows(t) && b.trips() == 0);
    // drops and 54 a second (27 a window): off for the cooldown
    window(&b, 27, 10, &mut t);
    assert_eq!(b.trips(), 1);
    assert!(!b.allows(t) && !b.allows(t + BACKSTOP_COOLDOWN_NS - 1));
    assert!(b.allows(t + BACKSTOP_COOLDOWN_NS));
    let tripped = t;
    while t < tripped + BACKSTOP_COOLDOWN_NS {
        window(&b, 30, 0, &mut t);
    }
    // the next try fails too: four times as long
    window(&b, 27, 10, &mut t);
    assert_eq!(b.trips(), 2);
    assert!(!b.allows(t + 4 * BACKSTOP_COOLDOWN_NS - 1));
    assert!(b.allows(t + 4 * BACKSTOP_COOLDOWN_NS));
    // the cooldown stops growing at its cap
    for _ in 0..10 {
        let at = t;
        while t < at + BACKSTOP_MAX_COOLDOWN_NS {
            window(&b, 30, 0, &mut t);
        }
        window(&b, 25, 10, &mut t);
    }
    assert!(b.allows(t + BACKSTOP_MAX_COOLDOWN_NS));
    // a try that costs nothing resets it
    let at = t;
    while t < at + BACKSTOP_MAX_COOLDOWN_NS {
        window(&b, 30, 0, &mut t);
    }
    window(&b, 30, 10, &mut t);
    window(&b, 25, 10, &mut t);
    assert!(b.allows(t + BACKSTOP_COOLDOWN_NS));
    assert!(!b.allows(t + BACKSTOP_COOLDOWN_NS - 1));
}

#[test]
fn model_sync_intervals_of_one_and_more_stay_paced() {
    for sync in 1..=2u32 {
        for coupled in [false, true] {
            for (cpu, gpu) in [(SEC / 500, MS), SPACESHIP] {
                let on = sim(cpu, gpu, sync, coupled, Mode::On);
                let off = sim(cpu, gpu, sync, coupled, Mode::Off);
                assert_eq!(on.dropped, 0, "sync {sync} is never dropped");
                let rate = per_s(on.produced);
                let want = 60.0 / f64::from(sync);
                assert!(
                    (want - 1.5..=want + 1.5).contains(&rate),
                    "sync {sync}: {rate}"
                );
                assert_eq!(on.produced, off.produced, "pacing unchanged by the switch");
            }
        }
    }
}

/// The frame's seqlock as the on-screen reader uses it (vmmate-display `read_into`): a writer
/// makes the word odd, writes the pixels and makes it even; the reader accepts a copy only when
/// the word was even and unchanged around it. Over random interleavings of single steps, an
/// accepted copy is always one whole publication, whatever the producer drops.
#[test]
fn model_seqlock_readers_never_accept_a_torn_frame() {
    const PX: usize = 4;
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let mut accepted = 0;
    for _ in 0..2_000 {
        let (mut seq, mut px) = (0u64, [0u64; PX]);
        // writer: step 0 begin, 1..=PX pixels, PX + 1 end; publication g writes g everywhere
        let (mut w_step, mut generation) = (0usize, 1u64);
        // reader: step 0 reads s1, 1..=PX pixels, PX + 1 reads s2
        let (mut r_step, mut s1, mut copy) = (0usize, 0u64, [0u64; PX]);
        for _ in 0..200 {
            if next() % 3 == 0 {
                match w_step {
                    0 => seq += 1,
                    s if s <= PX => px[s - 1] = generation,
                    _ => {
                        seq += 1;
                        generation += 1;
                    }
                }
                w_step = (w_step + 1) % (PX + 2);
            } else {
                match r_step {
                    0 => s1 = seq,
                    s if s <= PX => copy[s - 1] = px[s - 1],
                    _ if s1 & 1 == 0 && seq == s1 => {
                        accepted += 1;
                        let g = s1 / 2;
                        assert!(copy.iter().all(|&p| p == g), "torn: {copy:?} at seq {s1}");
                    }
                    _ => {}
                }
                r_step = (r_step + 1) % (PX + 2);
            }
        }
    }
    assert!(
        accepted > 1_000,
        "the schedules accepted reads ({accepted})"
    );
}
