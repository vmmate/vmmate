//! ID3D11DeviceContext::DrawInstancedIndirect / DrawIndexedInstancedIndirect / DispatchIndirect
//! under Wine (scripts/d3d-wine-tests.py): an indirect draw records the direct draw with its
//! arguments; refused arguments (unaligned, outside the buffer, no buffer) and empty draws
//! record none. The recorded draws are checked, not the command count: with a GPU executor
//! the arguments' readback pushes commands of its own.
//!
//! Each test pins its route (`VMMATE_D3D11_GPU_INDIRECT` on its own thread, [`Switch`]; an
//! unpinned one fails linux-pregate.sh, `com::EXECUTOR_SWITCHES`): the readback route (`=0`,
//! the kill switch; without an executor the CPU shadow, which records the same direct draws),
//! and a `_gpu_route` twin pinned on (`=1`, the flip's value), which records what the executor
//! reads: on the engine's executor, else on the stand-in (`com::executor_or_stand_in`).

use super::release_tests::device;
use super::*;
use crate::recorder::TestDraw;

fn args_buffer(d: &ID3D11Device, words: &[u32]) -> ID3D11Buffer {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: bytes.len() as u32,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: 0,
        CPUAccessFlags: 0,
        MiscFlags: D3D11_RESOURCE_MISC_DRAWINDIRECT_ARGS.0 as u32,
        StructureByteStride: 0,
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: bytes.as_ptr().cast(),
        SysMemPitch: 0,
        SysMemSlicePitch: 0,
    };
    let mut b = None;
    // SAFETY: a valid description and initial data of ByteWidth bytes.
    unsafe { d.CreateBuffer(&desc, Some(&init), Some(&mut b)) }.expect("buffer");
    b.expect("buffer")
}

/// `VMMATE_D3D11_GPU_INDIRECT` pinned on this thread while it lives (`crate::indirect::force`),
/// and `VMMATE_D3D11_INDIRECT_RESCUE` at its default, on (`crate::indirect::force_rescue`).
struct Switch;

impl Switch {
    fn pin(gpu: bool) -> Self {
        crate::indirect::force(Some(gpu));
        crate::indirect::force_rescue(Some(true));
        Switch
    }
}

impl Drop for Switch {
    fn drop(&mut self) {
        crate::indirect::force(None);
        crate::indirect::force_rescue(None);
    }
}

/// The draws (and indirect dispatches) `f` makes the recorder record.
fn recorded(c: &ID3D11DeviceContext, f: impl FnOnce()) -> Vec<TestDraw> {
    let cx = c.cast_object_ref::<Context>().expect("our context");
    cx.gpu.lock().unwrap().test_draws.clear();
    f();
    std::mem::take(&mut cx.gpu.lock().unwrap().test_draws)
}

#[test]
fn indirect_draws_record_their_direct_draw() {
    indirect_draws(false);
}

/// The GPU route: the draws are recorded for the GPU to read their arguments.
#[test]
fn indirect_draws_record_their_direct_draw_gpu_route() {
    let _executor =
        crate::com::executor_or_stand_in("indirect_draws_record_their_direct_draw_gpu_route");
    indirect_draws(true);
}

fn indirect_draws(gpu: bool) {
    let _route = Switch::pin(gpu);
    let _devices = crate::com::test_devices::shared();
    let (d, c) = device();
    // SAFETY: plain COM calls on live objects.
    unsafe {
        c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        // two records: a DrawInstanced at 0, a DrawIndexedInstanced (base vertex -2) at 16
        let b = args_buffer(&d, &[36, 2, 6, 1, 12, 3, 9, (-2i32) as u32, 4]);
        let id = id_of!(Buffer, Some(&b));
        assert_eq!(
            recorded(&c, || c.DrawInstancedIndirect(&b, 0)),
            [if gpu {
                TestDraw::DrawIndirect(id, 0, false)
            } else {
                TestDraw::Draw(36, 2, 6, 1)
            }]
        );
        assert_eq!(
            recorded(&c, || c.DrawIndexedInstancedIndirect(&b, 16)),
            [if gpu {
                TestDraw::DrawIndirect(id, 16, true)
            } else {
                TestDraw::Indexed(12, 3, 9, -2, 4)
            }]
        );
        assert_eq!(
            recorded(&c, || c.DispatchIndirect(&b, 8)),
            [TestDraw::DispatchIndirect(id, 8)]
        );
    }
}

