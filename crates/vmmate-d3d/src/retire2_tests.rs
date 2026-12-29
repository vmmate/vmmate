//! Retire-order tests and the leak model of FX2 (`crate::retire2`, docs/designs/d3d11-retire2.md):
//! producer memory retired behind a fence is never freed before the GPU completed that fence,
//! on main and under `VMMATE_D3D11_RETIRE2`; under the switch it is freed as soon as a wait
//! sees the fence, and memory retired past the budget behind an unsubmitted fence submits it.
//! The GPU is a fake consumer whose fence completion the test controls.

use std::cell::Cell;
use std::sync::{Arc, Mutex};

use vmmate_gpucmd::cmd::BufferDesc;
use vmmate_gpucmd::{Any, Cmd, Consumer};

use crate::recorder::{Mapping, Recorder};
use crate::retire2::{RETIRE_BUDGET, RETIRE_CAP};

thread_local! {
    /// Bytes of [`counted`] mappings freed on this thread (the recorder frees on the caller's).
    static FREED: Cell<usize> = const { Cell::new(0) };
}

const PAGE: usize = 4096;

unsafe fn counted_free(p: *mut u8, len: usize) {
    FREED.with(|f| f.set(f.get() + len));
    // SAFETY: allocated by `counted` with this size and alignment.
    unsafe { std::alloc::dealloc(p, std::alloc::Layout::from_size_align_unchecked(len, PAGE)) }
}

/// Zeroed page-aligned memory whose free is counted in [`FREED`].
fn counted(len: usize) -> Mapping {
    let layout = std::alloc::Layout::from_size_align(len, PAGE).unwrap();
    // SAFETY: nonzero size.
    let p = unsafe { std::alloc::alloc_zeroed(layout) };
    assert!(!p.is_null());
    // SAFETY: `len` zeroed bytes at `p`, freed by `counted_free` with the same layout.
    unsafe { Mapping::from_raw(p, len, counted_free) }
}

fn freed() -> usize {
    FREED.with(Cell::get)
}

/// The fake GPU: drains every command at a kick, and completes the fences it saw up to
/// `limit` (all of them when `limit` is `u64::MAX`). A `slow` one completes only when the
/// CPU waits: a kick that brings no new fence completes the oldest pending one.
struct Gpu {
    c: Consumer,
    seen: Vec<u64>,
    limit: u64,
    slow: bool,
}

impl Gpu {
    fn pump(&mut self) {
        let before = self.seen.len();
        while let Some(r) = self.c.next_any() {
            if let Any::Core(Cmd::Fence { value }) = r.expect("valid command") {
                self.seen.push(value);
            }
        }
        if self.slow {
            if self.seen.len() == before
                && let Some(&v) = self.seen.iter().min()
            {
                self.c.signal_fence(v);
                self.seen.retain(|&s| s > v);
            }
            return;
        }
        let limit = self.limit;
        if let Some(&v) = self.seen.iter().filter(|&&v| v <= limit).max() {
            self.c.signal_fence(v);
        }
        self.seen.retain(|&v| v > limit);
    }
}

type Shared = Arc<Mutex<Gpu>>;

/// A recorder in arm `retire2` over a fake GPU that completes fences only up to its limit.
fn recorder(retire2: bool) -> (Recorder, Shared) {
    let mut r = Recorder::new_host().expect("recorder");
    r.set_retire2(retire2);
    let (base, len) = r.ring_memory();
    // SAFETY: the ring outlives the kick hook (owned by the same recorder).
    let c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    let gpu = Arc::new(Mutex::new(Gpu {
        c,
        seen: Vec::new(),
        limit: u64::MAX,
        slow: false,
    }));
    let g = gpu.clone();
    r.set_kick(Box::new(move || g.lock().unwrap().pump()));
    (r, gpu)
}

/// The GPU completes nothing (`hold`) or everything (`release`) from now on.
fn hold(g: &Shared) {
    g.lock().unwrap().limit = 0;
}
fn release(g: &Shared) {
    let mut g = g.lock().unwrap();
    g.limit = u64::MAX;
    g.slow = false;
    g.pump();
}

