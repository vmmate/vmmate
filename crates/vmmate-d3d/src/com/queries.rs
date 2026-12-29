//! D3D11 query polls without the recorder's lock (`VMMATE_D3D11_QUERIES=1`, block QP1,
//! docs/designs/d3d11-queries.md; occlusion and timestamp queries since QX2).
//!
//! Engines spin on GetData of an event query (Superposition about 2,300 polls a second, Unity
//! about 580). The default path takes the recorder's lock on every poll to read the completed
//! fence, so each poll can queue behind a render thread that is recording draws. With the
//! switch on, a poll is one Acquire load of the consumer's completed-fence word: the work is
//! done once that word reaches the fence the End recorded. Only an issue whose fence is not
//! submitted yet takes the lock, once, to flush it (D3D11: GetData flushes unless the caller
//! passes D3D11_ASYNC_GETDATA_DONOTFLUSH). DONOTFLUSH is honoured for a poller on another
//! thread than the one that called End, which only waits for that thread's own flush, for at
//! most [`DONOTFLUSH_BUDGET_NS`]; a DONOTFLUSH poll from the End's own thread is flushed at
//! once, since nothing else on that thread can submit while it spins (DXVK ignores the flag
//! for the same reason: games spin on queries without flushing). The submitted fence is mirrored in an atomic the recorder stores at
//! each submission, so that check needs no lock either.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{Gpu, QueryCore, query_clock_ns, rec};

/// D3D11_ASYNC_GETDATA_DONOTFLUSH.
pub(crate) const DONOTFLUSH: u32 = 1;

/// How long DONOTFLUSH polls from another thread than the End's go on before the issue is
/// flushed anyway (DXVK ignores the flag outright: "some games will spin on queries without
/// ever flushing the context otherwise", d3d11_context_imm.cpp). Short: a spinner waits at
/// most this past its GPU work, well under a frame.
pub(crate) const DONOTFLUSH_BUDGET_NS: u64 = 200_000;

/// The immediate context's lock-free view of its recorder's fences.
pub(crate) struct EventPoll {
    completed: vmmate_gpucmd::FenceCell,
    submitted: Arc<AtomicU64>,
}

/// Tests: build the poll without an executor (the in-process drain completes fences as it
/// consumes them, which is what an executor with `magic_gpu_wait` reports).
#[cfg(test)]
pub(crate) static FORCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

impl EventPoll {
    /// The poll for a context on `gpu`: None with the switch off, or when fences are reported
    /// at submission rather than when the GPU finishes (`fence_wait` false: an older winemagic,
    /// whose completed word moves only at the next kick, would leave a spinner waiting forever).
    pub(crate) fn new(gpu: &Gpu, fence_wait: bool) -> Option<Box<EventPoll>> {
        #[cfg(test)]
        let fence_wait = fence_wait || FORCE.load(Ordering::Relaxed);
        if !fence_wait || !crate::pipestats::switch() {
            return None;
        }
        rec(gpu, |r| {
            Box::new(EventPoll {
                // SAFETY: the cell is read only through `ready`, which the context calls with
                // its own `gpu` (an Arc of the recorder that owns the ring) alive; dropping the
                // poll reads nothing.
                completed: unsafe { r.completed_cell() },
                submitted: r.submitted_cell(),
            })
        })
    }

    /// Whether the work before `q`'s End has completed. Lock-free unless the issue's fence
    /// has not been submitted and this poll is the one to flush it.
    pub(crate) fn ready(&self, gpu: &Gpu, q: &QueryCore, flags: u32) -> bool {
        let target = q.fence.load(Ordering::Relaxed);
        if self.completed.get() >= target {
            return true;
        }
        if self.submitted.load(Ordering::Acquire) >= target || !flush_now(q, flags) {
            return false;
        }
        if rec(gpu, |r| {
            r.submit_through_for(target, crate::bstats::col::SUBMIT_GD)
        }) == Some(true)
        {
            crate::bstats::add(crate::bstats::col::GD_FLUSHES, 1);
        }
        self.completed.get() >= target
    }
}

/// An unsubmitted issue is flushed by this poll: always without DONOTFLUSH or from the
/// thread that called End, else once the DONOTFLUSH polls of this issue have gone on for the
/// budget.
fn flush_now(q: &QueryCore, flags: u32) -> bool {
    // SAFETY: no arguments; returns the calling thread's id.
    let me = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
    if flags & DONOTFLUSH == 0 || q.end_thread.load(Ordering::Relaxed) == me {
        return true;
    }
    let now = query_clock_ns().max(1);
    match q
        .unflushed_since
        .compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed)
    {
        Ok(_) => false,
        Err(since) => now.saturating_sub(since) >= DONOTFLUSH_BUDGET_NS,
    }
}