#[test]
fn refused_and_empty_indirect_calls_record_nothing() {
    refused_and_empty(false);
}

/// The GPU route: refused calls record nothing as well; a zero-count draw is recorded, since
/// only the GPU reads its counts (and draws nothing).
#[test]
fn refused_and_empty_indirect_calls_record_nothing_gpu_route() {
    let _executor = crate::com::executor_or_stand_in(
        "refused_and_empty_indirect_calls_record_nothing_gpu_route",
    );
    refused_and_empty(true);
}

fn refused_and_empty(gpu: bool) {
    let _route = Switch::pin(gpu);
    let _devices = crate::com::test_devices::shared();
    let (d, c) = device();
    // SAFETY: plain COM calls on live objects.
    unsafe {
        c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        let b = args_buffer(&d, &[3, 1, 0, 0, 0, 0, 0, 0]);
        let zero_counts: &[TestDraw] = if gpu {
            &[TestDraw::DrawIndirect(id_of!(Buffer, Some(&b)), 16, false)]
        } else {
            &[]
        };
        assert_eq!(
            recorded(&c, || c.DrawInstancedIndirect(&b, 2)),
            [],
            "unaligned"
        );
        assert_eq!(
            recorded(&c, || c.DrawInstancedIndirect(&b, 20)),
            [],
            "past the end"
        );
        assert_eq!(
            recorded(&c, || c.DrawInstancedIndirect(&b, u32::MAX - 3)),
            [],
            "offset + length wraps"
        );
        assert_eq!(
            recorded(&c, || c.DrawInstancedIndirect(None, 0)),
            [],
            "no buffer"
        );
        assert_eq!(
            recorded(&c, || c.DrawInstancedIndirect(&b, 16)),
            zero_counts,
            "zero counts"
        );
        assert_eq!(
            recorded(&c, || c.DrawIndexedInstancedIndirect(&b, 16)),
            [],
            "20 bytes from 16 pass the 32-byte buffer's end"
        );
        assert_eq!(
            recorded(&c, || c.DispatchIndirect(&b, 24)),
            [],
            "dispatch past the end"
        );
        assert_eq!(
            recorded(&c, || c.DispatchIndirect(&b, 6)),
            [],
            "dispatch unaligned"
        );
        assert_eq!(
            recorded(&c, || c.DispatchIndirect(None, 0)),
            [],
            "dispatch without a buffer"
        );
    }
}

/// A deferred context's indirect draws run on the immediate context at ExecuteCommandList.
#[test]
fn deferred_indirect_draws_replay() {
    deferred_replay(false);
}

/// The GPU route: the list's draw is recorded for the GPU to read its arguments when it runs.
#[test]
fn deferred_indirect_draws_replay_gpu_route() {
    let _executor = crate::com::executor_or_stand_in("deferred_indirect_draws_replay_gpu_route");
    deferred_replay(true);
}

fn deferred_replay(gpu: bool) {
    let _route = Switch::pin(gpu);
    let _replay = super::caps11_tests::ReplayLists::pin();
    let (d, c) = device();
    // SAFETY: plain COM calls on live objects.
    unsafe {
        let b = args_buffer(&d, &[3, 1, 0, 0]);
        let gpu_draw = [TestDraw::DrawIndirect(id_of!(Buffer, Some(&b)), 0, false)];
        let list = |draw: bool| {
            let mut dc = None;
            d.CreateDeferredContext(0, Some(&mut dc))
                .expect("deferred context");
            let dc = dc.expect("deferred context");
            dc.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            if draw {
                dc.DrawInstancedIndirect(&b, 0);
            }
            let mut l = None;
            dc.FinishCommandList(false, Some(&mut l)).expect("list");
            l.expect("list")
        };
        let (with, without) = (list(true), list(false));
        assert_eq!(recorded(&c, || c.ExecuteCommandList(&without, true)), []);
        assert_eq!(
            recorded(&c, || c.ExecuteCommandList(&with, true)),
            if gpu {
                &gpu_draw[..]
            } else {
                &[TestDraw::Draw(3, 1, 0, 0)]
            },
            "the list's indirect draw was recorded"
        );
        // the arguments are read when the list runs, not when it was recorded
        let late = list(true);
        let zero: Vec<u8> = [0u32, 1, 0, 0]
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect();
        c.UpdateSubresource(&b, 0, None, zero.as_ptr().cast(), 0, 0);
        assert_eq!(
            recorded(&c, || c.ExecuteCommandList(&late, true)),
            if gpu { &gpu_draw[..] } else { &[] },
            "a zero count written after recording draws nothing (the GPU reads the zero)"
        );
    }
}