/// Records one command, so the work fence is the next, unsubmitted one.
fn work(r: &mut Recorder) {
    r.create_buffer(
        BufferDesc {
            size: 64,
            bind_flags: 1,
            ..Default::default()
        },
        None,
    );
}

/// Both arms: memory retired behind unsubmitted work is not freed by its submission, nor
/// while the GPU has not completed that work; after it completed, it is freed.
#[test]
fn retired_memory_waits_for_its_fence_in_both_arms() {
    for retire2 in [false, true] {
        let (mut r, gpu) = recorder(retire2);
        r.flush();
        hold(&gpu);
        let base = freed();
        work(&mut r);
        let fence = r.work_fence();
        assert!(fence > r.submitted_fence());
        r.retire_memory(counted(PAGE));
        assert_eq!(r.stats().retired_bytes, PAGE as u64);
        r.flush();
        assert!(r.completed_fence() < fence, "the GPU holds the fence");
        assert_eq!(
            freed(),
            base,
            "retire2 {retire2}: freed before its fence completed"
        );
        work(&mut r);
        r.flush();
        assert_eq!(
            freed(),
            base,
            "retire2 {retire2}: a later submission frees nothing early"
        );
        release(&gpu);
        assert!(r.completed_fence() >= fence);
        r.flush();
        assert_eq!(freed() - base, PAGE, "retire2 {retire2}");
        assert_eq!(r.stats().retired_bytes, 0);
    }
}

/// Retired memory is freed in fence order: what a later fence keeps outlives what an
/// earlier, completed one released.
#[test]
fn retired_memory_frees_in_fence_order() {
    for retire2 in [false, true] {
        let (mut r, gpu) = recorder(retire2);
        r.flush();
        let base = freed();
        work(&mut r);
        let first = r.work_fence();
        r.retire_memory(counted(PAGE));
        r.flush();
        // the GPU stops after the first fence
        gpu.lock().unwrap().limit = first;
        work(&mut r);
        let second = r.work_fence();
        r.retire_memory(counted(2 * PAGE));
        r.flush();
        assert!(r.completed_fence() >= first && r.completed_fence() < second);
        work(&mut r);
        r.flush();
        assert_eq!(
            freed() - base,
            PAGE,
            "retire2 {retire2}: only the first region"
        );
        release(&gpu);
        r.flush();
        assert_eq!(freed() - base, 3 * PAGE, "retire2 {retire2}");
    }
}

/// A completed wait frees retired memory under the switch; main keeps it until the next
/// submission.
#[test]
fn retire2_frees_what_a_wait_saw_complete() {
    for retire2 in [false, true] {
        let (mut r, _gpu) = recorder(retire2);
        r.flush();
        let base = freed();
        work(&mut r);
        let fence = r.work_fence();
        r.retire_memory(counted(PAGE));
        assert!(r.wait_completed(fence));
        let expect = if retire2 { PAGE } else { 0 };
        assert_eq!(freed() - base, expect, "retire2 {retire2}");
        r.flush();
        assert_eq!(
            freed() - base,
            PAGE,
            "retire2 {retire2}: the next submission frees it"
        );
    }
}

/// Memory retired past the budget behind an unsubmitted fence: main keeps all of it until
/// the app submits; the switch submits that fence once, so the GPU can free it, and the next
/// retire frees what the GPU completed.
#[test]
fn retire2_budget_submits_the_fence_that_frees_memory() {
    let part = RETIRE_BUDGET / 2 + PAGE;
    for retire2 in [false, true] {
        let (mut r, _gpu) = recorder(retire2);
        r.flush();
        let base = freed();
        let submitted = r.submitted_fence();
        work(&mut r);
        for _ in 0..3 {
            r.retire_memory(counted(part));
        }
        let st = r.stats();
        if retire2 {
            assert_eq!(st.retire_flushes, 1, "{st:?}");
            assert!(r.submitted_fence() > submitted, "the fence went to the GPU");
            // the third region was retired after that submission: on no fence of new work
            assert!(r.completed_fence() >= r.submitted_fence());
        } else {
            assert_eq!(st.retire_flushes, 0);
            assert_eq!(r.submitted_fence(), submitted, "main submits nothing");
            assert_eq!(st.retired_bytes, 3 * part as u64);
        }
        // the third region is retired behind the submitted fence, completed too
        let early = if retire2 { 3 * part } else { 0 };
        assert_eq!(
            freed() - base,
            early,
            "retire2 {retire2}: the third retire frees what completed"
        );
        // main frees at the submission after the one that completed the fence
        r.flush();
        r.flush();
        assert_eq!(freed() - base, 3 * part, "retire2 {retire2}");
    }
}