#[cfg(test)]
mod tests {
    use super::super::release_tests::device;
    use super::super::*;
    use super::{DONOTFLUSH, DONOTFLUSH_BUDGET_NS, FORCE};
    use std::sync::atomic::{AtomicBool, Ordering};

    /// The switch (and a fence model without an executor) for one test, serialised with every
    /// test that forces them (pipestats::TestSwitch's mutex), reset on drop.
    struct Switch(#[allow(dead_code, reason = "held for its drop")] crate::pipestats::TestSwitch);
    impl Switch {
        fn on() -> Switch {
            let s = crate::pipestats::TestSwitch::on();
            FORCE.store(true, Ordering::Relaxed);
            Switch(s)
        }
        fn off() -> Switch {
            Switch(crate::pipestats::TestSwitch::off())
        }
    }
    impl Drop for Switch {
        fn drop(&mut self) {
            FORCE.store(false, Ordering::Relaxed);
            FORCE_FENCE_WAIT.store(false, Ordering::Relaxed);
        }
    }

    /// A device on the in-process drain even where winemagic has an executor (the Mac):
    /// `gate` can hold its fences only there (an asynchronous executor consumes the ring on
    /// its own thread, and a second consumer must never attach to a live ring).
    fn drained_device() -> (ID3D11Device, ID3D11DeviceContext) {
        NO_EXECUTOR.set(true);
        let dc = device();
        NO_EXECUTOR.set(false);
        dc
    }

    fn gpu_of(d: &ID3D11Device) -> Gpu {
        d.cast_object_ref::<Device>()
            .expect("our device")
            .gpu
            .clone()
    }

    /// Holds the GPU of a [`drained_device`]: the drain consumes the ring only while `open`
    /// is set (fences stay pending until then, as on a busy GPU).
    fn gate(gpu: &Gpu) -> Arc<AtomicBool> {
        let open = Arc::new(AtomicBool::new(false));
        let o = open.clone();
        rec(gpu, |r| {
            let mut drain = r.drain_kick().expect("drain");
            r.set_kick(Box::new(move || {
                if o.load(Ordering::Relaxed) {
                    drain();
                }
            }));
        });
        open
    }

    fn query(d: &ID3D11Device, kind: D3D11_QUERY) -> ID3D11Query {
        let desc = D3D11_QUERY_DESC {
            Query: kind,
            MiscFlags: 0,
        };
        let mut q = None;
        // SAFETY: valid description and out pointer.
        unsafe { d.CreateQuery(&desc, Some(&mut q)) }.expect("CreateQuery");
        q.expect("query")
    }

    /// Records some work (a buffer creation) so the next End needs a new fence.
    fn work(d: &ID3D11Device) {
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: 256,
            BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
            ..Default::default()
        };
        let mut b = None;
        // SAFETY: valid description and out pointer.
        unsafe { d.CreateBuffer(&desc, None, Some(&mut b)) }.expect("buffer");
    }

    /// GetData's HRESULT. windows-rs maps S_FALSE (a success code) to Ok too, so "not done"
    /// shows as Ok with the data left untouched.
    fn poll(c: &ID3D11DeviceContext, q: &ID3D11Query, flags: u32) -> HRESULT {
        let mut v = 0xdead_beefu32;
        // SAFETY: 4 writable bytes for an event query.
        match unsafe { c.GetData(q, Some((&raw mut v).cast()), 4, flags) } {
            Ok(()) if v == 0xdead_beef => S_FALSE,
            Ok(()) => {
                assert_eq!(v, 1, "an event query reads TRUE");
                S_OK
            }
            Err(e) => e.code(),
        }
    }

    /// GetData's own HRESULT (S_FALSE stays S_FALSE).
    fn get_data(
        c: &ID3D11DeviceContext,
        q: &ID3D11Query,
        data: *mut std::ffi::c_void,
        size: u32,
        flags: u32,
    ) -> HRESULT {
        // SAFETY: live interfaces; `data` holds `size` writable bytes (or is null with 0).
        unsafe {
            (windows_core::Interface::vtable(c).GetData)(
                windows_core::Interface::as_raw(c),
                windows_core::Interface::as_raw(q),
                data,
                size,
                flags,
            )
        }
    }

