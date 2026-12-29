// SPDX-License-Identifier: LGPL-2.1-or-later
//! The recorder's state machine: lifetime calls, run-time fallbacks, re-entrancy, memory, counters.
mod common;

use common::*;
use std::ffi::c_void;
use std::ptr::null;
use vmmate_vkrec::arena::{self, POOL_MAX};
use vmmate_vkrec::desc::Reason;
use vmmate_vkrec::rec::{Mode, Recorder};

fn draw(rec: &Recorder, cb: &mut FakeCb, n: u32) -> u32 {
    let mut p = PDraw {
        cb,
        vertexCount: n,
        instanceCount: 1,
        firstVertex: 0,
        firstInstance: 0,
    };
    issue(rec, "vkCmdDraw", &mut p)
}

fn names(log: &[(u32, u64)]) -> Vec<&'static str> {
    log.iter()
        .map(|e| vmmate_vkrec::cmds::NAMES[e.0 as usize])
        .collect()
}

#[test]
fn nothing_reaches_wine_before_end_and_everything_at_end_in_order() {
    reset_thread();
    let rec = recorder(Mode::Batch);
    let mut cb = FakeCb::new();
    begin(&rec, &mut cb);
    take_log();
    TRANSITIONS.set(0);
    for n in 0..1000 {
        assert_eq!(draw(&rec, &mut cb, n), 0);
    }
    assert!(take_log().is_empty(), "recorded, not called");
    assert_eq!(TRANSITIONS.get(), 0);
    assert_eq!(end(&rec, &mut cb), (0, 0));
    let log = take_log();
    assert_eq!(log.len(), 1001);
    assert_eq!(
        TRANSITIONS.get(),
        1,
        "one unix call for 1000 draws and the End"
    );
    assert_eq!(names(&log)[1000], "vkEndCommandBuffer");
    let c = &rec.ctr;
    assert_eq!(c.cmds.load(std::sync::atomic::Ordering::Relaxed), 1000);
    assert_eq!(c.rec.load(std::sync::atomic::Ordering::Relaxed), 1000);
    assert_eq!(c.replays.load(std::sync::atomic::Ordering::Relaxed), 1);
    // 1000 draws of 8 + 24 bytes: one chunk, reused by the next recording
    assert_eq!(
        c.arena_bytes.load(std::sync::atomic::Ordering::Relaxed),
        1000 * 32
    );
    assert_eq!(rec.pool.len(), 1);
    begin(&rec, &mut cb);
    draw(&rec, &mut cb, 1);
    end(&rec, &mut cb);
    assert_eq!(
        rec.pool.len(),
        1,
        "the chunk came from the pool and went back"
    );
    free_cbs(&rec, &[&mut *cb]);
    rec.drain();
    assert_eq!(ALLOCS.get(), 0);
}

#[test]
fn reset_free_and_a_second_begin_drop_the_records() {
    reset_thread();
    let rec = recorder(Mode::Batch);
    let mut a = FakeCb::new();
    let mut b = FakeCb::new();
    begin(&rec, &mut a);
    begin(&rec, &mut b);
    draw(&rec, &mut a, 1);
    draw(&rec, &mut b, 2);
    let mut p = PReset {
        cb: &mut *a,
        flags: 0,
        result: -1,
    };
    issue(&rec, "vkResetCommandBuffer", &mut p);
    // b begins again without ending: its draw is dropped too
    begin(&rec, &mut b);
    draw(&rec, &mut b, 3);
    end(&rec, &mut b);
    let log = names(&take_log());
    assert_eq!(
        log,
        [
            "vkBeginCommandBuffer",
            "vkBeginCommandBuffer",
            "vkResetCommandBuffer",
            "vkBeginCommandBuffer",
            "vkCmdDraw",
            "vkEndCommandBuffer"
        ]
    );
    // a was reset: its commands now go direct (it is not recording)
    draw(&rec, &mut a, 4);
    assert_eq!(names(&take_log()), ["vkCmdDraw"]);
    // free a recording buffer: nothing replays, its memory is returned
    begin(&rec, &mut a);
    draw(&rec, &mut a, 5);
    free_cbs(&rec, &[&mut *a, std::ptr::null_mut(), &mut *b]);
    assert_eq!(
        names(&take_log()),
        ["vkBeginCommandBuffer", "vkFreeCommandBuffers"]
    );
    assert!(a.vkrec.is_null() && b.vkrec.is_null());
    rec.drain();
    assert_eq!(ALLOCS.get(), 0);
}

