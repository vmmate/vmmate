//! Host tests of the recorder's GPU timestamp side (ts.rs): mode, clock requests, the slot pool.

use vmmate_gpucmd::cmd::timestamp::{self, Clock};
use vmmate_gpucmd::{Any, Consumer, Ext, MINOR_TIMESTAMPS};

use super::{Cal, Mode, POOL_SLOTS};
use crate::recorder::{Mapping, Recorder};

thread_local! {
    /// Sets [super::switch_on] on this test's thread only (no env writes, no test switching
    /// another one's mode: each test runs on its own thread); `None` keeps the default (on).
    static FORCE_ON: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Turns the switch on or off for the calling thread's tests.
pub(crate) fn force_on(on: bool) {
    FORCE_ON.with(|f| f.set(Some(on)));
}

pub(super) fn forced() -> Option<bool> {
    FORCE_ON.with(std::cell::Cell::get)
}

const ALIGN: usize = vmmate_gpucmd::cmd::BUFFER_MEMORY_ALIGN as usize;

unsafe fn aligned_free(p: *mut u8, len: usize) {
    // SAFETY: allocated by `aligned` with this size and alignment.
    unsafe { std::alloc::dealloc(p, std::alloc::Layout::from_size_align_unchecked(len, ALIGN)) }
}

/// Zeroed memory aligned as `BufferMemory` needs (VirtualAlloc's 16 KiB pages on the device).
fn aligned(len: usize) -> Option<Mapping> {
    let layout = std::alloc::Layout::from_size_align(len.max(1), ALIGN).ok()?;
    // SAFETY: nonzero size.
    let p = unsafe { std::alloc::alloc_zeroed(layout) };
    // SAFETY: `p` holds len.max(1) zeroed bytes until aligned_free.
    (!p.is_null()).then(|| unsafe { Mapping::from_raw(p, len.max(1), aligned_free) })
}

fn misaligned(len: usize) -> Option<Mapping> {
    let m = aligned(len + 4096)?;
    // SAFETY: test-only view 4 KiB into a mapping that is leaked (never freed twice).
    let p = unsafe { m.as_ptr().add(4096) };
    std::mem::forget(m);
    unsafe fn no_free(_: *mut u8, _: usize) {}
    // SAFETY: `p` holds len bytes (leaked memory).
    Some(unsafe { Mapping::from_raw(p, len, no_free) })
}

/// A recorder whose consumer advertises protocol 1.`minor` and records nothing (the tests read the
/// ring themselves).
fn rig(minor: u16) -> (Recorder, Consumer) {
    force_on(true);
    let mut r = Recorder::new_host().expect("recorder");
    let (base, len) = r.ring_memory();
    // SAFETY: the ring outlives the consumer (both dropped at the end of the test, consumer first).
    let c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    c.advertise_minor(minor);
    r.set_kick(Box::new(|| {}));
    (r, c)
}

/// The ext records committed so far.
fn exts(r: &mut Recorder, c: &mut Consumer) -> Vec<String> {
    r.flush();
    let mut out = Vec::new();
    while let Some(a) = c.next_any() {
        if let Any::Ext(e) = a.expect("valid") {
            out.push(format!("{e:?}"));
        }
    }
    out
}

fn gpu_cal() -> Cal {
    Cal {
        gpu: 1_000,
        qpc: 10_000,
        freq: 24_000_000,
        qpf: 10_000_000,
    }
}

#[test]
fn capability_needs_the_minor() {
    let (mut r, _c) = rig(MINOR_TIMESTAMPS - 1);
    assert!(!r.ts_capable());
    assert!(
        r.ask_clock().is_none(),
        "an older executor gets no clock request"
    );
    let (r, _c) = rig(MINOR_TIMESTAMPS);
    assert!(r.ts_capable());
}

#[test]
fn clock_request_round_trip() {
    let (mut r, mut c) = rig(MINOR_TIMESTAMPS);
    let a = r.ask_clock().expect("asked");
    assert!(a.answer().is_none(), "unanswered");
    r.flush();
    let mut req = None;
    while let Some(x) = c.next_any() {
        if let Any::Ext(Ext::Timestamp {
            kind,
            target,
            offset,
        }) = x.expect("valid")
        {
            req = Some((kind, target, offset));
        }
    }
    let (kind, target, offset) = req.expect("a clock request on the ring");
    assert_eq!(kind, timestamp::CLOCK);
    assert_ne!(target, 0);
    let (heap, heap_len) = r.heap_memory();
    assert!(offset as usize + timestamp::CLOCK_BYTES as usize <= heap_len);
    let clock = Clock {
        gpu: 77,
        host_ns: 5_000,
        frequency: 24_000_000,
    };
    // a stale answer (another tag) is not taken
    let words = timestamp::clock_words(clock, target.wrapping_add(1));
    // SAFETY: the answer's 32 bytes inside the heap (checked), 8-aligned.
    let at = unsafe { heap.add(offset as usize).cast::<u64>() };
    for (i, w) in words.iter().enumerate() {
        // SAFETY: as above.
        unsafe { at.add(i).write(*w) };
    }
    assert!(a.answer().is_none(), "another request's tag");
    for (i, w) in timestamp::clock_words(clock, target).iter().enumerate() {
        // SAFETY: as above.
        unsafe { at.add(i).write(*w) };
    }
    assert_eq!(a.answer(), Some(clock));
    let b = r.ask_clock().expect("asked again");
    assert!(
        b.answer().is_none(),
        "a new request has a new tag and fresh words"
    );
}

#[test]
fn mode_is_fixed_once() {
    let (mut r, _c) = rig(MINOR_TIMESTAMPS);
    assert_eq!(r.ts_mode(), Mode::Undecided);
    r.ts_decide(Mode::Cpu);
    r.ts_decide(Mode::Gpu(gpu_cal()));
    assert_eq!(r.ts_mode(), Mode::Cpu, "CPU stays CPU");
    let (mut r, _c) = rig(MINOR_TIMESTAMPS);
    r.ts_decide(Mode::Gpu(gpu_cal()));
    let fresh = Cal {
        gpu: 9,
        ..gpu_cal()
    };
    r.ts_decide(Mode::Gpu(fresh));
    assert_eq!(
        r.ts_mode(),
        Mode::Gpu(fresh),
        "a calibration may be refreshed"
    );
    r.ts_decide(Mode::Cpu);
    r.ts_decide(Mode::Undecided);
    assert_eq!(r.ts_mode(), Mode::Gpu(fresh), "GPU never flips back");
}

#[test]
fn slots_need_gpu_mode_and_aligned_memory() {
    let (mut r, _c) = rig(MINOR_TIMESTAMPS);
    assert!(r.ts_slot(aligned).is_none(), "undecided: no slot");
    r.ts_decide(Mode::Cpu);
    assert!(r.ts_slot(aligned).is_none(), "CPU mode: no slot");
    let (mut r, _c) = rig(MINOR_TIMESTAMPS);
    r.ts_decide(Mode::Gpu(gpu_cal()));
    assert!(
        r.ts_slot(misaligned).is_none(),
        "memory BufferMemory cannot take"
    );
    assert!(r.ts_slot(|_| None).is_none());
    assert!(
        r.ts_slot(aligned).is_some(),
        "the pool is made once memory fits"
    );
}

#[test]
fn pool_slots_end_and_read() {
    let (mut r, mut c) = rig(MINOR_TIMESTAMPS);
    r.ts_decide(Mode::Gpu(gpu_cal()));
    let s = r.ts_slot(aligned).expect("slot");
    let t = r.ts_slot(aligned).expect("slot");
    assert_ne!(s.index, t.index);
    r.flush();
    let mut pool = None;
    while let Some(x) = c.next_any() {
        if let Any::Ext(Ext::BufferMemory { buffer, addr, len }) = x.expect("valid") {
            pool = Some((buffer, addr, len));
        }
    }
    let (id, addr, len) = pool.expect("the pool's memory is given to the executor");
    assert_eq!(id, s.pool.id);
    assert!(len >= u64::from(POOL_SLOTS) * 8);
    assert_eq!(addr % vmmate_gpucmd::cmd::BUFFER_MEMORY_ALIGN, 0);
    let word = |i: u32| (addr + u64::from(i) * 8) as *mut u64;
    // SAFETY: slot words inside the pool's memory (the GPU's writes, simulated).
    unsafe { word(s.index).write(1234) };
    assert_eq!(s.read(), 1234);
    r.ts_end(&s);
    assert_eq!(s.read(), 0, "End zeroes the slot until the GPU writes it");
    let e = exts(&mut r, &mut c);
    assert_eq!(
        e,
        vec![format!(
            "{:?}",
            Ext::Timestamp {
                kind: timestamp::GPU,
                target: id,
                offset: u64::from(s.index) * 8
            }
        )]
    );
    // SAFETY: as above.
    unsafe { word(s.index).write(99) };
    assert_eq!(s.read(), 99);
    assert_eq!(t.read(), 0, "slots are independent");
}

#[test]
fn pool_exhausts_and_recycles() {
    let (mut r, _c) = rig(MINOR_TIMESTAMPS);
    r.ts_decide(Mode::Gpu(gpu_cal()));
    let mut all: Vec<_> = (0..POOL_SLOTS)
        .map(|_| r.ts_slot(aligned).expect("slot"))
        .collect();
    let mut seen: Vec<u32> = all.iter().map(|s| s.index).collect();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), POOL_SLOTS as usize, "unique slots");
    assert!(seen.iter().all(|&i| i < POOL_SLOTS));
    assert!(r.ts_slot(aligned).is_none(), "exhausted");
    let freed = all.pop().expect("one").index;
    let again = r.ts_slot(aligned).expect("a released slot is reused");
    assert_eq!(again.index, freed);
    assert_eq!(r.ts_mixed(), 0);
    r.ts_note_mixed();
    assert_eq!(r.ts_mixed(), 1);
}