    /// Polls GetData (flushing) until the query is done, as an app spins: at once on the
    /// in-process drain, once the GPU has finished with a real executor (the Mac). Returns
    /// the number of polls.
    fn until_done(
        c: &ID3D11DeviceContext,
        q: &ID3D11Query,
        data: *mut std::ffi::c_void,
        size: u32,
    ) -> u32 {
        let t0 = std::time::Instant::now();
        let mut polls = 0;
        loop {
            polls += 1;
            match get_data(c, q, data, size, 0) {
                S_OK => return polls,
                S_FALSE => {
                    assert!(
                        t0.elapsed() < std::time::Duration::from_secs(10),
                        "query not done after 10 s ({polls} polls)"
                    );
                    std::thread::yield_now();
                }
                hr => panic!("GetData: {hr:?}"),
            }
        }
    }

    fn submitted(gpu: &Gpu) -> u64 {
        rec(gpu, |r| r.submitted_fence()).unwrap_or(0)
    }

    #[test]
    fn event_poll_is_lock_free_and_flushes_like_d3d11() {
        let _s = Switch::on();
        let (d, c) = drained_device();
        let gpu = gpu_of(&d);
        let open = gate(&gpu);
        let q = query(&d, D3D11_QUERY_EVENT);
        // SAFETY: plain context calls on our objects.
        unsafe {
            assert_eq!(
                c.GetData(&q, None, 0, 0).map_err(|e| e.code()),
                Err(DXGI_ERROR_INVALID_CALL),
                "never issued"
            );
            work(&d);
            c.End(&q);
        }
        let before = submitted(&gpu);
        // DONOTFLUSH from the End's own thread: flushed at once (nothing else on this thread
        // can submit while it spins), still not done; then no more flushes
        assert_eq!(poll(&c, &q, DONOTFLUSH), S_FALSE);
        let flushed = submitted(&gpu);
        assert!(flushed > before);
        {
            // a poll that needs the lock would block on this guard: lock-free polls answer
            let g = gpu.lock().unwrap();
            assert_eq!(poll(&c, &q, 0), S_FALSE);
            assert_eq!(poll(&c, &q, DONOTFLUSH), S_FALSE);
            drop(g);
        }
        assert_eq!(submitted(&gpu), flushed);
        // the GPU catches up
        open.store(true, Ordering::Relaxed);
        rec(&gpu, |r| r.flush());
        assert_eq!(poll(&c, &q, DONOTFLUSH), S_OK);
        assert_eq!(poll(&c, &q, 0), S_OK);
    }

    /// The lock-free poll against the device's own fences: the real completed-fence word of
    /// the executor on the Mac (done once the GPU finishes), the drain's elsewhere.
    #[test]
    fn event_poll_completes_on_the_device_executor() {
        let _s = Switch::on();
        let (d, c) = device();
        let ctx = c.cast_object_ref::<Context>().expect("our context");
        assert!(ctx.poll.is_some());
        let q = query(&d, D3D11_QUERY_EVENT);
        for _ in 0..3 {
            // SAFETY: plain context calls on our objects.
            unsafe {
                work(&d);
                c.End(&q);
            }
            let mut v = 0u32;
            until_done(&c, &q, (&raw mut v).cast(), 4);
            assert_eq!(v, 1, "an event query reads TRUE");
        }
    }

    #[test]
    fn donotflush_from_another_thread_waits_at_most_the_budget() {
        let _s = Switch::on();
        let (d, c) = drained_device();
        let gpu = gpu_of(&d);
        let _open = gate(&gpu);
        let q = query(&d, D3D11_QUERY_EVENT);
        let core = &q.cast_object_ref::<Query>().expect("our query").core;
        let ctx = c.cast_object_ref::<Context>().expect("our context");
        let p = ctx.poll.as_deref().expect("poll with the switch on");
        for round in 0..2 {
            // SAFETY: plain context calls on our objects.
            unsafe {
                work(&d);
                c.End(&q);
            }
            let before = submitted(&gpu);
            let (waited, early) = std::thread::scope(|t| {
                t.spawn(|| {
                    let t0 = query_clock_ns();
                    assert!(!p.ready(&gpu, core, DONOTFLUSH));
                    let early = submitted(&gpu);
                    while submitted(&gpu) == before {
                        assert!(!p.ready(&gpu, core, DONOTFLUSH));
                        assert!(
                            query_clock_ns() - t0 < 500 * DONOTFLUSH_BUDGET_NS,
                            "a DONOTFLUSH spinner must get its flush"
                        );
                    }
                    (query_clock_ns() - t0, early)
                })
                .join()
                .unwrap()
            });
            assert_eq!(early, before, "round {round}: DONOTFLUSH honoured at first");
            assert!(waited >= DONOTFLUSH_BUDGET_NS, "round {round}: {waited} ns");
        }
    }