/// Every indirect call counts once by kind and route (`crate::indirect::COUNTS`, the line
/// logged with the D3D profile and at device release). Other tests run indirect calls at the
/// same time, so the deltas are lower bounds. Both switch values: the counting is the same.
#[test]
fn indirect_calls_are_counted_by_kind_and_route() {
    counted(false);
    counted(true);
}

fn counted(gpu: bool) {
    use crate::indirect::{COUNTS, Kind, Route};
    let _route = Switch::pin(gpu);
    let _devices = crate::com::test_devices::shared();
    let (d, c) = device();
    // the route an accepted draw takes depends on the executor (and its protocol) and the
    // switch: any of the first five
    let accepted = |k| -> u64 { Route::ALL[..5].iter().map(|&r| COUNTS.get(k, r)).sum() };
    let (draw, indexed, refused, dispatch) = (
        accepted(Kind::Draw),
        accepted(Kind::DrawIndexed),
        COUNTS.get(Kind::Draw, Route::Refused),
        accepted(Kind::Dispatch),
    );
    // SAFETY: plain COM calls on live objects.
    unsafe {
        c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        let b = args_buffer(&d, &[3, 1, 0, 0, 3, 1, 0, 0, 0]);
        c.DrawInstancedIndirect(&b, 0);
        c.DrawIndexedInstancedIndirect(&b, 16);
        c.DrawInstancedIndirect(&b, 2);
        c.DispatchIndirect(&b, 0);
    }
    assert!(accepted(Kind::Draw) > draw);
    assert!(accepted(Kind::DrawIndexed) > indexed);
    assert!(COUNTS.get(Kind::Draw, Route::Refused) > refused);
    assert!(accepted(Kind::Dispatch) > dispatch);
    let line = COUNTS.line().expect("a line once calls were made");
    assert!(line.starts_with("indirect calls: dispatch "), "{line}");
}

/// With the GPU route on, an indirect draw made while a PIPELINE_STATISTICS query is open reads
/// its arguments back and records the direct draw, which the query counts;
/// after End, and after a query released while open, indirect draws take the GPU route again.
#[test]
fn an_open_statistics_query_reads_indirect_arguments_back() {
    use crate::indirect::{COUNTS, Route};
    let _executor =
        crate::com::executor_or_stand_in("an_open_statistics_query_reads_indirect_arguments_back");
    let _route = Switch::pin(true);
    let _stats = crate::pipestats::TestSwitch::on();
    let _devices = crate::com::test_devices::shared();
    let (d, c) = device();
    let query = || {
        let desc = D3D11_QUERY_DESC {
            Query: D3D11_QUERY_PIPELINE_STATISTICS,
            MiscFlags: 0,
        };
        let mut q = None;
        // SAFETY: valid description and out pointer.
        unsafe { d.CreateQuery(&desc, Some(&mut q)) }.expect("CreateQuery");
        q.expect("query")
    };
    // SAFETY: plain COM calls on live objects.
    unsafe {
        c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        let b = args_buffer(&d, &[36, 2, 6, 1]);
        let id = id_of!(Buffer, Some(&b));
        let gpu = [TestDraw::DrawIndirect(id, 0, false)];
        let statistics = COUNTS.get(crate::indirect::Kind::Draw, Route::ReadbackStatistics);
        let q = query();
        c.Begin(&q);
        // (the direct draw's arguments are real on the engine's executor; the stand-in's
        // readback reads nothing real, so only the route is checked)
        let open_draws = recorded(&c, || c.DrawInstancedIndirect(&b, 0));
        assert!(
            !open_draws
                .iter()
                .any(|t| matches!(t, TestDraw::DrawIndirect(..))),
            "read back while the query is open: {open_draws:?}"
        );
        assert!(COUNTS.get(crate::indirect::Kind::Draw, Route::ReadbackStatistics) > statistics);
        c.End(&q);
        assert_eq!(recorded(&c, || c.DrawInstancedIndirect(&b, 0)), gpu);
        let open = query();
        c.Begin(&open);
        drop(open);
        assert_eq!(
            recorded(&c, || c.DrawInstancedIndirect(&b, 0)),
            gpu,
            "a query released while open closes"
        );
    }
}