#[test]
fn calibration_from_answers() {
    let qpf = 10_000_000; // Windows' QPC rate
    let c = |gpu, host_ns, frequency| Clock {
        gpu,
        host_ns,
        frequency,
    };
    // the answer's host time (ns) lies between the two QPC reads: taken
    let cal = Cal::from_answer(
        c(500, 1_000_000_000, 24_000_000),
        9_999_000,
        10_001_000,
        qpf,
    );
    assert_eq!(
        cal,
        Some(Cal {
            gpu: 500,
            qpc: 10_000_000,
            freq: 24_000_000,
            qpf
        })
    );
    // another QPC base: the midpoint
    let cal = Cal::from_answer(c(500, 5, 24_000_000), 2_000, 4_001, qpf).expect("cal");
    assert_eq!(cal.qpc, 3_000);
    let cal = Cal::from_answer(c(500, 5, 24_000_000), u64::MAX, u64::MAX - 1, qpf).expect("cal");
    assert_eq!(cal.qpc, u64::MAX - 1, "the midpoint never overflows");
    // no usable rate or no GPU time: none
    for bad in [
        c(500, 5, 0),
        c(500, 5, timestamp::PENDING),
        c(0, 5, 24_000_000),
    ] {
        assert_eq!(Cal::from_answer(bad, 0, 10, qpf), None);
    }
    assert_eq!(Cal::from_answer(c(500, 5, 24_000_000), 0, 10, 0), None);
    // an absurd host time does not overflow the conversion
    assert!(Cal::from_answer(c(500, u64::MAX, 24_000_000), 0, 10, u64::MAX).is_some());
}