/// With the GPU held, the budget counts only bytes retired since the last
/// submission. Retiring past it once and then many small regions behind new work submits
/// once, not once per retire (the total pending stays over the budget until the GPU
/// catches up).
#[test]
fn retire2_budget_submits_once_per_budget_while_the_gpu_is_behind() {
    let (mut r, gpu) = recorder(true);
    r.flush();
    hold(&gpu);
    let base = freed();
    work(&mut r);
    r.retire_memory(counted(RETIRE_BUDGET + PAGE));
    assert_eq!(r.stats().retire_flushes, 1);
    let n = 100;
    for _ in 0..n {
        work(&mut r);
        r.retire_memory(counted(PAGE));
    }
    let st = r.stats();
    assert_eq!(st.retire_flushes, 1, "{st:?}");
    assert_eq!(st.retired_bytes, (RETIRE_BUDGET + PAGE + n * PAGE) as u64);
    assert_eq!(freed(), base, "the GPU completed nothing");
    release(&gpu);
    r.flush();
    r.flush();
    assert_eq!(r.stats().retired_bytes, 0);
}

/// A GPU that completes work only when the CPU waits for it. The budget
/// alone submits and never waits, so retired memory grows with every release (main grows
/// the same, submitting nothing); the cap makes the retire wait for the oldest retired
/// fence, so retired memory never passes `RETIRE_CAP`, and the budget still submits about
/// once per budget's worth of releases.
#[test]
fn retire2_cap_waits_for_the_oldest_fence_when_the_gpu_is_far_behind() {
    let region = 8 << 20;
    let releases = (RETIRE_CAP / region) * 3;
    for retire2 in [false, true] {
        let (mut r, gpu) = recorder(retire2);
        r.flush();
        gpu.lock().unwrap().slow = true;
        let base = freed();
        let mut peak = 0u64;
        for _ in 0..releases {
            work(&mut r);
            r.retire_memory(counted(region));
            peak = peak.max(r.stats().retired_bytes);
        }
        let st = r.stats();
        if retire2 {
            assert!(peak <= RETIRE_CAP as u64, "peak {peak} over the cap");
            assert!(st.retire_cap_waits > 0, "{st:?}");
            let bound = (releases * region / RETIRE_BUDGET) as u64 + 1;
            assert!(
                st.retire_flushes <= bound,
                "{} submissions > {bound}",
                st.retire_flushes
            );
        } else {
            assert_eq!(peak, (releases * region) as u64, "main holds every region");
            assert_eq!((st.retire_cap_waits, st.retire_flushes), (0, 0));
        }
        release(&gpu);
        r.flush();
        r.flush();
        assert_eq!(freed() - base, releases * region, "retire2 {retire2}");
        assert_eq!(r.stats().retired_bytes, 0);
    }
}