    /// Timestamp, disjoint and occlusion polls (FFXIV: about 5 a frame) take the lock-free
    /// path too: no lock per poll, one flush per issue, DONOTFLUSH from another thread honoured.
    #[test]
    fn timestamp_and_occlusion_polls_are_lock_free() {
        let _s = Switch::on();
        let (d, c) = drained_device();
        let gpu = gpu_of(&d);
        let open = gate(&gpu);
        for (kind, size) in [
            (D3D11_QUERY_TIMESTAMP, 8),
            (D3D11_QUERY_TIMESTAMP_DISJOINT, 16),
            (D3D11_QUERY_OCCLUSION, 8),
            (D3D11_QUERY_OCCLUSION_PREDICATE, 4),
            (D3D11_QUERY_SO_STATISTICS, 16),
            (D3D11_QUERY_SO_OVERFLOW_PREDICATE, 4),
        ] {
            open.store(false, Ordering::Relaxed);
            let q = query(&d, kind);
            let asy: ID3D11Asynchronous = q.cast().expect("asynchronous");
            let core = query_core(&asy).expect("our query (or predicate)");
            let ctx = c.cast_object_ref::<Context>().expect("our context");
            let p = ctx.poll.as_deref().expect("poll with the switch on");
            let mut v = [0xa5u8; 16];
            // SAFETY: plain context calls on our objects.
            unsafe {
                if core.has_begin() {
                    c.Begin(&q);
                }
                work(&d);
                c.End(&q);
            }
            let before = submitted(&gpu);
            let other =
                std::thread::scope(|t| t.spawn(|| p.ready(&gpu, core, DONOTFLUSH)).join().unwrap());
            assert!(!other, "{kind:?}: not done");
            assert_eq!(
                submitted(&gpu),
                before,
                "{kind:?}: DONOTFLUSH from another thread flushes nothing at first"
            );
            let hr = get_data(&c, &q, v.as_mut_ptr().cast(), size, DONOTFLUSH);
            assert_eq!(hr, S_FALSE, "{kind:?}");
            let flushed = submitted(&gpu);
            assert!(
                flushed > before,
                "{kind:?}: the End's thread flushes at once"
            );
            {
                // a poll that needs the lock would block on this guard: lock-free polls answer
                let g = gpu.lock().unwrap();
                for f in [0, DONOTFLUSH] {
                    let hr = get_data(&c, &q, v.as_mut_ptr().cast(), size, f);
                    assert_eq!(hr, S_FALSE, "{kind:?}");
                }
                drop(g);
            }
            assert_eq!(submitted(&gpu), flushed, "{kind:?}: one flush per issue");
            assert!(
                v[..size as usize].iter().all(|&b| b == 0xa5),
                "{kind:?}: untouched until done"
            );
            open.store(true, Ordering::Relaxed);
            rec(&gpu, |r| r.flush());
            assert_eq!(
                get_data(&c, &q, v.as_mut_ptr().cast(), size, DONOTFLUSH),
                S_OK,
                "{kind:?}"
            );
            match kind {
                D3D11_QUERY_OCCLUSION => {
                    assert_ne!(u64::from_le_bytes(v[..8].try_into().unwrap()), 0, "visible")
                }
                D3D11_QUERY_OCCLUSION_PREDICATE => assert_eq!(v[0], 1, "visible"),
                D3D11_QUERY_TIMESTAMP_DISJOINT => {
                    assert_ne!(
                        u64::from_le_bytes(v[..8].try_into().unwrap()),
                        0,
                        "a frequency"
                    );
                    assert_eq!(v[8], 0, "CPU times: never disjoint");
                }
                D3D11_QUERY_TIMESTAMP => {
                    assert_ne!(u64::from_le_bytes(v[..8].try_into().unwrap()), 0, "a time")
                }
                D3D11_QUERY_SO_STATISTICS => assert_eq!(v, [0; 16], "nothing streamed out"),
                D3D11_QUERY_SO_OVERFLOW_PREDICATE => assert_eq!(v[..4], [0; 4], "no overflow"),
                _ => {}
            }
        }
    }