#[test]
fn calibration_extrapolates() {
    let cal = gpu_cal(); // 24 MHz GPU, 10 MHz QPC, GPU 1000 at QPC 10000
    assert_eq!(cal.gpu_at(10_000), 1_000);
    assert_eq!(cal.gpu_at(20_000), 1_000 + 24_000, "1 ms later");
    assert_eq!(cal.gpu_at(9_999), 1_000 - 2);
    assert_eq!(cal.gpu_at(0), 1, "never 0 (a slot's 'not written')");
    assert_eq!(
        Cal {
            gpu: u64::MAX - 1,
            ..cal
        }
        .gpu_at(u64::MAX),
        u64::MAX,
        "saturates"
    );
    let wild = Cal {
        freq: u64::MAX,
        qpf: 1,
        ..cal
    };
    assert_eq!(wild.gpu_at(u64::MAX), u64::MAX);
}

/// Commits, then plays the executor: answers each clock request with `answer(tag)` (None: no answer)
/// and completes every fence. Returns the clock requests seen.
fn play(r: &mut Recorder, c: &mut Consumer, answer: &mut dyn FnMut() -> Option<Clock>) -> u32 {
    r.flush();
    let (heap, _) = r.heap_memory();
    let mut asks = 0;
    while let Some(x) = c.next_any() {
        match x.expect("valid") {
            Any::Ext(Ext::Timestamp {
                kind: timestamp::CLOCK,
                target,
                offset,
            }) => {
                asks += 1;
                if let Some(clock) = answer() {
                    let at = heap.wrapping_add(offset as usize).cast::<u64>();
                    for (i, w) in timestamp::clock_words(clock, target).iter().enumerate() {
                        // SAFETY: the answer's 32 bytes in the heap (the request's range), 8-aligned.
                        unsafe { at.add(i).write(*w) };
                    }
                }
            }
            Any::Core(vmmate_gpucmd::Cmd::Fence { value }) => c.signal_fence(value),
            _ => {}
        }
    }
    c.release();
    asks
}