/// The leak model (docs/designs/d3d11-retire2.md §model): a streaming phase that creates and
/// releases dynamic-buffer regions with no submission for many frames' worth of work (a
/// loading screen, or a renderer that only submits at Present while Present is starved),
/// while the GPU completes everything it is given. Retired memory on main grows with the
/// work; under the switch it stays within the budget plus one region.
#[test]
fn leak_model_unsubmitted_retires_are_bounded_only_under_the_switch() {
    let region = 4 << 20;
    let releases = (RETIRE_BUDGET / region) * 3;
    let mut peak = [0u64; 2];
    for (arm, retire2) in [false, true].into_iter().enumerate() {
        let (mut r, _gpu) = recorder(retire2);
        r.flush();
        let base = freed();
        for _ in 0..releases {
            work(&mut r);
            r.retire_memory(counted(region));
            peak[arm] = peak[arm].max(r.stats().retired_bytes);
        }
        r.flush();
        r.flush();
        assert_eq!(
            freed() - base,
            releases * region,
            "retire2 {retire2}: all freed at the end"
        );
    }
    assert_eq!(
        peak[0],
        (releases * region) as u64,
        "main holds every region"
    );
    assert!(
        peak[1] <= (RETIRE_BUDGET + region) as u64,
        "retire2 peak {} over the budget",
        peak[1]
    );
}

/// The steady state of the same model with a submission per frame and a GPU two frames
/// behind: both arms hold at most the frames in flight, so this phase alone does not grow.
#[test]
fn leak_model_per_frame_submissions_hold_only_the_frames_in_flight() {
    let region = 1 << 20;
    let per_frame = 4;
    let lag = 2u64;
    for retire2 in [false, true] {
        let (mut r, gpu) = recorder(retire2);
        r.flush();
        let mut peak = 0u64;
        for frame in 0..60u64 {
            for _ in 0..per_frame {
                work(&mut r);
                r.retire_memory(counted(region));
            }
            // the GPU completes up to `lag` frames ago
            gpu.lock().unwrap().limit = r.submitted_fence().saturating_sub(lag);
            r.flush();
            if frame > lag {
                peak = peak.max(r.stats().retired_bytes);
            }
        }
        let bound = ((lag + 2) * per_frame as u64) * region as u64;
        assert!(peak <= bound, "retire2 {retire2}: {peak} > {bound}");
        release(&gpu);
        r.flush();
        assert_eq!(r.stats().retired_bytes, 0);
    }
}

/// Past the cap a retire waits for retired fences down to the budget, and a
/// failed wait (a GPU that completes nothing) is not repeated at every retire: the next cap
/// wait comes only once a fence completed.
#[test]
fn retire2_cap_waits_down_to_the_budget_and_not_again_after_a_stall() {
    let region = 8 << 20;
    let (mut r, gpu) = recorder(true);
    r.flush();
    gpu.lock().unwrap().slow = true;
    let more = |r: &mut Recorder| {
        work(r);
        r.retire_memory(counted(region));
    };
    while r.stats().retire_cap_waits == 0 {
        more(&mut r);
    }
    let st = r.stats();
    assert!(st.retired_bytes <= RETIRE_BUDGET as u64, "{st:?}");
    // the GPU stops completing
    {
        let mut g = gpu.lock().unwrap();
        g.slow = false;
        g.limit = 0;
    }
    let waits = r.stats().retire_cap_waits;
    while r.stats().retired_bytes <= RETIRE_CAP as u64 {
        more(&mut r);
    }
    assert_eq!(
        r.stats().retire_cap_waits,
        waits + 1,
        "the wait past the cap failed"
    );
    for _ in 0..8 {
        more(&mut r);
    }
    let st = r.stats();
    assert_eq!(
        st.retire_cap_waits,
        waits + 1,
        "no wait while nothing completes: {st:?}"
    );
    assert!(st.retired_bytes > RETIRE_CAP as u64);
    // one fence completes: the next retire past the cap waits again, down to the budget
    {
        let mut g = gpu.lock().unwrap();
        let oldest = *g.seen.iter().min().expect("a pending fence");
        g.c.signal_fence(oldest);
        g.seen.retain(|&s| s > oldest);
        g.slow = true;
    }
    for _ in 0..64 {
        if r.stats().retire_cap_waits > waits + 1 {
            break;
        }
        more(&mut r);
    }
    let st = r.stats();
    assert!(st.retire_cap_waits > waits + 1, "{st:?}");
    assert!(st.retired_bytes <= RETIRE_BUDGET as u64, "{st:?}");
    release(&gpu);
    r.flush();
    r.flush();
    assert_eq!(r.stats().retired_bytes, 0);
}