    /// A GPU-counted occlusion query on the lock-free path: the count read from its cell once
    /// done (not the uncounted "visible"), and "visible" for a poller that spins past the
    /// budget while the GPU is busy.
    #[test]
    fn counted_occlusion_polls_read_the_cell_or_answer_visible_past_the_budget() {
        let _s = Switch::on();
        let (d, c) = drained_device();
        let gpu = gpu_of(&d);
        let open = gate(&gpu);
        rec(&gpu, |r| r.set_occlusion(true, 0));
        for (kind, size, written, want) in [
            (D3D11_QUERY_OCCLUSION, 8u32, 1234u64, 1234u64),
            (D3D11_QUERY_OCCLUSION_PREDICATE, 4, 0, 0),
        ] {
            let q = query(&d, kind);
            let asy: ID3D11Asynchronous = q.cast().expect("asynchronous");
            let core = query_core(&asy).expect("our query (or predicate)");
            let read = |v: &[u8; 8]| match kind {
                D3D11_QUERY_OCCLUSION => u64::from_le_bytes(*v),
                _ => u64::from(v[0]),
            };
            // issue 1: the GPU stays busy, the poller spins past the budget: "visible"
            open.store(false, Ordering::Relaxed);
            // SAFETY: plain context calls on our objects.
            unsafe {
                c.Begin(&q);
                work(&d);
                c.End(&q);
            }
            assert!(core.occl.counted(), "{kind:?}: counted on the GPU");
            let mut v = [0u8; 8];
            let t0 = query_clock_ns();
            while get_data(&c, &q, v.as_mut_ptr().cast(), size, DONOTFLUSH) == S_FALSE {
                assert!(
                    query_clock_ns() - t0 < 1_000_000_000,
                    "{kind:?}: the poll budget must run out"
                );
            }
            assert!(
                query_clock_ns() - t0 >= vmmate_gpucmd::occlusion::POLL_BUDGET_NS,
                "{kind:?}: S_FALSE until the budget is spent"
            );
            assert_ne!(
                read(&v),
                0,
                "{kind:?}: past the budget the answer is visible"
            );
            open.store(true, Ordering::Relaxed);
            rec(&gpu, |r| r.flush());
            // issue 2: done; the result is the cell's value
            // SAFETY: plain context calls on our objects.
            unsafe {
                c.Begin(&q);
                work(&d);
                c.End(&q);
            }
            rec(&gpu, |r| r.flush());
            let addr = core.occl.cell.get().expect("a cell").2;
            // SAFETY: the query's own cell in the recorder's cell region, alive with the
            // recorder; the drain has consumed everything (nothing else writes it now).
            unsafe { std::ptr::write_volatile(addr as *mut u64, written) };
            let mut v = [0xa5u8; 8];
            assert_eq!(
                get_data(&c, &q, v.as_mut_ptr().cast(), size, 0),
                S_OK,
                "{kind:?}"
            );
            assert_eq!(read(&v), want, "{kind:?}: the GPU's count");
        }
    }

    #[test]
    fn switch_off_keeps_the_locked_path() {
        let _s = Switch::off();
        let (d, c) = device();
        let ctx = c.cast_object_ref::<Context>().expect("our context");
        assert!(ctx.poll.is_none());
        let q = query(&d, D3D11_QUERY_EVENT);
        // SAFETY: plain context calls on our objects.
        unsafe {
            work(&d);
            c.End(&q);
        }
        // done once the GPU finishes (Mac executor); the drain completes it at once
        let polls = until_done(&c, &q, std::ptr::null_mut(), 0);
        if !ctx.fence_wait() {
            assert_eq!(polls, 1, "no executor: done at once, as before the block");
        }
    }

    /// The statistics once they are ready (S_OK: an S_FALSE poll leaves the data untouched).
    fn stats(c: &ID3D11DeviceContext, q: &ID3D11Query) -> [u64; 11] {
        let mut v = [u64::MAX; 11];
        until_done(c, q, v.as_mut_ptr().cast(), 88);
        v
    }