const QPF: u64 = 10_000_000;

fn clock(frequency: u64) -> Clock {
    // host ns 1 s: QPC 10_000_000 at QPF
    Clock {
        gpu: 777,
        host_ns: 1_000_000_000,
        frequency,
    }
}

#[test]
fn handshake_starts_without_waiting_and_decides_later() {
    let (mut r, mut c) = rig(MINOR_TIMESTAMPS);
    r.ts_start(9_999_000);
    assert_eq!(r.ts_mode(), Mode::Undecided);
    r.ts_start(9_999_000);
    let mut pending = 2;
    let mut answer = || {
        Some(if pending > 0 {
            pending -= 1;
            clock(timestamp::PENDING)
        } else {
            clock(24_000_000)
        })
    };
    assert_eq!(
        play(&mut r, &mut c, &mut answer),
        1,
        "one request in flight"
    );
    // "rate pending": no new request for 20 ms
    assert_eq!(r.ts_poll(10_000_000, QPF), Mode::Undecided);
    assert_eq!(r.ts_poll(10_100_000, QPF), Mode::Undecided);
    assert_eq!(play(&mut r, &mut c, &mut answer), 0, "throttled");
    assert_eq!(r.ts_poll(10_200_000, QPF), Mode::Undecided, "asked again");
    assert_eq!(play(&mut r, &mut c, &mut answer), 1);
    assert_eq!(
        r.ts_poll(10_300_000, QPF),
        Mode::Undecided,
        "pending once more"
    );
    assert_eq!(r.ts_poll(10_600_000, QPF), Mode::Undecided);
    assert_eq!(play(&mut r, &mut c, &mut answer), 1);
    let Mode::Gpu(cal) = r.ts_poll(10_600_100, QPF) else {
        panic!("GPU mode expected");
    };
    assert_eq!((cal.gpu, cal.freq), (777, 24_000_000));
    assert_eq!(
        cal.qpc, 10_600_050,
        "the host time is outside the window (sent 10_600_000, read 10_600_100): the midpoint"
    );
    assert_eq!(
        r.ts_poll(20_000_000, QPF),
        Mode::Gpu(cal),
        "no new request once decided"
    );
    assert_eq!(play(&mut r, &mut c, &mut answer), 0);
}

#[test]
fn refresh_replaces_the_pair_at_the_same_rate_only() {
    let (mut r, mut c) = rig(MINOR_TIMESTAMPS);
    r.ts_start(9_999_000);
    play(&mut r, &mut c, &mut || Some(clock(24_000_000)));
    let Mode::Gpu(cal) = r.ts_poll(10_000_100, QPF) else {
        panic!("GPU mode expected");
    };
    r.ts_refresh(60_000_000);
    play(&mut r, &mut c, &mut || {
        Some(Clock {
            gpu: 999_999,
            ..clock(24_000_000)
        })
    });
    let Mode::Gpu(fresh) = r.ts_poll(60_000_100, QPF) else {
        panic!("stays GPU");
    };
    assert_ne!(fresh, cal);
    assert_eq!(fresh.gpu, 999_999);
    r.ts_refresh(70_000_000);
    play(&mut r, &mut c, &mut || Some(clock(1_000_000_000)));
    assert_eq!(
        r.ts_poll(70_000_100, QPF),
        Mode::Gpu(fresh),
        "another rate: ignored"
    );
    r.ts_refresh(80_000_000);
    play(&mut r, &mut c, &mut || Some(clock(0)));
    assert_eq!(
        r.ts_poll(80_000_100, QPF),
        Mode::Gpu(fresh),
        "never back to CPU"
    );
    r.ts_decide(Mode::Cpu);
    assert_eq!(r.ts_mode(), Mode::Gpu(fresh));
}