#[test]
fn an_unknown_pnext_member_falls_back_in_order() {
    reset_thread();
    let rec = recorder(Mode::Batch);
    let mut cb = FakeCb::new();
    begin(&rec, &mut cb);
    draw(&rec, &mut cb, 1);
    let mut app = App::new();
    let unknown = app.put([0x7fff_fff0u32, 0, 0, 0, 0, 0]);
    let d = app.put(VkDependencyInfo {
        sType: ST_DEPENDENCY_INFO,
        pNext: unknown.cast(),
        dependencyFlags: 0,
        memoryBarrierCount: 0,
        pMemoryBarriers: null(),
        bufferMemoryBarrierCount: 0,
        pBufferMemoryBarriers: null(),
        imageMemoryBarrierCount: 0,
        pImageMemoryBarriers: null(),
    });
    let p = app.put(PPipelineBarrier2 {
        cb: &mut *cb,
        pDependencyInfo: d,
    });
    let before = TRANSITIONS.get();
    issue(&rec, "vkCmdPipelineBarrier2", p);
    assert_eq!(
        TRANSITIONS.get(),
        before + 1,
        "replay and the call in one transition"
    );
    assert_eq!(
        rec.ctr.reasons[Reason::PNext as usize].load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    // the draw before it reached Wine first, then the barrier with the app's own chain
    assert_eq!(
        names(&take_log()),
        ["vkBeginCommandBuffer", "vkCmdDraw", "vkCmdPipelineBarrier2"]
    );
    // SAFETY: p is still the app's params (not scribbled).
    let next = unsafe { (*(*p).pDependencyInfo).pNext };
    assert_eq!(next, unknown.cast_const().cast());
    end(&rec, &mut cb);
    free_cbs(&rec, &[&mut *cb]);
    rec.drain();
}

#[test]
fn a_call_made_from_inside_a_replay_goes_direct() {
    reset_thread();
    let rec = recorder(Mode::Batch);
    let mut cb = FakeCb::new();
    let cbp: *mut FakeCb = &mut *cb;
    begin(&rec, &mut cb);
    draw(&rec, &mut cb, 1);
    draw(&rec, &mut cb, 2);
    take_log();
    // a debug callback from inside the first replayed draw records into the same buffer
    let recp: *const Recorder = &rec;
    REENTER.with(|r| {
        *r.borrow_mut() = Some(Box::new(move |_| {
            // SAFETY: the recorder and buffer outlive the replay.
            unsafe { draw(&*recp, &mut *cbp, 99) };
        }))
    });
    end(&rec, &mut cb);
    let log = take_log();
    assert_eq!(log.len(), 4, "{:?}", names(&log));
    assert_eq!(
        names(&log),
        ["vkCmdDraw", "vkCmdDraw", "vkCmdDraw", "vkEndCommandBuffer"]
    );
    assert_eq!(BAD.get(), 0);
    free_cbs(&rec, &[&mut *cb]);
    rec.drain();
    assert_eq!(ALLOCS.get(), 0);
}

#[test]
fn out_of_memory_goes_direct() {
    reset_thread();
    let rec = recorder(Mode::Batch);
    let mut cb = FakeCb::new();
    // the state block fails: the buffer records nothing
    FAIL_ALLOC_AFTER.set(0);
    begin(&rec, &mut cb);
    assert!(cb.vkrec.is_null());
    draw(&rec, &mut cb, 1);
    assert_eq!(names(&take_log()), ["vkBeginCommandBuffer", "vkCmdDraw"]);
    // the state is there, the chunk fails: the draw falls back
    FAIL_ALLOC_AFTER.set(1);
    begin(&rec, &mut cb);
    draw(&rec, &mut cb, 2);
    assert_eq!(names(&take_log()), ["vkBeginCommandBuffer", "vkCmdDraw"]);
    assert_eq!(
        rec.ctr.reasons[Reason::NoMemory as usize].load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    FAIL_ALLOC_AFTER.set(-1);
    draw(&rec, &mut cb, 3);
    end(&rec, &mut cb);
    assert_eq!(names(&take_log()), ["vkCmdDraw", "vkEndCommandBuffer"]);
    free_cbs(&rec, &[&mut *cb]);
    rec.drain();
    assert_eq!(ALLOCS.get(), 0);
}

#[test]
fn a_record_bigger_than_a_chunk_gets_its_own() {
    reset_thread();
    let rec = recorder(Mode::Batch);
    let mut cb = FakeCb::new();
    begin(&rec, &mut cb);
    let data = vec![0x5au8; 3 * arena::CHUNK];
    let mut p = PUpdateBuffer {
        cb: &mut *cb,
        dstBuffer: 1,
        dstOffset: 0,
        dataSize: data.len() as u64,
        pData: data.as_ptr(),
    };
    issue(&rec, "vkCmdUpdateBuffer", &mut p);
    draw(&rec, &mut cb, 1);
    take_log();
    end(&rec, &mut cb);
    assert_eq!(
        names(&take_log()),
        ["vkCmdUpdateBuffer", "vkCmdDraw", "vkEndCommandBuffer"]
    );
    // the big chunk is freed, the standard one pooled
    assert_eq!(rec.pool.len(), 1);
    free_cbs(&rec, &[&mut *cb]);
    rec.drain();
    assert_eq!(ALLOCS.get(), 0);
}

#[test]
fn the_pool_keeps_at_most_its_cap() {
    reset_thread();
    let rec = recorder(Mode::Batch);
    let mut cbs: Vec<Box<FakeCb>> = (0..POOL_MAX + 10).map(|_| FakeCb::new()).collect();
    for cb in cbs.iter_mut() {
        begin(&rec, cb);
        draw(&rec, cb, 1);
    }
    for cb in cbs.iter_mut() {
        end(&rec, cb);
    }
    assert_eq!(rec.pool.len(), POOL_MAX);
    let ptrs: Vec<*mut FakeCb> = cbs.iter_mut().map(|c| &mut **c as *mut FakeCb).collect();
    free_cbs(&rec, &ptrs);
    rec.drain();
    assert_eq!(ALLOCS.get(), 0);
}

#[test]
fn count_mode_counts_by_kind_and_logs_once_a_second() {
    reset_thread();
    NOW.set(1000);
    let rec = recorder(Mode::Count);
    let mut cb = FakeCb::new();
    begin(&rec, &mut cb);
    for n in 0..30 {
        draw(&rec, &mut cb, n);
    }
    let v = [7u64];
    let mut p = PExecuteCommands {
        cb: &mut *cb,
        commandBufferCount: 1,
        pCommandBuffers: v.as_ptr(),
    };
    issue(&rec, "vkCmdExecuteCommands", &mut p);
    end(&rec, &mut cb);
    assert_eq!(TRANSITIONS.get(), 33, "count mode batches nothing");
    let present = |rec: &Recorder| {
        let mut q = [0u64; 4];
        issue(rec, "vkQueuePresentKHR", q.as_mut_ptr().cast::<c_void>())
    };
    present(&rec);
    NOW.set(1999);
    present(&rec);
    assert!(LINES.with(|l| l.borrow().is_empty()), "under a second");
    NOW.set(2000);
    present(&rec);
    let lines = LINES.with(|l| l.borrow().clone());
    assert_eq!(lines.len(), 1);
    assert_eq!(
        lines[0],
        "vkrec: mode=count ms=1000 frames=3 cmds/f=10.3 rec/f=10.0 fallback/f=0.3 replays/f=0.0 \
         arena_kib/f=0.0 bad=0 fallbacks=lifetime:1"
    );
    free_cbs(&rec, &[&mut *cb]);
}

#[test]
fn boundary_stats_get_the_deltas_once_per_present() {
    reset_thread();
    let rec = Recorder::new(host(), Mode::Batch, true);
    let mut cb = FakeCb::new();
    begin(&rec, &mut cb);
    for n in 0..5 {
        draw(&rec, &mut cb, n);
    }
    end(&rec, &mut cb);
    let mut q = [0u64; 4];
    issue(&rec, "vkQueuePresentKHR", q.as_mut_ptr().cast::<c_void>());
    issue(&rec, "vkQueuePresentKHR", q.as_mut_ptr().cast::<c_void>());
    let s = STATS_PUSHED.with(|s| s.borrow().clone());
    assert_eq!(s, [[5, 5, 0, 1, 5 * 32, 1], [0, 0, 0, 0, 0, 1]]);
    free_cbs(&rec, &[&mut *cb]);
    rec.drain();
}

#[test]
fn the_switch_values() {
    assert_eq!(Mode::parse(None), Mode::Off);
    assert_eq!(Mode::parse(Some(b"1")), Mode::Batch);
    assert_eq!(Mode::parse(Some(b"count")), Mode::Count);
    for v in [&b"0"[..], b"", b"2", b"yes", b"COUNT", b"1 "] {
        assert_eq!(Mode::parse(Some(v)), Mode::Off, "{v:?}");
    }
    assert_eq!(mode_name(Mode::Batch), "batch");
}

#[test]
fn off_is_wine() {
    reset_thread();
    let rec = recorder(Mode::Off);
    let mut cb = FakeCb::new();
    begin(&rec, &mut cb);
    draw(&rec, &mut cb, 1);
    end(&rec, &mut cb);
    assert_eq!(TRANSITIONS.get(), 3);
    assert!(cb.vkrec.is_null(), "off allocates nothing");
}

fn begin_draws(rec: &Recorder, cb: &mut FakeCb, n: u32) {
    begin(rec, cb);
    for k in 0..n {
        draw(rec, cb, k);
    }
}

#[test]
fn reset_command_pool_drops_every_buffers_records() {
    reset_thread();
    let rec = recorder(Mode::Batch);
    let mut a = FakeCb::new();
    let mut b = FakeCb::new();
    let mut other = FakeCb::new();
    let mut pool = FakePool::with(&mut [&mut *a, &mut *b]);
    begin_draws(&rec, &mut a, 3);
    begin_draws(&rec, &mut b, 2);
    begin_draws(&rec, &mut other, 1);
    take_log();
    let mut p = PResetPool {
        device: 1,
        commandPool: &mut *pool,
        flags: 0,
        result: -1,
    };
    issue(&rec, "vkResetCommandPool", &mut p);
    assert_eq!(names(&take_log()), ["vkResetCommandPool"]);
    // a and b are back in the initial state: their End goes straight to Wine with nothing to replay
    end(&rec, &mut a);
    end(&rec, &mut b);
    assert_eq!(
        names(&take_log()),
        ["vkEndCommandBuffer", "vkEndCommandBuffer"]
    );
    end(&rec, &mut other);
    assert_eq!(
        names(&take_log()),
        ["vkCmdDraw", "vkEndCommandBuffer"],
        "a buffer of another pool keeps its records"
    );
    // an empty pool and a null pool are fine
    let mut empty = FakePool::with(&mut []);
    p.commandPool = &mut *empty;
    issue(&rec, "vkResetCommandPool", &mut p);
    p.commandPool = std::ptr::null_mut();
    issue(&rec, "vkResetCommandPool", &mut p);
    free_cbs(&rec, &[&mut *a, &mut *b, &mut *other]);
    rec.drain();
    assert_eq!(ALLOCS.get(), 0);
}

#[test]
fn a_recording_at_the_chunk_cap_is_replayed_and_goes_on() {
    reset_thread();
    let mut rec = recorder(Mode::Batch);
    rec.set_max_chunks(2);
    let rec = rec;
    let mut cb = FakeCb::new();
    begin(&rec, &mut cb);
    take_log();
    // 1 MiB updates each take a chunk of their own: the third would be a third chunk, so the first two
    // replay with it as their tail, and recording goes on
    let data = vec![7u8; 1 << 20];
    let update = |cb: &mut FakeCb| {
        let mut p = PUpdateBuffer {
            cb,
            dstBuffer: 5,
            dstOffset: 0,
            dataSize: data.len() as u64,
            pData: data.as_ptr(),
        };
        issue(&rec, "vkCmdUpdateBuffer", &mut p)
    };
    update(&mut cb);
    update(&mut cb);
    assert!(take_log().is_empty());
    update(&mut cb);
    assert_eq!(names(&take_log()), ["vkCmdUpdateBuffer"; 3]);
    assert_eq!(
        rec.ctr.reasons[Reason::TooBig as usize].load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    update(&mut cb);
    assert!(take_log().is_empty(), "recording again after the flush");
    end(&rec, &mut cb);
    assert_eq!(
        names(&take_log()),
        ["vkCmdUpdateBuffer", "vkEndCommandBuffer"]
    );
    free_cbs(&rec, &[&mut *cb]);
    rec.drain();
    assert_eq!(ALLOCS.get(), 0);
}

#[test]
fn a_bad_replay_skips_end_and_fails_it() {
    reset_thread();
    let rec = recorder(Mode::Batch);
    let mut cb = FakeCb::new();
    begin_draws(&rec, &mut cb, 2);
    take_log();
    FORCE_BAD.set(true);
    assert_eq!(end(&rec, &mut cb), (0, -13), "VK_ERROR_UNKNOWN");
    assert_eq!(
        names(&take_log()),
        ["vkCmdDraw", "vkCmdDraw"],
        "End never ran"
    );
    assert_eq!(rec.ctr.bad.load(std::sync::atomic::Ordering::Relaxed), 1);
    // a fallback's tail still runs after a bad walk (only End is withheld)
    begin_draws(&rec, &mut cb, 1);
    take_log();
    FORCE_BAD.set(true);
    let mut p = PPreprocess {
        cb: &mut *cb,
        pGeneratedCommandsInfo: null(),
        stateCommandBuffer: std::ptr::null_mut(),
    };
    issue(&rec, "vkCmdPreprocessGeneratedCommandsEXT", &mut p);
    assert_eq!(
        names(&take_log()),
        ["vkCmdDraw", "vkCmdPreprocessGeneratedCommandsEXT"]
    );
    end(&rec, &mut cb);
    free_cbs(&rec, &[&mut *cb]);
    rec.drain();
    assert_eq!(ALLOCS.get(), 0);
}

#[test]
fn preprocess_replays_the_state_buffer_first() {
    reset_thread();
    let rec = recorder(Mode::Batch);
    let mut a = FakeCb::new();
    let mut state = FakeCb::new();
    begin_draws(&rec, &mut a, 1);
    begin_draws(&rec, &mut state, 2);
    take_log();
    let mut p = PPreprocess {
        cb: &mut *a,
        pGeneratedCommandsInfo: null(),
        stateCommandBuffer: &mut *state,
    };
    issue(&rec, "vkCmdPreprocessGeneratedCommandsEXT", &mut p);
    assert_eq!(
        names(&take_log()),
        [
            "vkCmdDraw",
            "vkCmdDraw",
            "vkCmdDraw",
            "vkCmdPreprocessGeneratedCommandsEXT"
        ],
        "the state buffer's two draws, then a's draw and the call"
    );
    draw(&rec, &mut state, 9);
    assert!(take_log().is_empty(), "the state buffer still records");
    end(&rec, &mut state);
    assert_eq!(names(&take_log()), ["vkCmdDraw", "vkEndCommandBuffer"]);
    end(&rec, &mut a);
    free_cbs(&rec, &[&mut *a, &mut *state]);
    rec.drain();
    assert_eq!(ALLOCS.get(), 0);
}