    /// The draws bind no shaders: the recorder counts them, and an executor (the Mac) drops
    /// them, logging UnknownId { op: 34 (SetState), id: 0 } for the state without a vertex
    /// shader and NoState { op: 66 (Draw) } per draw (D3D11 drops a draw without a vertex
    /// shader too). Expected, not a failure.
    #[test]
    fn pipeline_statistics_count_draws_between_begin_and_end() {
        let _s = Switch::on();
        let (d, c) = device();
        let q = query(&d, D3D11_QUERY_PIPELINE_STATISTICS);
        // SAFETY: plain context calls on our objects.
        unsafe {
            c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.Draw(300, 0); // before Begin: not counted
            c.Begin(&q);
            c.Draw(36, 0);
            c.DrawInstanced(6, 4, 0, 0);
            c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_LINESTRIP);
            c.Draw(5, 0);
            c.End(&q);
            c.Draw(30, 0); // after End: not counted
        }
        let v = stats(&c, &q);
        // IAVertices, IAPrimitives, VSInvocations, GS x2, CInvocations, CPrimitives, PS
        assert_eq!(v[0], 36 + 24 + 5);
        assert_eq!(v[1], 12 + 8 + 4);
        assert_eq!(v[2], 65);
        assert_eq!((v[3], v[4]), (0, 0));
        assert_eq!((v[5], v[6]), (24, 24));
        assert_eq!(v[7], 0, "PSInvocations: GPU-only, documented zero");
        // re-issued: counts start again at Begin
        // SAFETY: plain context calls on our objects.
        unsafe {
            c.Begin(&q);
            c.End(&q);
        }
        assert_eq!(stats(&c, &q), [0; 11]);
    }

    #[test]
    fn pipeline_statistics_read_zero_with_the_switch_off() {
        let _s = Switch::off();
        let (d, c) = device();
        let q = query(&d, D3D11_QUERY_PIPELINE_STATISTICS);
        // SAFETY: plain context calls on our objects.
        unsafe {
            c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.Begin(&q);
            c.Draw(36, 0);
            c.End(&q);
        }
        assert_eq!(stats(&c, &q), [0; 11]);
    }

    /// Microbenchmark of one not-ready event poll (the GPU is busy: fences held by the
    /// gate), the default locked path against the switch's lock-free one, alone and beside
    /// a thread that keeps the recorder's lock busy the way a render thread recording draws
    /// does. Run in release: cargo test --release -p vmmate-d3d --lib bench_event_poll --
    /// --ignored --nocapture (under Wine).
    #[test]
    #[ignore = "microbenchmark: run explicitly"]
    fn bench_event_poll() {
        const POLLS: u32 = 200_000;
        let run = |on: bool, contended: bool| -> f64 {
            let _s = if on { Switch::on() } else { Switch::off() };
            // the default path locks only when fences complete on the GPU (an executor with
            // magic_gpu_wait): stand that in here
            FORCE_FENCE_WAIT.store(true, Ordering::Relaxed);
            let (d, c) = drained_device();
            let gpu = gpu_of(&d);
            let open = gate(&gpu);
            let q = query(&d, D3D11_QUERY_EVENT);
            // SAFETY: plain context calls on our objects.
            unsafe {
                work(&d);
                c.End(&q);
            }
            assert_eq!(poll(&c, &q, 0), S_FALSE);
            let stop = Arc::new(AtomicBool::new(false));
            let other = contended.then(|| {
                let (g, s) = (gpu.clone(), stop.clone());
                std::thread::spawn(move || {
                    while !s.load(Ordering::Relaxed) {
                        if let Ok(r) = g.lock() {
                            // about a draw's worth of recording under the lock
                            for _ in 0..64 {
                                std::hint::black_box(r.completed_fence());
                            }
                        }
                        std::hint::spin_loop();
                    }
                })
            });
            let t0 = std::time::Instant::now();
            for _ in 0..POLLS {
                assert_eq!(poll(&c, &q, 0), S_FALSE);
            }
            let ns = t0.elapsed().as_nanos() as f64 / f64::from(POLLS);
            stop.store(true, Ordering::Relaxed);
            if let Some(t) = other {
                t.join().unwrap();
            }
            open.store(true, Ordering::Relaxed);
            rec(&gpu, |r| r.flush());
            assert_eq!(poll(&c, &q, 0), S_OK);
            ns
        };
        for contended in [false, true] {
            let (off, on) = (run(false, contended), run(true, contended));
            eprintln!(
                "bench_event_poll{}: default {off:.1} ns/poll, VMMATE_D3D11_QUERIES=1 {on:.1} ns/poll ({:.1}x)",
                if contended {
                    " (recorder lock contended)"
                } else {
                    ""
                },
                off / on
            );
        }
    }
}