#[test]
fn rate_zero_or_lost_answers_give_cpu_times() {
    let (mut r, mut c) = rig(MINOR_TIMESTAMPS);
    r.ts_start(1);
    play(&mut r, &mut c, &mut || Some(clock(0)));
    assert_eq!(r.ts_poll(2, QPF), Mode::Cpu, "the executor cannot sample");
    let (mut r, mut c) = rig(MINOR_TIMESTAMPS);
    r.ts_start(1);
    for round in 1..=super::MAX_LOST {
        assert_eq!(play(&mut r, &mut c, &mut || None), 1, "round {round}");
        let m = r.ts_poll(2, QPF);
        if round < super::MAX_LOST {
            assert_eq!(m, Mode::Undecided, "lost answer {round}: asked again");
        } else {
            assert_eq!(m, Mode::Cpu, "too many lost answers");
        }
    }
    // an executor without the protocol: CPU at once, no request
    let (mut r, mut c) = rig(MINOR_TIMESTAMPS - 1);
    r.ts_start(1);
    assert_eq!(r.ts_mode(), Mode::Cpu);
    assert_eq!(play(&mut r, &mut c, &mut || Some(clock(24_000_000))), 0);
}

#[test]
fn a_slot_reports_dropped_and_unwritten_stamps_as_no_time() {
    let (mut r, mut c) = rig(MINOR_TIMESTAMPS);
    r.ts_decide(Mode::Gpu(gpu_cal()));
    let s = r.ts_slot(aligned).expect("slot");
    r.flush();
    let mut addr = 0;
    while let Some(x) = c.next_any() {
        if let Any::Ext(Ext::BufferMemory { addr: a, .. }) = x.expect("valid") {
            addr = a;
        }
    }
    let word = (addr + u64::from(s.index) * 8) as *mut u64;
    assert_eq!(s.gpu_time(), None, "0: not written");
    // SAFETY: the slot's word in the pool's memory (the GPU's writes, simulated).
    unsafe { word.write(timestamp::DROPPED) };
    assert_eq!(s.gpu_time(), None, "dropped");
    // SAFETY: as above.
    unsafe { word.write(42) };
    assert_eq!(s.gpu_time(), Some(42));
}

/// The answer waits in its permanent slot however much is uploaded before the next poll (the upload
/// heap is 32 MB: an answer in it would be overwritten).
#[test]
fn a_late_poll_survives_large_uploads() {
    let (mut r, mut c) = rig(MINOR_TIMESTAMPS);
    r.ts_start(9_999_000);
    assert_eq!(play(&mut r, &mut c, &mut || Some(clock(24_000_000))), 1);
    let id = r.create_buffer(
        vmmate_gpucmd::cmd::BufferDesc {
            size: 1 << 20,
            bind_flags: 0x8,
            usage: 0,
            cpu_access: 0,
            misc_flags: 0,
            structure_stride: 0,
        },
        None,
    );
    let mb = vec![0xA5u8; 1 << 20];
    for _ in 0..48 {
        r.update_buffer(id, 0, &mb);
        play(&mut r, &mut c, &mut || None);
    }
    let Mode::Gpu(cal) = r.ts_poll(10_000_100, QPF) else {
        panic!("the answer survived 48 MB of uploads");
    };
    assert_eq!(cal.freq, 24_000_000);
}

#[test]
fn brackets_see_unwritten_and_dropped_slots() {
    let (mut r, mut c) = rig(MINOR_TIMESTAMPS);
    r.ts_decide(Mode::Gpu(gpu_cal()));
    let (a, b) = (
        r.ts_slot(aligned).expect("slot"),
        r.ts_slot(aligned).expect("slot"),
    );
    r.flush();
    let mut addr = 0;
    while let Some(x) = c.next_any() {
        if let Any::Ext(Ext::BufferMemory { addr: m, .. }) = x.expect("valid") {
            addr = m;
        }
    }
    let word = |s: &super::Slot| (addr + u64::from(s.index) * 8) as *mut u64;
    r.ts_end(&a);
    let from = r.ts_ends();
    r.ts_end(&a);
    r.ts_end(&b);
    let br = r.ts_bracket(from);
    assert_eq!(
        br.indices,
        vec![a.index, b.index],
        "only the ends inside the bracket"
    );
    assert!(!br.complete(), "not written yet");
    // SAFETY: slot words in the pool's memory (the GPU's writes, simulated).
    unsafe {
        word(&a).write(10);
        word(&b).write(timestamp::DROPPED);
    }
    assert!(!br.complete(), "a dropped stamp");
    // SAFETY: as above.
    unsafe { word(&b).write(20) };
    assert!(br.complete());
    assert!(r.ts_bracket(r.ts_ends()).complete(), "an empty bracket");
    // a bracket longer than the log cannot be checked
    for _ in 0..super::END_LOG {
        r.ts_end(&a);
    }
    assert!(r.ts_bracket(from).truncated);
    assert!(!r.ts_bracket(from).complete());
}
