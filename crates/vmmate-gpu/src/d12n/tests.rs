//! Cmd12 records (`vmmate_gpucmd::cmd12`) → expected `Enc12` call traces, on the mock (plan
//! §13.2 M9).

use std::sync::Arc;

use vmmate_gpucmd::cmd12::{
    self, ALL, Barrier, Barrier12, Bind, Cmd12, Error12, IndirectArg, Limits, Rect, TexLoc, VbView,
    Viewport,
};
use vmmate_gpucmd::wire::{DecodeError, List};

use super::barrier::BarrierMode;
use super::d3d::{barrier_flags, clear_flags, indirect_arg, pass_flags, state};
use super::enc::{Attachment, IndexType, LoadAction, Prim, Raster, Stages, StoreAction};
use super::list::{
    ByteRanges, Cause, Cmds, Hooks12, ListFail, ListOut, NoHooks, RawRanges, Stats12, clip,
    encode_list,
};
use super::mock::{Call, M, MockB, MockEnc12};
use super::reg::{
    Buf12, ComputePso12, GfxPso12, Heap12, Obj12, Reg12, RootSig12, RootSlot, Tex12, View12,
    ViewTarget,
};
use super::root::{RecordPages, VecPages};

const DUMMY: u64 = 0xd000_0000;
const PAGES: u64 = 0x7000_0000;

// Ids used across the tests.
const SIG: u32 = 1;
const PSO: u32 = 2;
const CPSO: u32 = 3;
const RT: u32 = 10; // texture
const RTV: u32 = 11;
const RTV2: u32 = 12; // a second RTV of the same subresource
const DS: u32 = 13;
const DSV: u32 = 14;
const RT_B: u32 = 15;
const RTV_B: u32 = 16;
const BUF: u32 = 20;
const BUF2: u32 = 21;
const HEAP: u32 = 30;
const SMP: u32 = 31;
const MESH: u32 = 40;
const TESS: u32 = 41;
const UAV: u32 = 60;
const MSAA: u32 = 61;
const TEX: u32 = 62;

fn buf(id: u32, addr: u64, len: u64) -> Obj12<MockB> {
    Obj12::Buffer(Buf12 {
        buf: M(id),
        addr,
        len,
    })
}

fn tex(id: u32, w: u32, h: u32, mips: u32, samples: u32, depth: bool) -> Obj12<MockB> {
    Obj12::Texture(Tex12 {
        tex: M(id),
        width: w,
        height: h,
        depth: 1,
        layers: 1,
        mips,
        samples,
        block_h: 1,
        block_w: 1,
        block_bytes: 4,
        is_depth: depth,
        has_stencil: depth,
    })
}

fn view(res: u32, level: u32, depth: bool) -> Obj12<MockB> {
    Obj12::View(View12 {
        resource: res,
        target: ViewTarget::Texture {
            tex: M(res),
            level,
            slice: 0,
            slices: 1,
            width: 64,
            height: 32,
            samples: 1,
            is_depth: depth,
            has_stencil: depth,
        },
    })
}

fn reg() -> Reg12<MockB> {
    let r = Reg12::new(Buf12 {
        buf: M(0),
        addr: DUMMY,
        len: 64 << 10,
    });
    r.insert(
        SIG,
        Obj12::RootSig(RootSig12 {
            len: 24,
            params: vec![
                RootSlot::Consts { offset: 0, num: 2 },
                RootSlot::View { offset: 8 },
                RootSlot::Table { offset: 16 },
            ],
        }),
    );
    let gfx = |mesh, tess| GfxPso12 {
        pso: M(PSO),
        ds: Some(M(PSO)),
        raster: Raster::default(),
        root_sig: SIG,
        mesh,
        tess,
        samplers: Default::default(),
    };
    r.insert(PSO, Obj12::Gfx(gfx(None, false)));
    r.insert(
        MESH,
        Obj12::Gfx(GfxPso12 {
            pso: M(MESH),
            ..gfx(Some(([32, 1, 1], [64, 1, 1])), false)
        }),
    );
    r.insert(
        TESS,
        Obj12::Gfx(GfxPso12 {
            pso: M(TESS),
            ..gfx(None, true)
        }),
    );
    r.insert(
        CPSO,
        Obj12::Compute(ComputePso12 {
            pso: M(CPSO),
            threads: [8, 8, 1],
            root_sig: SIG,
            samplers: Default::default(),
        }),
    );
    r.insert(RT, tex(RT, 64, 32, 1, 1, false));
    r.insert(RTV, view(RT, 0, false));
    r.insert(RTV2, view(RT, 0, false));
    r.insert(DS, tex(DS, 64, 32, 1, 1, true));
    r.insert(DSV, view(DS, 0, true));
    r.insert(RT_B, tex(RT_B, 64, 32, 1, 1, false));
    r.insert(RTV_B, view(RT_B, 0, false));
    r.insert(BUF, buf(BUF, 0x1000_0000, 0x10000));
    r.insert(BUF2, buf(BUF2, 0x2000_0000, 0x10000));
    assert!(r.map_va(BUF, 0x5_0000_0000, 0x10000, 0));
    assert!(r.map_va(BUF2, 0x5_0001_0000, 0x10000, 0));
    r.insert(
        HEAP,
        Obj12::Heap(Heap12 {
            addr: 0x3000_0000,
            count: 1000,
            version: 1,
            mirrored: true,
        }),
    );
    r.insert(
        SMP,
        Obj12::Heap(Heap12 {
            addr: 0x3100_0000,
            count: 16,
            version: 1,
            mirrored: true,
        }),
    );
    let uav = r.get(BUF).unwrap();
    r.insert(
        UAV,
        Obj12::View(View12 {
            resource: BUF,
            target: ViewTarget::Buffer {
                buf: uav,
                offset: 256,
                len: 1024,
            },
        }),
    );
    r.insert(MSAA, tex(MSAA, 64, 32, 1, 4, false));
    r.insert(TEX, tex(TEX, 64, 32, 3, 1, false));
    r
}

/// A test record's array, kept for the whole test run (leaked: lists borrow their arrays).
fn sl<T>(v: Vec<T>) -> List<'static, T> {
    List::Slice(v.leak())
}

/// Runs `cmds` from any record source.
fn run_src(
    reg: &Reg12<MockB>,
    cmds: &mut (impl Cmds + ?Sized),
    mode: BarrierMode,
    hooks: &mut impl Hooks12,
) -> (
    MockEnc12,
    Result<ListOut<MockB>, ListFail>,
    RecordPages<VecPages>,
) {
    let mut enc = MockEnc12::on(reg, PAGES);
    let mut pages = RecordPages::new(VecPages::new(PAGES));
    let r = encode_list(reg, cmds, &mut enc, &mut pages, hooks, mode);
    assert_h1(&enc.calls);
    (enc, r, pages)
}

fn run_with(
    reg: &Reg12<MockB>,
    cmds: &[Cmd12],
    mode: BarrierMode,
    hooks: &mut impl Hooks12,
) -> (
    MockEnc12,
    Result<ListOut<MockB>, ListFail>,
    RecordPages<VecPages>,
) {
    run_src(reg, &mut cmds.to_vec()[..], mode, hooks)
}

fn run(cmds: &[Cmd12]) -> (MockEnc12, ListOut<MockB>) {
    let reg = reg();
    let (enc, r, _) = run_with(&reg, cmds, BarrierMode::Full, &mut NoHooks);
    (enc, r.unwrap_or_else(|e| panic!("list failed: {e:?}")))
}

fn trace(cmds: &[Cmd12]) -> Vec<String> {
    run(cmds).0.trace()
}

/// H1: every encoder open is followed at once by a full queue barrier; residency follows begin.
fn assert_h1(calls: &[Call]) {
    for (i, c) in calls.iter().enumerate() {
        if matches!(c, Call::OpenRender(_) | Call::OpenCompute) {
            assert!(
                matches!(
                    calls.get(i + 1),
                    Some(Call::QueueBarrier(Stages::ALL, Stages::ALL, _))
                ),
                "encoder open at {i} without the H1 barrier"
            );
        }
        if matches!(c, Call::BeginBuffer) {
            assert_eq!(
                calls.get(i + 1),
                Some(&Call::UseResidency),
                "residency set after begin"
            );
        }
    }
}

fn gfx_setup() -> Vec<Cmd12<'static>> {
    vec![
        Cmd12::SetRootSig {
            bind: Bind::Graphics,
            sig: SIG,
        },
        Cmd12::SetPso { pso: PSO },
        Cmd12::Topology(4),
        Cmd12::Viewports(List::Slice(&[Viewport {
            x: 0.0,
            y: 0.0,
            width: 64.0,
            height: 32.0,
            min_depth: 0.0,
            max_depth: 1.0,
        }])),
    ]
}

fn draw() -> Cmd12<'static> {
    Cmd12::Draw {
        vertices: 3,
        instances: 1,
        first_vertex: 0,
        first_instance: 0,
    }
}

fn targets(rtv: u32, dsv: u32) -> Cmd12<'static> {
    Cmd12::Targets {
        rtvs: sl(vec![rtv]),
        dsv,
        flags: 0,
    }
}

fn with(
    mut a: Vec<Cmd12<'static>>,
    b: impl IntoIterator<Item = Cmd12<'static>>,
) -> Vec<Cmd12<'static>> {
    a.extend(b);
    a
}

fn compute_setup() -> Vec<Cmd12<'static>> {
    vec![
        Cmd12::SetRootSig {
            bind: Bind::Compute,
            sig: SIG,
        },
        Cmd12::SetPso { pso: CPSO },
    ]
}

fn dispatch() -> Cmd12<'static> {
    Cmd12::Dispatch { x: 4, y: 4, z: 1 }
}

/// A legacy barrier on a whole resource (`flags`: D3D12_RESOURCE_BARRIER_FLAGS).
fn bar(kind: u32, flags: u32, resource: u32, before: u32, after: u32) -> Barrier {
    Barrier {
        kind,
        flags,
        resource,
        after_resource: 0,
        subresource: 0,
        before,
        after,
    }
}

fn uav_barrier(res: u32) -> Cmd12<'static> {
    Cmd12::Barriers(sl(vec![bar(cmd12::barrier::UAV, 0, res, 0, 0)]))
}

fn transition(res: u32, before: u32, after: u32) -> Cmd12<'static> {
    Cmd12::Barriers(sl(vec![bar(
        cmd12::barrier::TRANSITION,
        0,
        res,
        before,
        after,
    )]))
}

/// A subresource copy location.
fn loc_sub(resource: u32, subresource: u32) -> TexLoc {
    TexLoc {
        resource,
        kind: 0,
        subresource,
        offset: 0,
        format: 0,
        width: 0,
        height: 0,
        depth: 0,
        row_pitch: 0,
    }
}

/// An inline command signature of one argument of `kind` (D3D12_INDIRECT_ARGUMENT_TYPE).
fn sig1(kind: u32) -> List<'static, IndirectArg> {
    sl(vec![IndirectArg {
        kind,
        a: 0,
        b: 0,
        c: 0,
    }])
}

fn passes(calls: &[Call]) -> Vec<super::mock::Pass> {
    calls
        .iter()
        .filter_map(|c| {
            if let Call::OpenRender(p) = c {
                Some(p.clone())
            } else {
                None
            }
        })
        .collect()
}

#[test]
fn one_draw_full_trace() {
    let t = trace(&with(gfx_setup(), [targets(RTV, DSV), draw()]));
    assert_eq!(
        t,
        [
            "begin",
            "residency",
            "render[c0:t10 load, d:t13 load, s:t13 load]",
            "qbar",
            "pso2",
            "ds",
            "raster",
            "viewports",
            "scissors",
            "root",
            "heaps",
            "draw",
            "store Color(0) Store",
            "store Depth Store",
            "store Stencil Store",
            "end",
            "endbuf",
        ]
    );
}

#[test]
fn state_applied_once_per_encoder() {
    let t = trace(&with(
        gfx_setup(),
        [
            targets(RTV, 0),
            draw(),
            draw(),
            Cmd12::BlendFactor([1.0; 4]),
            draw(),
        ],
    ));
    assert_eq!(t.iter().filter(|c| *c == "pso2").count(), 1);
    assert_eq!(
        t.iter().filter(|c| *c == "root").count(),
        1,
        "unchanged root state binds nothing"
    );
    assert_eq!(t.iter().filter(|c| *c == "blend").count(), 1);
    assert_eq!(t.iter().filter(|c| *c == "draw").count(), 3);
}

#[test]
fn clear_before_draw_folds_into_load() {
    // The clear names RTV2, the pass binds RTV: same subresource, so one clear load.
    let (enc, _) = run(&with(
        gfx_setup(),
        [
            Cmd12::ClearRtv {
                view: RTV2,
                color: [0.5, 0.0, 0.0, 1.0],
                rects: List::Slice(&[]),
            },
            targets(RTV, 0),
            draw(),
        ],
    ));
    let p = passes(&enc.calls);
    assert_eq!(p.len(), 1, "no separate clear pass: {:?}", enc.trace());
    assert_eq!(p[0].colors[0].load, LoadAction::Clear);
    assert_eq!(p[0].colors[0].clear, [0.5, 0.0, 0.0, 1.0]);
    assert_eq!(
        p[0].colors[0].store,
        StoreAction::Unknown,
        "store is deferred"
    );
}

#[test]
fn depth_and_stencil_clears_merge() {
    let (enc, _) = run(&with(
        gfx_setup(),
        [
            Cmd12::ClearDsv {
                view: DSV,
                flags: clear_flags::DEPTH,
                depth: 0.25,
                stencil: 0,
                rects: List::Slice(&[]),
            },
            Cmd12::ClearDsv {
                view: DSV,
                flags: clear_flags::STENCIL,
                depth: 0.0,
                stencil: 7,
                rects: List::Slice(&[]),
            },
            targets(RTV, DSV),
            draw(),
        ],
    ));
    let p = &passes(&enc.calls)[0];
    assert_eq!(p.colors[0].load, LoadAction::Load);
    let (d, s) = (p.depth.as_ref().unwrap(), p.stencil.as_ref().unwrap());
    assert_eq!((d.load, d.clear[0]), (LoadAction::Clear, 0.25));
    assert_eq!((s.load, s.clear[0]), (LoadAction::Clear, 7.0));
}

#[test]
fn clear_after_draws_splits_the_pass() {
    let t = trace(&with(
        gfx_setup(),
        [
            targets(RTV, 0),
            draw(),
            Cmd12::ClearRtv {
                view: RTV,
                color: [0.0; 4],
                rects: List::Slice(&[]),
            },
            draw(),
        ],
    ));
    assert_eq!(
        t.iter()
            .filter(|c| c.starts_with("render"))
            .collect::<Vec<_>>(),
        ["render[c0:t10 load]", "render[c0:t10 clear]"]
    );
}

#[test]
fn unconsumed_clear_runs_as_clear_pass() {
    let (enc, _) = run(&with(
        gfx_setup(),
        [
            Cmd12::ClearRtv {
                view: RTV_B,
                color: [1.0; 4],
                rects: List::Slice(&[]),
            },
            targets(RTV, 0),
            draw(),
        ],
    ));
    let t = enc.trace();
    let p = passes(&enc.calls);
    assert_eq!(p.len(), 2, "{t:?}");
    assert_eq!(p[1].colors[0].tex.0, RT_B, "the clear runs at the list end");
    assert_eq!(
        (p[1].colors[0].load, p[1].colors[0].store),
        (LoadAction::Clear, StoreAction::Store)
    );
    assert_eq!(
        &t[t.len() - 4..],
        ["render[c0:t15 clear]", "qbar", "end", "endbuf"]
    );
    // Before a dispatch, a pending clear runs first.
    let (enc, _) = run(&with(
        compute_setup(),
        [
            Cmd12::ClearRtv {
                view: RTV_B,
                color: [1.0; 4],
                rects: List::Slice(&[]),
            },
            dispatch(),
        ],
    ));
    let t = enc.trace();
    let clear = t.iter().position(|c| c.starts_with("render")).unwrap();
    let disp = t.iter().position(|c| c == "dispatch").unwrap();
    assert!(clear < disp, "{t:?}");
}

#[test]
fn clear_rects() {
    let reg = reg();
    let partial = with(
        gfx_setup(),
        [Cmd12::ClearRtv {
            view: RTV,
            color: [0.0; 4],
            rects: List::Slice(&[Rect {
                left: 0,
                top: 0,
                right: 8,
                bottom: 8,
            }]),
        }],
    );
    let (_, r, _) = run_with(&reg, &partial, BarrierMode::Full, &mut NoHooks);
    assert_eq!(r.err(), Some(ListFail::Fallback(Cause::ClearRects)));
    let whole = with(
        gfx_setup(),
        [
            Cmd12::ClearRtv {
                view: RTV,
                color: [0.0; 4],
                rects: List::Slice(&[Rect {
                    left: -4,
                    top: 0,
                    right: 100,
                    bottom: 32,
                }]),
            },
            targets(RTV, 0),
            draw(),
        ],
    );
    assert_eq!(
        passes(&run(&whole).0.calls)[0].colors[0].load,
        LoadAction::Clear
    );
}

#[test]
fn discard_before_and_inside_a_pass() {
    let (enc, _) = run(&with(
        gfx_setup(),
        [
            Cmd12::DiscardResource {
                resource: RT,
                first: 0,
                count: ALL,
            },
            targets(RTV, 0),
            draw(),
        ],
    ));
    assert_eq!(passes(&enc.calls)[0].colors[0].load, LoadAction::DontCare);
    // Discarding a bound attachment ends the pass with a DontCare store; the next pass on it
    // does not load; a third pass (after the second stored) loads again.
    let (enc, _) = run(&with(
        gfx_setup(),
        [
            targets(RTV, 0),
            draw(),
            Cmd12::DiscardResource {
                resource: RT,
                first: 0,
                count: ALL,
            },
            draw(),
            targets(RTV_B, 0),
            draw(),
            targets(RTV, 0),
            draw(),
        ],
    ));
    let t = enc.trace();
    assert!(t.contains(&"store Color(0) DontCare".to_string()), "{t:?}");
    let loads: Vec<LoadAction> = passes(&enc.calls)
        .iter()
        .map(|p| p.colors[0].load)
        .collect();
    assert_eq!(
        loads,
        [
            LoadAction::Load,
            LoadAction::DontCare,
            LoadAction::Load,
            LoadAction::Load
        ]
    );
}

#[test]
fn full_barrier_inside_a_pass_splits_it() {
    let t = trace(&with(
        gfx_setup(),
        [targets(RTV, 0), draw(), uav_barrier(BUF), draw()],
    ));
    assert_eq!(t.iter().filter(|c| c.starts_with("render")).count(), 2);
    assert!(
        !t.iter().any(|c| c.starts_with("ebar")),
        "the split pass's queue barrier orders it: {t:?}"
    );
}

#[test]
fn exact_barriers_in_a_pass() {
    let reg = reg();
    let run_exact = |cmds: &[Cmd12]| {
        run_with(&reg, cmds, BarrierMode::Exact, &mut NoHooks)
            .0
            .trace()
    };
    // Fragment → fragment on a resource that is not a target: one encoder barrier, no split.
    let t = run_exact(&with(
        gfx_setup(),
        [
            targets(RTV, 0),
            draw(),
            transition(RT_B, state::RENDER_TARGET, state::PIXEL_SHADER_RESOURCE),
            draw(),
        ],
    ));
    assert_eq!(
        t.iter().filter(|c| c.starts_with("render")).count(),
        1,
        "{t:?}"
    );
    let eb = t
        .iter()
        .position(|c| c == "ebar(F->F)")
        .expect("encoder barrier");
    assert_eq!(t[eb + 1], "draw", "emitted right before the next draw");
    // Fragment → vertex cannot be ordered in a TBDR pass (M4).
    let t = run_exact(&with(
        gfx_setup(),
        [
            targets(RTV, 0),
            draw(),
            transition(RT_B, state::RENDER_TARGET, state::NON_PIXEL_SHADER_RESOURCE),
            draw(),
        ],
    ));
    assert_eq!(
        t.iter().filter(|c| c.starts_with("render")).count(),
        2,
        "{t:?}"
    );
    // A barrier on a bound target ends the pass even when its masks would fit.
    let t = run_exact(&with(
        gfx_setup(),
        [
            targets(RTV, 0),
            draw(),
            transition(RT, state::RENDER_TARGET, state::PIXEL_SHADER_RESOURCE),
            draw(),
        ],
    ));
    assert_eq!(
        t.iter().filter(|c| c.starts_with("render")).count(),
        2,
        "{t:?}"
    );
    // Consecutive barrier records coalesce into one encoder barrier.
    let t = run_exact(&with(
        gfx_setup(),
        [
            targets(RTV, 0),
            draw(),
            transition(RT_B, state::RENDER_TARGET, state::PIXEL_SHADER_RESOURCE),
            transition(DS, state::DEPTH_WRITE, state::PIXEL_SHADER_RESOURCE),
            draw(),
        ],
    ));
    assert_eq!(
        t.iter().filter(|c| c.starts_with("ebar")).count(),
        1,
        "{t:?}"
    );
}

#[test]
fn read_to_read_transitions_order_nothing() {
    let reg = reg();
    // S6: PIXEL_SRV → NON_PIXEL_SRV | PIXEL_SRV would be fragment → vertex (a split, M4), but no
    // work writes on either side: exact drops it, full keeps it as All → All (a split too).
    let cmds = with(
        gfx_setup(),
        [
            targets(RTV, 0),
            draw(),
            transition(
                RT_B,
                state::PIXEL_SHADER_RESOURCE,
                state::NON_PIXEL_SHADER_RESOURCE | state::PIXEL_SHADER_RESOURCE,
            ),
            draw(),
        ],
    );
    let (enc, r, _) = run_with(&reg, &cmds, BarrierMode::Exact, &mut NoHooks);
    let t = enc.trace();
    assert_eq!(
        t.iter().filter(|c| c.starts_with("render")).count(),
        1,
        "{t:?}"
    );
    assert!(!t.iter().any(|c| c.starts_with("ebar")), "{t:?}");
    let stats = r.expect("encoded").stats;
    assert_eq!((stats.bar_elided, stats.d3d_barriers), (1, 0));
    let (enc, _, _) = run_with(&reg, &cmds, BarrierMode::Full, &mut NoHooks);
    let t = enc.trace();
    assert_eq!(
        t.iter().filter(|c| c.starts_with("render")).count(),
        2,
        "{t:?}"
    );
    // a read → write transition is kept (write after read)
    let cmds = with(
        gfx_setup(),
        [
            targets(RTV, 0),
            draw(),
            transition(RT_B, state::PIXEL_SHADER_RESOURCE, state::RENDER_TARGET),
            draw(),
        ],
    );
    let (_, r, _) = run_with(&reg, &cmds, BarrierMode::Exact, &mut NoHooks);
    let stats = r.expect("encoded").stats;
    assert_eq!((stats.bar_elided, stats.d3d_barriers), (0, 1));
}

#[test]
fn compute_barriers_and_copies() {
    // A UAV barrier between dispatches: one encoder barrier in the same encoder.
    let t = trace(&with(
        compute_setup(),
        [dispatch(), uav_barrier(BUF), uav_barrier(BUF2), dispatch()],
    ));
    assert_eq!(
        t,
        [
            "begin",
            "residency",
            "compute",
            "qbar",
            "cpso3",
            "root",
            "heaps",
            "dispatch",
            "ebar(DB->DB)",
            "dispatch",
            "end",
            "endbuf"
        ]
    );
    // Dispatches with no barrier between them get none (D3D12 orders nothing there).
    let t = trace(&with(compute_setup(), [dispatch(), dispatch()]));
    assert!(!t.iter().any(|c| c.starts_with("ebar")));
    // Copies to the same destination are ordered (H1); to different ones not.
    let copy = |dst, src, off| Cmd12::CopyBuffer {
        dst,
        dst_offset: off,
        src,
        src_offset: 0,
        size: 64,
    };
    let t = trace(&[
        copy(BUF, BUF2, 0),
        copy(BUF2, BUF, 512),
        copy(BUF, BUF2, 128),
    ]);
    assert_eq!(
        t,
        [
            "begin",
            "residency",
            "compute",
            "qbar",
            "copy b21->b20",
            "copy b20->b21",
            "ebar(B->B)",
            "copy b21->b20",
            "end",
            "endbuf"
        ]
    );
}

#[test]
fn encoder_switches_each_get_a_queue_barrier() {
    let cmds = with(
        with(gfx_setup(), compute_setup()),
        [
            targets(RTV, 0),
            draw(),
            dispatch(),
            Cmd12::CopyBuffer {
                dst: BUF,
                dst_offset: 0,
                src: BUF2,
                src_offset: 0,
                size: 4,
            },
            draw(),
        ],
    );
    let t = trace(&cmds);
    assert_eq!(t.iter().filter(|c| *c == "qbar").count(), 3, "{t:?}");
    assert_eq!(
        t.iter()
            .filter(|c| c.starts_with("render") || *c == "compute")
            .count(),
        3,
        "the copy shares the dispatch's encoder"
    );
    assert_eq!(
        t.iter().filter(|c| *c == "pso2").count(),
        2,
        "a new render encoder gets its state again"
    );
    assert_eq!(
        t.iter().filter(|c| *c == "root").count(),
        2,
        "one record per bind point; the table keeps it across encoders"
    );
}

#[test]
fn root_records() {
    let reg = reg();
    let cmds = with(
        gfx_setup(),
        [
            targets(RTV, 0),
            Cmd12::SetHeaps {
                res: HEAP,
                smp: SMP,
            },
            Cmd12::RootConsts {
                bind: Bind::Graphics,
                param: 0,
                first: 0,
                values: List::Slice(&[7, 8]),
            },
            Cmd12::RootView {
                bind: Bind::Graphics,
                param: 1,
                va: 0x5_0000_0040,
            },
            Cmd12::RootTable {
                bind: Bind::Graphics,
                param: 2,
                heap: HEAP,
                index: 99,
            },
            draw(),
            draw(),
            Cmd12::RootConsts {
                bind: Bind::Graphics,
                param: 0,
                first: 1,
                values: List::Slice(&[9]),
            },
            draw(),
            Cmd12::RootView {
                bind: Bind::Graphics,
                param: 1,
                va: 0x9_0000_0000,
            },
            draw(),
        ],
    );
    let (enc, r, pages) = run_with(&reg, &cmds, BarrierMode::Full, &mut NoHooks);
    let stats = r.unwrap().stats;
    let roots: Vec<u64> = enc
        .calls
        .iter()
        .filter_map(|c| {
            if let Call::SetAddress(0, a) = c {
                Some(*a)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(roots.len(), 3, "written only when dirty");
    assert_eq!(stats.root_records, 3);
    let rec = |a: u64| pages.pages.read(a, 24).to_vec();
    let r0 = rec(roots[0]);
    assert_eq!(&r0[0..8], &[7, 0, 0, 0, 8, 0, 0, 0]);
    assert_eq!(
        &r0[8..16],
        &(0x1000_0040u64).to_le_bytes(),
        "root VA → Metal address"
    );
    assert_eq!(&r0[16..24], &99u64.to_le_bytes());
    let r1 = rec(roots[1]);
    assert_eq!(
        &r1[0..8],
        &[7, 0, 0, 0, 9, 0, 0, 0],
        "previous record copied, then patched"
    );
    assert_eq!(&r1[16..24], &99u64.to_le_bytes());
    let r2 = rec(roots[2]);
    assert_eq!(
        &r2[8..16],
        &DUMMY.to_le_bytes(),
        "an unmapped root VA binds the zeroed dummy (L4)"
    );
    assert_eq!(stats.unmapped_va, 1);
}

#[test]
fn heaps_record_bound_once_per_kind() {
    let reg = reg();
    let cmds = with(
        with(gfx_setup(), compute_setup()),
        [
            Cmd12::SetHeaps {
                res: HEAP,
                smp: SMP,
            },
            targets(RTV, 0),
            draw(),
            draw(),
            dispatch(),
            draw(),
            dispatch(),
        ],
    );
    let (enc, r, pages) = run_with(&reg, &cmds, BarrierMode::Full, &mut NoHooks);
    let heaps: Vec<u64> = enc
        .calls
        .iter()
        .filter_map(|c| {
            if let Call::SetAddress(1, a) = c {
                Some(*a)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(
        heaps.len(),
        2,
        "render and compute tables each bind it once"
    );
    assert_eq!(heaps[0], heaps[1], "one record per heap pair");
    let rec = pages.pages.read(heaps[0], 24);
    assert_eq!(&rec[0..8], &0x3000_0000u64.to_le_bytes());
    assert_eq!(&rec[8..16], &0x3100_0000u64.to_le_bytes());
    assert_eq!(&rec[16..20], &1000u32.to_le_bytes());
    assert_eq!(r.unwrap().stats.heaps_binds, 2);
}

#[test]
fn vertex_and_index_buffers() {
    let cmds = with(
        gfx_setup(),
        [
            targets(RTV, 0),
            Cmd12::VertexBuffers {
                first: 1,
                views: List::Slice(&[
                    VbView {
                        va: 0x5_0000_0100,
                        size: 256,
                        stride: 12,
                    },
                    VbView {
                        va: 0,
                        size: 0,
                        stride: 0,
                    },
                ]),
            },
            Cmd12::IndexBuffer {
                va: 0x5_0001_0000,
                size: 600,
                format: 57,
            },
            Cmd12::DrawIndexed {
                indices: 6,
                instances: 2,
                first_index: 10,
                base_vertex: -1,
                first_instance: 3,
            },
            targets(RTV_B, 0),
            Cmd12::DrawIndexed {
                indices: 6,
                instances: 1,
                first_index: 400,
                base_vertex: 0,
                first_instance: 0,
            },
        ],
    );
    let (enc, _) = run(&cmds);
    let vbs: Vec<&Call> = enc
        .calls
        .iter()
        .filter(|c| matches!(c, Call::SetVb(..)))
        .collect();
    assert_eq!(
        vbs,
        [&Call::SetVb(3, 0x1000_0100, 12), &Call::SetVb(4, DUMMY, 0)],
        "input slot n at buffer(2 + n) (bindidx); bound once; a null view reads the dummy"
    );
    let draws: Vec<&Call> = enc
        .calls
        .iter()
        .filter(|c| matches!(c, Call::DrawIndexed { .. }))
        .collect();
    assert_eq!(
        draws,
        [&Call::DrawIndexed {
            prim: Prim::Triangle,
            ty: IndexType::U16,
            addr: 0x2000_0000 + 20,
            len: 580,
            count: 6,
            instances: 2,
            base_vertex: -1,
            base_instance: 3
        }],
        "the second draw starts past the index buffer and is skipped"
    );
}

#[test]
fn mesh_and_tessellation() {
    let t = run(&with(
        gfx_setup(),
        [
            Cmd12::SetPso { pso: MESH },
            targets(RTV, 0),
            Cmd12::DispatchMesh { x: 2, y: 1, z: 1 },
        ],
    ))
    .0;
    assert!(
        t.calls
            .contains(&Call::DrawMesh([2, 1, 1], [32, 1, 1], [64, 1, 1]))
    );
    let reg = reg();
    let (_, r, _) = run_with(
        &reg,
        &with(
            gfx_setup(),
            [Cmd12::SetPso { pso: TESS }, targets(RTV, 0), draw()],
        ),
        BarrierMode::Full,
        &mut NoHooks,
    );
    assert_eq!(r.err(), Some(ListFail::Fallback(Cause::Tessellation)));
}

#[test]
fn indirect_draws_stay_inside_their_buffer() {
    // BUF2 is 0x10000 bytes; args at 0xffc0 leave room for two 16-byte args at stride 32.
    let (enc, out) = run(&with(
        gfx_setup(),
        [
            targets(RTV, 0),
            Cmd12::ExecuteIndirect {
                stride: 32,
                max: 5,
                args: BUF2,
                args_offset: 0xffc0,
                count: 0,
                count_offset: 0,
                sig: sig1(indirect_arg::DRAW),
            },
        ],
    ));
    let ind: Vec<&Call> = enc
        .calls
        .iter()
        .filter(|c| matches!(c, Call::DrawIndirect(..)))
        .collect();
    assert_eq!(
        ind,
        [
            &Call::DrawIndirect(Prim::Triangle, 0x2000_ffc0),
            &Call::DrawIndirect(Prim::Triangle, 0x2000_ffe0)
        ]
    );
    assert_eq!(out.stats.indirect, 2);
    let reg = reg();
    let (_, r, _) = run_with(
        &reg,
        &[Cmd12::ExecuteIndirect {
            stride: 32,
            max: 1,
            args: BUF,
            args_offset: 0,
            count: BUF2,
            count_offset: 8,
            sig: sig1(indirect_arg::DRAW),
        }],
        BarrierMode::Full,
        &mut NoHooks,
    );
    assert_eq!(r.err(), Some(ListFail::Fallback(Cause::IndirectCount)));
}

#[test]
fn texture_copies_and_resolve() {
    let (enc, _) = run(&[
        Cmd12::CopyTexture {
            dst: loc_sub(RT_B, 0),
            at: [0; 3],
            src: loc_sub(RT, 0),
            src_box: Some([0, 0, 0, 16, 16, 1]),
        },
        Cmd12::CopyTexture {
            dst: TexLoc {
                kind: 1,
                subresource: 0,
                resource: BUF,
                offset: 256,
                format: 28,
                width: 16,
                height: 8,
                depth: 1,
                row_pitch: 256,
            },
            at: [0; 3],
            src: loc_sub(TEX, 1),
            src_box: None,
        },
        Cmd12::CopyResource { dst: TEX, src: TEX },
        Cmd12::Resolve {
            dst: RT,
            dst_sub: 0,
            src: MSAA,
            src_sub: 0,
            format: 28,
        },
    ]);
    let t = enc.trace();
    assert_eq!(
        t,
        [
            "begin",
            "residency",
            "compute",
            "qbar",
            "copy t10->t15",
            "copy t62->b20",
            "copy t62->t62",
            "ebar(B->B)",
            "copy t62->t62",
            "ebar(B->B)",
            "copy t62->t62",
            "end",
            "render[c0:t61 load]",
            "qbar",
            "end",
            "endbuf"
        ]
    );
    let p = passes(&enc.calls);
    assert_eq!(
        (p[0].colors[0].store, p[0].colors[0].resolve),
        (StoreAction::StoreAndResolve, Some((RT, 0, 0)))
    );
    assert!(enc.calls.contains(&Call::CopyTexToBuf {
        src: (TEX, 1, 0),
        origin: [0; 3],
        size: [16, 8, 1],
        dst: BUF,
        layout: super::enc::BufImage {
            offset: 256,
            row_pitch: 256,
            image_pitch: 2048
        }
    }));
    let reg = reg();
    let bad = Cmd12::CopyTexture {
        dst: loc_sub(RT_B, 0),
        at: [60, 0, 0],
        src: loc_sub(RT, 0),
        src_box: Some([0, 0, 0, 16, 16, 1]),
    };
    assert_eq!(
        run_with(&reg, &[bad], BarrierMode::Full, &mut NoHooks)
            .1
            .err(),
        Some(ListFail::Malformed("texture copy out of range"))
    );
}

#[test]
fn clear_uav() {
    let (enc, _) = run(&[Cmd12::ClearUav {
        view: UAV,
        values: [0xffff_ffff; 4],
        uint: true,
        rects: List::Slice(&[]),
    }]);
    assert!(enc.calls.contains(&Call::Fill {
        buf: BUF,
        off: 256,
        len: 1024,
        value: 0xff
    }));
    let reg = reg();
    let (_, r, _) = run_with(
        &reg,
        &[Cmd12::ClearUav {
            view: UAV,
            values: [5, 0, 0, 0],
            uint: true,
            rects: List::Slice(&[]),
        }],
        BarrierMode::Full,
        &mut NoHooks,
    );
    assert_eq!(r.err(), Some(ListFail::Fallback(Cause::ClearUavKernel)));
    let (_, r, _) = run_with(
        &reg,
        &[Cmd12::ClearUav {
            view: UAV,
            values: [0; 4],
            uint: true,
            rects: List::Slice(&[Rect {
                left: 0,
                top: 0,
                right: 4,
                bottom: 1,
            }]),
        }],
        BarrierMode::Full,
        &mut NoHooks,
    );
    assert_eq!(r.err(), Some(ListFail::Fallback(Cause::ClearRects)));
}

#[test]
fn api_render_pass() {
    // S2's form of BeginRenderPass(RTV: clear, end discard; DSV: depth clear, stencil discard):
    // the flags, then the targets, the clears, the begin DISCARD of the stencil plane (subresource
    // 1 of a one-mip depth-stencil texture), the draws, the end DISCARD, EndPass.
    let pass = [
        Cmd12::BeginPass { flags: 0 },
        targets(RTV, DSV),
        Cmd12::ClearRtv {
            view: RTV,
            color: [0.0, 1.0, 0.0, 1.0],
            rects: List::Slice(&[]),
        },
        Cmd12::ClearDsv {
            view: DSV,
            flags: clear_flags::DEPTH,
            depth: 1.0,
            stencil: 0,
            rects: List::Slice(&[]),
        },
        Cmd12::DiscardResource {
            resource: DS,
            first: 1,
            count: 1,
        },
        draw(),
        Cmd12::DiscardView { view: RTV },
        Cmd12::EndPass,
    ];
    let (enc, _) = run(&with(gfx_setup(), pass));
    assert_eq!(passes(&enc.calls).len(), 1, "{:?}", enc.trace());
    let p = &passes(&enc.calls)[0];
    assert_eq!(p.colors[0].load, LoadAction::Clear);
    assert_eq!(p.depth.as_ref().unwrap().load, LoadAction::Clear);
    assert_eq!(p.stencil.as_ref().unwrap().load, LoadAction::DontCare);
    assert!(
        enc.calls
            .contains(&Call::Store(Attachment::Color(0), StoreAction::DontCare))
    );
    assert!(
        enc.calls
            .contains(&Call::Store(Attachment::Depth, StoreAction::Store))
    );
    let reg = reg();
    for flags in [pass_flags::SUSPENDING, pass_flags::RESUMING] {
        let (enc, r, _) = run_with(
            &reg,
            &[Cmd12::BeginPass { flags }],
            BarrierMode::Full,
            &mut NoHooks,
        );
        assert_eq!(
            r.err(),
            Some(ListFail::Fallback(Cause::SuspendResume)),
            "M5"
        );
        assert!(
            enc.calls.is_empty(),
            "the scan refuses before anything is encoded"
        );
    }
}

#[test]
fn missing_ids_make_the_list_invalid() {
    let reg = reg();
    for (cmds, id) in [
        (vec![Cmd12::SetPso { pso: 999 }], 999),
        (with(gfx_setup(), [targets(998, 0), draw()]), 998),
        (
            vec![Cmd12::CopyBuffer {
                dst: BUF,
                dst_offset: 0,
                src: 997,
                src_offset: 0,
                size: 4,
            }],
            997,
        ),
        (
            vec![Cmd12::SetRootSig {
                bind: Bind::Graphics,
                sig: BUF,
            }],
            BUF,
        ), // wrong kind
        (
            with(
                compute_setup(),
                [dispatch(), Cmd12::SetHeaps { res: 996, smp: 0 }],
            ),
            996,
        ),
    ] {
        let (enc, r, _) = run_with(&reg, &cmds, BarrierMode::Full, &mut NoHooks);
        assert_eq!(r.err(), Some(ListFail::Missing(id)));
        assert_eq!(
            enc.calls.last(),
            Some(&Call::EndBuffer),
            "the buffer is ended, not left open"
        );
    }
}

#[test]
fn fallback_causes() {
    let reg = reg();
    let cases = [
        (
            Cmd12::EndQuery {
                heap: BUF,
                kind: 3,
                index: 0,
            },
            Cause::Query,
        ),
        (
            Cmd12::Predicate {
                buffer: BUF,
                offset: 0,
                op: 0,
            },
            Cause::Predication,
        ),
        (
            Cmd12::Barriers12(List::Slice(&[Barrier12 {
                kind: cmd12::barrier12::GLOBAL,
                sync_before: 0,
                sync_after: 0,
                access_before: 0,
                access_after: 0,
                layout_before: 0,
                layout_after: 0,
                resource: 0,
                subresources: [0; 6],
                flags: 0,
                offset: 0,
                size: 0,
            }])),
            Cause::EnhancedBarrier,
        ),
        (Cmd12::Topology(33), Cause::Topology),
        (
            Cmd12::Resolve {
                dst: RT,
                dst_sub: 0,
                src: DS,
                src_sub: 0,
                format: 0,
            },
            Cause::DepthResolve,
        ),
        (
            Cmd12::VertexBuffers {
                first: 30,
                views: List::Slice(&[VbView {
                    va: 0,
                    size: 0,
                    stride: 0,
                }]),
            },
            Cause::VbSlot,
        ),
    ];
    for (c, cause) in cases {
        let cmds = with(gfx_setup(), [c, targets(RTV, 0), draw()]);
        assert_eq!(
            run_with(&reg, &cmds, BarrierMode::Full, &mut NoHooks)
                .1
                .err(),
            Some(ListFail::Fallback(cause))
        );
    }
    reg.insert(
        SMP,
        Obj12::Heap(Heap12 {
            addr: 0,
            count: 4096,
            version: 2,
            mirrored: false,
        }),
    );
    let cmds = [Cmd12::SetHeaps {
        res: HEAP,
        smp: SMP,
    }];
    assert_eq!(
        run_with(&reg, &cmds, BarrierMode::Full, &mut NoHooks)
            .1
            .err(),
        Some(ListFail::Fallback(Cause::UnmirroredHeap)),
        "L6"
    );
}

#[test]
fn refused_encoder_and_out_of_pages() {
    let reg = reg();
    let mut enc = MockEnc12::on(&reg, PAGES);
    enc.refuse_render = true;
    let mut pages = RecordPages::new(VecPages::new(PAGES));
    let r = encode_list(
        &reg,
        &mut with(gfx_setup(), [targets(RTV, 0), draw()])[..],
        &mut enc,
        &mut pages,
        &mut NoHooks,
        BarrierMode::Full,
    );
    assert_eq!(r.err(), Some(ListFail::Metal("render encoder")));
    let mut enc = MockEnc12::on(&reg, PAGES);
    let mut vp = VecPages::new(PAGES);
    vp.max_pages = Some(0);
    let mut pages = RecordPages::new(vp);
    let r = encode_list(
        &reg,
        &mut with(gfx_setup(), [targets(RTV, 0), draw()])[..],
        &mut enc,
        &mut pages,
        &mut NoHooks,
        BarrierMode::Full,
    );
    assert_eq!(r.err(), Some(ListFail::Metal("data pages")));
    assert_eq!(enc.trace().last().map(String::as_str), Some("endbuf"));
}

#[test]
fn keepalive_is_deduplicated() {
    let (_, out) = run(&with(
        gfx_setup(),
        [
            targets(RTV, 0),
            Cmd12::RootView {
                bind: Bind::Graphics,
                param: 1,
                va: 0x5_0000_0000,
            },
            draw(),
            Cmd12::RootView {
                bind: Bind::Graphics,
                param: 1,
                va: 0x5_0000_0010,
            },
            draw(),
            Cmd12::CopyBuffer {
                dst: BUF,
                dst_offset: 0,
                src: BUF2,
                src_offset: 0,
                size: 4,
            },
        ],
    ));
    let mut ptrs: Vec<usize> = out.keep.iter().map(|o| Arc::as_ptr(o) as usize).collect();
    let n = ptrs.len();
    ptrs.sort_unstable();
    ptrs.dedup();
    assert_eq!(ptrs.len(), n, "each object kept once");
    // SIG, PSO, RTV, BUF (by VA and by id: one entry), BUF2.
    assert_eq!(n, 5);
}

#[derive(Default)]
struct Budget {
    work: u64,
    split_after: u64,
}

impl Hooks12 for Budget {
    fn note_work(&mut self, cost: u64) {
        self.work += cost;
    }
    fn split_due(&mut self) -> bool {
        if self.work >= self.split_after {
            self.work = 0;
            return true;
        }
        false
    }
}

#[test]
fn budget_splits_only_between_encoders() {
    let reg = reg();
    let mut hooks = Budget {
        work: 0,
        split_after: 2,
    };
    let cmds = with(
        gfx_setup(),
        [
            targets(RTV, 0),
            draw(),
            draw(),
            draw(),
            targets(RTV_B, 0),
            draw(),
        ],
    );
    let (enc, r, _) = run_with(&reg, &cmds, BarrierMode::Full, &mut hooks);
    let out = r.unwrap();
    assert_eq!((out.buffers, out.stats.splits), (2, 1));
    let t = enc.trace();
    let split = t.iter().position(|c| c == "endbuf").unwrap();
    assert_eq!(
        &t[split - 1..split + 3],
        ["end", "endbuf", "begin", "residency"],
        "M5: no split inside a pass"
    );
    assert_eq!(
        t.iter().filter(|c| *c == "draw").count(),
        4,
        "three draws stayed in the first pass"
    );
}

#[test]
fn traces_are_deterministic() {
    // The precursor of S3b's WORKERS=0 vs N trace equality: same input, same calls.
    let cmds = with(
        with(gfx_setup(), compute_setup()),
        [
            Cmd12::SetHeaps {
                res: HEAP,
                smp: SMP,
            },
            targets(RTV, DSV),
            draw(),
            uav_barrier(0),
            dispatch(),
            draw(),
        ],
    );
    assert_eq!(trace(&cmds), trace(&cmds));
}

#[test]
fn stats_merge() {
    let a = Stats12 {
        lists: 1,
        draws: 3,
        queue_barriers: 2,
        ..Default::default()
    };
    let mut b = Stats12 {
        lists: 2,
        draws: 1,
        splits: 1,
        ..Default::default()
    };
    b.merge(&a);
    assert_eq!(
        b,
        Stats12 {
            lists: 3,
            draws: 4,
            queue_barriers: 2,
            splits: 1,
            ..Default::default()
        }
    );
}

#[test]
fn reg12_deferred_removal_and_switch() {
    let r = reg();
    assert!(r.get(777).is_none());
    r.remove(BUF2, 5);
    assert!(
        r.get(BUF2).is_some(),
        "still visible to lists queued before the Destroy (M2)"
    );
    assert_eq!(r.reap(4), 0);
    assert_eq!(r.reap(5), 1);
    assert!(r.get(BUF2).is_none());
    assert!(
        r.resolve_va(0x5_0001_0000).is_none(),
        "its VA placement went with it"
    );
    // An id re-created before the reap keeps the new entry.
    r.remove(TEX, 6);
    r.insert(TEX, buf(TEX, 0x4000_0000, 16));
    assert_eq!(r.reap(10), 0);
    assert!(matches!(*r.get(TEX).unwrap(), Obj12::Buffer(_)));
    // H4: a BufferMemory switch moves the VA to the new storage.
    let (_, a) = r.resolve_va(0x5_0000_0010).unwrap();
    assert_eq!(a, 0x1000_0010);
    assert!(r.switch_buffer(
        BUF,
        Buf12 {
            buf: M(BUF),
            addr: 0x6000_0000,
            len: 0x10000,
        },
    ));
    let (_, a) = r.resolve_va(0x5_0000_0010).unwrap();
    assert_eq!(a, 0x6000_0010);
    assert!(!r.map_va(SIG, 0x9000, 16, 0), "only buffers have VAs");
    assert_eq!(r.va_len(), 1);
}

#[test]
fn reg12_concurrent_readers() {
    let r = reg();
    std::thread::scope(|s| {
        for t in 0..4u32 {
            let r = &r;
            s.spawn(move || {
                for i in 0..2000u32 {
                    assert!(r.get(PSO).is_some());
                    if t == 0 {
                        r.insert(1000 + i, buf(1000 + i, 0, 16));
                    } else {
                        let _ = r.get(1000 + i);
                        let _ = r.resolve_va(0x5_0000_0000 + u64::from(i));
                    }
                }
            });
        }
    });
    assert!(r.get(2999).is_some());
}

/// One bump can log more rows than the change log keeps (a heap's map_va
/// over many placed buffers); a version whose first rows were trimmed voids older encodes.
#[test]
fn reg12_a_bump_longer_than_the_change_log_voids_older_encodes() {
    let r = reg();
    let n = 1100u32;
    for i in 0..n {
        let id = 5000 + i;
        r.insert(id, buf(id, 0x10_0000 + u64::from(i) * 0x100, 0x100));
        assert!(r.map_va(id, 0x100_0000 + u64::from(i) * 0x100, 0x100, 0));
    }
    let first = r.get(5000).unwrap();
    let last = r.get(5000 + n - 1).unwrap();
    let since = r.version();
    r.insert(9000, buf(9000, 0x80_0000, u64::from(n) * 0x100));
    assert!(r.map_va(9000, 0x100_0000, u64::from(n) * 0x100, 0));
    assert!(
        r.changed_since(since, std::slice::from_ref(&first), false),
        "the trimmed row of a later version"
    );
    assert!(r.changed_since(since, &[last], false));
    let now = r.version();
    assert!(!r.changed_since(now, std::slice::from_ref(&first), false));
    r.insert(9001, buf(9001, 0x90_0000, 0x100));
    assert!(r.map_va(9001, 0x200_0000, 0x100, 0));
    assert!(
        !r.changed_since(now, &[first], false),
        "rows after a complete version still decide"
    );
}

/// An unmap logs the target of the placement it removed, which after
/// a re-create of the id is the earlier incarnation, not the id's current entry.
#[test]
fn reg12_unmap_names_the_placement_it_removed() {
    let r = reg();
    r.insert(7000, buf(7000, 0x10_0000, 0x1000));
    assert!(r.map_va(7000, 0x300_0000, 0x1000, 0));
    let (old, _) = r.resolve_va(0x300_0010).unwrap();
    r.insert(7000, buf(7000, 0x20_0000, 0x1000));
    let new = r.get(7000).unwrap();
    assert!(Arc::ptr_eq(&r.resolve_va(0x300_0010).unwrap().0, &old));
    let since = r.version();
    assert!(r.unmap_va(7000));
    assert!(
        r.changed_since(since, &[old], false),
        "the removed placement's target"
    );
    assert!(!r.changed_since(since, &[new], false));
    let v = r.version();
    assert!(!r.unmap_va(7000), "nothing placed");
    assert_eq!(r.version(), v, "nothing changed, no bump");
}

/// A partial DiscardResource keeps the texture it read (its mips and
/// layers decide the encode), so a re-created texture voids an encode made ahead.
#[test]
fn a_discard_keeps_the_texture_it_read() {
    let reg = reg();
    let tex = reg.get(TEX).unwrap();
    let held = |cmds: &[Cmd12]| {
        let (_, r, _) = run_with(&reg, cmds, BarrierMode::Full, &mut NoHooks);
        r.unwrap().keep.iter().any(|k| Arc::ptr_eq(k, &tex))
    };
    assert!(!held(&gfx_setup()));
    assert!(held(&with(
        gfx_setup(),
        [Cmd12::DiscardResource {
            resource: TEX,
            first: 1,
            count: 1,
        }],
    )));
}

/// The ends walk holds the views it resolved.
#[test]
fn the_ends_walk_holds_the_views_it_read() {
    let reg = reg();
    let cmds = with(
        gfx_setup(),
        [
            Cmd12::BeginPass {
                flags: pass_flags::SUSPENDING,
            },
            targets(RTV, DSV),
            draw(),
            Cmd12::EndPass,
        ],
    );
    let mut held = Vec::new();
    let e = super::list::suspend::ends_held(&reg, &mut cmds.to_vec()[..], &mut held);
    assert!(e.own_link().is_ok_and(|l| l.suspends), "{e:?}");
    for v in [RTV, DSV] {
        let o = reg.get(v).unwrap();
        assert!(held.iter().any(|h| Arc::ptr_eq(h, &o)), "view {v}");
    }
    assert_eq!(held.len(), 2);
}

#[test]
fn aliasing_barrier_makes_the_next_barrier_alias_visible() {
    let alias = Cmd12::Barriers(List::Slice(&[Barrier {
        kind: cmd12::barrier::ALIASING,
        flags: 0,
        resource: BUF,
        after_resource: BUF2,
        subresource: 0,
        before: 0,
        after: 0,
    }]));
    let t = trace(&with(
        with(gfx_setup(), compute_setup()),
        [targets(RTV, 0), draw(), alias, draw()],
    ));
    assert_eq!(t.iter().filter(|c| *c == "qbar+alias").count(), 1, "{t:?}");
    let t = trace(&with(
        compute_setup(),
        [dispatch(), alias, dispatch(), uav_barrier(BUF), dispatch()],
    ));
    assert_eq!(
        t.iter()
            .filter(|c| c.starts_with("ebar"))
            .cloned()
            .collect::<Vec<_>>(),
        ["ebar(DB->DB)+alias", "ebar(DB->DB)"]
    );
}

#[test]
fn app_controlled_sizes_do_not_overflow() {
    // Huge groups (cost saturates), a huge viewport (pass size clamps), wild scissor rects.
    let reg = reg();
    let mut hooks = Budget {
        work: 0,
        split_after: u64::MAX,
    };
    let cmds = with(
        with(
            compute_setup(),
            [Cmd12::Dispatch {
                x: u32::MAX,
                y: u32::MAX,
                z: u32::MAX,
            }],
        ),
        [
            Cmd12::SetRootSig {
                bind: Bind::Graphics,
                sig: SIG,
            },
            Cmd12::SetPso { pso: PSO },
            Cmd12::Topology(4),
            Cmd12::Viewports(List::Slice(
                &[Viewport {
                    x: 0.0,
                    y: 0.0,
                    width: 1e30,
                    height: f32::NAN,
                    min_depth: 0.0,
                    max_depth: 1.0,
                }; 40],
            )),
            Cmd12::Scissors(List::Slice(&[Rect {
                left: i32::MIN,
                top: i32::MAX,
                right: i32::MIN,
                bottom: i32::MAX,
            }])),
            Cmd12::Targets {
                rtvs: List::Slice(&[]),
                dsv: 0,
                flags: 0,
            },
            draw(),
        ],
    );
    let (enc, r, _) = run_with(&reg, &cmds, BarrierMode::Full, &mut hooks);
    assert_eq!(
        r.unwrap().stats.skipped,
        1,
        "a dispatch past 65535 groups per dimension is skipped"
    );
    assert!(!enc.calls.iter().any(|c| matches!(c, Call::Dispatch(..))));
    let p = &passes(&enc.calls)[0];
    assert_eq!((p.width, p.height), (crate::MAX_TEXTURE_DIM, 1));
    let vps = enc.calls.iter().find_map(|c| {
        if let Call::Viewports(v) = c {
            Some(v.len())
        } else {
            None
        }
    });
    assert_eq!(vps, Some(16));
    assert_eq!(
        clip(
            Rect {
                left: -5,
                top: 3,
                right: 1 << 30,
                bottom: 2
            },
            u32::MAX,
            10
        ),
        super::enc::Scissor {
            x: 0,
            y: 3,
            w: 1 << 30,
            h: 0
        }
    );
}

// ---- review fixes (adversarial pass) ----

const ARR: u32 = 70;
const ARRV0: u32 = 71;
const ARRV1: u32 = 72;
const SMALL_DS: u32 = 73;
const SMALL_DSV: u32 = 74;
const BC: u32 = 75;
const BIG: u32 = 76;
const SIG2: u32 = 78;
const SIG_OTHER: u32 = 79;

fn reg2() -> Reg12<MockB> {
    let r = reg();
    r.insert(
        ARR,
        Obj12::Texture(Tex12 {
            layers: 2,
            ..tex_of(tex(ARR, 64, 32, 1, 1, false))
        }),
    );
    for (id, slice) in [(ARRV0, 0), (ARRV1, 1)] {
        r.insert(
            id,
            Obj12::View(View12 {
                resource: ARR,
                target: ViewTarget::Texture {
                    tex: M(ARR),
                    level: 0,
                    slice,
                    slices: 1,
                    width: 64,
                    height: 32,
                    samples: 1,
                    is_depth: false,
                    has_stencil: false,
                },
            }),
        );
    }
    r.insert(SMALL_DS, tex(SMALL_DS, 32, 16, 1, 1, true));
    r.insert(
        SMALL_DSV,
        Obj12::View(View12 {
            resource: SMALL_DS,
            target: ViewTarget::Texture {
                tex: M(SMALL_DS),
                level: 0,
                slice: 0,
                slices: 1,
                width: 32,
                height: 16,
                samples: 1,
                is_depth: true,
                has_stencil: true,
            },
        }),
    );
    // A BC1 texture: 4x4 blocks of 8 bytes, 16x16 with 5 mips.
    r.insert(
        BC,
        Obj12::Texture(Tex12 {
            block_w: 4,
            block_h: 4,
            block_bytes: 8,
            ..tex_of(tex(BC, 16, 16, 5, 1, false))
        }),
    );
    r.insert(BIG, buf(BIG, 0x4000_0000, 1 << 30));
    assert!(r.map_va(BIG, 0x8_0000_0000, 1 << 30, 0));
    let layout = |len| RootSig12 {
        len,
        params: vec![
            RootSlot::Consts { offset: 0, num: 2 },
            RootSlot::View { offset: 8 },
            RootSlot::Table { offset: 16 },
        ],
    };
    r.insert(SIG2, Obj12::RootSig(layout(24)));
    r.insert(
        SIG_OTHER,
        Obj12::RootSig(RootSig12 {
            len: 8,
            params: vec![RootSlot::Table { offset: 0 }],
        }),
    );
    r
}

fn tex_of(o: Obj12<MockB>) -> Tex12<MockB> {
    match o {
        Obj12::Texture(t) => t,
        _ => panic!("not a texture"),
    }
}

/// An API render pass on one RTV in S2's form; `discard`: its beginning access is DISCARD
/// (otherwise PRESERVE), sent as a `DiscardView` after the targets.
fn api_pass(view: u32, discard: bool) -> Vec<Cmd12<'static>> {
    let mut v = vec![Cmd12::BeginPass { flags: 0 }, targets(view, 0)];
    if discard {
        v.push(Cmd12::DiscardView { view });
    }
    v.extend([draw(), Cmd12::EndPass]);
    v
}

/// An API render pass's start on DSV alone in S2's form: a DISCARD beginning access of the
/// depth or stencil plane is a `DiscardResource` of that plane's subresource (0 depth, 1 stencil
/// for DS's one mip and slice).
fn api_ds_pass(depth_discard: bool, stencil_discard: bool) -> Vec<Cmd12<'static>> {
    let mut v = vec![
        Cmd12::BeginPass { flags: 0 },
        Cmd12::Targets {
            rtvs: List::Slice(&[]),
            dsv: DSV,
            flags: 0,
        },
    ];
    for (plane, on) in [(0, depth_discard), (1, stencil_discard)] {
        if on {
            v.push(Cmd12::DiscardResource {
                resource: DS,
                first: plane,
                count: 1,
            });
        }
    }
    v
}

#[test]
fn discards_are_per_subresource_and_plane() {
    let reg = reg2();
    // Slice 1 discarded: slice 0 keeps loading.
    let cmds = with(
        with(
            with(gfx_setup(), api_pass(ARRV0, false)),
            api_pass(ARRV1, true),
        ),
        api_pass(ARRV0, false),
    );
    let (enc, r, _) = run_with(&reg, &cmds, BarrierMode::Full, &mut NoHooks);
    r.unwrap();
    let loads: Vec<LoadAction> = passes(&enc.calls)
        .iter()
        .map(|p| p.colors[0].load)
        .collect();
    assert_eq!(
        loads,
        [LoadAction::Load, LoadAction::DontCare, LoadAction::Load]
    );
    // Depth preserved, stencil discarded.
    let (enc, r, _) = run_with(
        &reg,
        &with(
            with(gfx_setup(), api_ds_pass(false, true)),
            [draw(), Cmd12::EndPass],
        ),
        BarrierMode::Full,
        &mut NoHooks,
    );
    r.unwrap();
    let p = &passes(&enc.calls)[0];
    assert_eq!(
        (
            p.depth.as_ref().unwrap().load,
            p.stencil.as_ref().unwrap().load
        ),
        (LoadAction::Load, LoadAction::DontCare)
    );
    // A stencil clear survives a depth-only discard.
    let cmds = with(
        with(
            with(
                gfx_setup(),
                [Cmd12::ClearDsv {
                    view: DSV,
                    flags: clear_flags::STENCIL,
                    depth: 0.0,
                    stencil: 3,
                    rects: List::Slice(&[]),
                }],
            ),
            api_ds_pass(true, false),
        ),
        [draw(), Cmd12::EndPass],
    );
    let (enc, r, _) = run_with(&reg, &cmds, BarrierMode::Full, &mut NoHooks);
    r.unwrap();
    let p = &passes(&enc.calls)[0];
    assert_eq!(
        (
            p.depth.as_ref().unwrap().load,
            p.stencil.as_ref().unwrap().load
        ),
        (LoadAction::DontCare, LoadAction::Clear)
    );
    // DiscardResource still covers every subresource.
    let cmds = with(
        gfx_setup(),
        [
            Cmd12::DiscardResource {
                resource: ARR,
                first: 0,
                count: ALL,
            },
            targets(ARRV0, 0),
            draw(),
            targets(ARRV1, 0),
            draw(),
        ],
    );
    let (enc, r, _) = run_with(&reg, &cmds, BarrierMode::Full, &mut NoHooks);
    r.unwrap();
    assert!(
        passes(&enc.calls)
            .iter()
            .all(|p| p.colors[0].load == LoadAction::DontCare)
    );
}

#[test]
fn footprints_bound_the_copy() {
    let reg = reg2();
    let fp = |height, row_pitch| TexLoc {
        kind: 1,
        subresource: 0,
        resource: BUF,
        offset: 0,
        format: 28,
        width: 16,
        height,
        depth: 1,
        row_pitch,
    };
    let up = |src, b: Option<[u32; 6]>| Cmd12::CopyTexture {
        dst: loc_sub(RT, 0),
        at: [0; 3],
        src,
        src_box: b,
    };
    let bad = Some(ListFail::Malformed("footprint past its buffer"));
    // A box larger than the footprint (the GPU would read past it).
    assert_eq!(
        run_with(
            &reg,
            &[up(fp(4, 256), Some([0, 0, 0, 16, 16, 1]))],
            BarrierMode::Full,
            &mut NoHooks
        )
        .1
        .err(),
        bad
    );
    // A row pitch shorter than the row (16 texels x 4 bytes).
    assert_eq!(
        run_with(
            &reg,
            &[up(fp(4, 32), None)],
            BarrierMode::Full,
            &mut NoHooks
        )
        .1
        .err(),
        bad
    );
    // A footprint past the buffer's end.
    assert_eq!(
        run_with(
            &reg,
            &[up(fp(1024, 256), None)],
            BarrierMode::Full,
            &mut NoHooks
        )
        .1
        .err(),
        bad
    );
    // In range: copied.
    let (enc, r, _) = run_with(
        &reg,
        &[up(fp(4, 256), None)],
        BarrierMode::Full,
        &mut NoHooks,
    );
    r.unwrap();
    assert!(enc.calls.iter().any(|c| matches!(
        c,
        Call::CopyBufToTex {
            size: [16, 4, 1],
            ..
        }
    )));
}

#[test]
fn block_compressed_small_mips_copy_whole_blocks() {
    let reg = reg2();
    // Mip 3 of a 16x16 BC1 texture is 2x2; D3D12 uploads one whole 4x4 block.
    let up = Cmd12::CopyTexture {
        dst: loc_sub(BC, 3),
        at: [0; 3],
        src: TexLoc {
            kind: 1,
            subresource: 0,
            resource: BUF,
            offset: 512,
            format: 71,
            width: 4,
            height: 4,
            depth: 1,
            row_pitch: 256,
        },
        src_box: None,
    };
    let (enc, r, _) = run_with(&reg, &[up], BarrierMode::Full, &mut NoHooks);
    r.unwrap();
    assert!(
        enc.calls.iter().any(|c| matches!(
            c,
            Call::CopyBufToTex {
                size: [2, 2, 1],
                dst: (BC, 3, 0),
                ..
            }
        )),
        "Metal gets the size clipped to the mip: {:?}",
        enc.calls
    );
    // Past the mip's last block: refused.
    let far = Cmd12::CopyTexture {
        dst: loc_sub(BC, 3),
        at: [4, 0, 0],
        src: TexLoc {
            kind: 1,
            subresource: 0,
            resource: BUF,
            offset: 512,
            format: 71,
            width: 4,
            height: 4,
            depth: 1,
            row_pitch: 256,
        },
        src_box: None,
    };
    assert_eq!(
        run_with(&reg, &[far], BarrierMode::Full, &mut NoHooks)
            .1
            .err(),
        Some(ListFail::Malformed("texture copy out of range"))
    );
    // The stencil plane goes to the replay.
    let stencil = Cmd12::CopyTexture {
        dst: loc_sub(SMALL_DS, 1),
        at: [0; 3],
        src: loc_sub(DS, 1),
        src_box: None,
    };
    assert_eq!(
        run_with(&reg, &[stencil], BarrierMode::Full, &mut NoHooks)
            .1
            .err(),
        Some(ListFail::Fallback(Cause::Plane))
    );
}

#[test]
fn pass_limits() {
    let reg = reg2();
    let nine = with(
        gfx_setup(),
        [
            Cmd12::Targets {
                rtvs: List::Slice(&[RTV; 9]),
                dsv: 0,
                flags: 0,
            },
            draw(),
        ],
    );
    assert_eq!(
        run_with(&reg, &nine, BarrierMode::Full, &mut NoHooks)
            .1
            .err(),
        Some(ListFail::Malformed("more than 8 render targets"))
    );
    // A depth target smaller than the colour target sizes the pass (the mock checks the scissor).
    let (enc, r, _) = run_with(
        &reg,
        &with(gfx_setup(), [targets(RTV, SMALL_DSV), draw()]),
        BarrierMode::Full,
        &mut NoHooks,
    );
    r.unwrap();
    let p = &passes(&enc.calls)[0];
    assert_eq!((p.width, p.height), (32, 16));
}

#[test]
fn pso_root_signature_must_match_the_bound_one() {
    let reg = reg2();
    // SIG2 has SIG's layout under another id: the draw runs.
    let same = with(
        gfx_setup(),
        [
            Cmd12::SetRootSig {
                bind: Bind::Graphics,
                sig: SIG2,
            },
            targets(RTV, 0),
            draw(),
        ],
    );
    let (enc, r, _) = run_with(&reg, &same, BarrierMode::Full, &mut NoHooks);
    assert_eq!(r.unwrap().stats.draws, 1);
    assert!(enc.calls.iter().any(|c| matches!(c, Call::Draw { .. })));
    // Another layout: the shader would read past the record, so the draw is skipped.
    let other = with(
        gfx_setup(),
        [
            Cmd12::SetRootSig {
                bind: Bind::Graphics,
                sig: SIG_OTHER,
            },
            targets(RTV, 0),
            draw(),
        ],
    );
    let (_, r, _) = run_with(&reg, &other, BarrierMode::Full, &mut NoHooks);
    let s = r.unwrap().stats;
    assert_eq!((s.draws, s.skipped), (0, 1));
}

#[test]
fn indirect_count_is_capped() {
    let reg = reg2();
    let cmds = with(
        gfx_setup(),
        [
            targets(RTV, 0),
            Cmd12::ExecuteIndirect {
                stride: 16,
                max: u32::MAX,
                args: BIG,
                args_offset: 0,
                count: 0,
                count_offset: 0,
                sig: sig1(indirect_arg::DRAW),
            },
        ],
    );
    assert_eq!(
        run_with(&reg, &cmds, BarrierMode::Full, &mut NoHooks)
            .1
            .err(),
        Some(ListFail::Fallback(Cause::IndirectMax))
    );
}

#[test]
fn reap_after_a_switch_and_va_bounds() {
    let r = reg2();
    r.remove(BUF, 1);
    assert!(r.switch_buffer(
        BUF,
        Buf12 {
            buf: M(BUF),
            addr: 0x6000_0000,
            len: 0x10000,
        },
    ));
    assert_eq!(
        r.reap(1),
        1,
        "the switched entry is the one the Destroy meant"
    );
    assert!(r.get(BUF).is_none());
    assert!(r.resolve_va(0x5_0000_0000).is_none());
    assert!(
        !r.map_va(BUF2, 0x9_0000_0000, 0x10000, 1),
        "placement past the buffer's end"
    );
    assert!(
        !r.map_va(BUF2, 0x9_0000_0000, 1, u64::MAX),
        "wrapping offset"
    );
}

#[test]
fn graves_follow_each_switch_and_a_second_destroy_adds_none() {
    let r = reg2();
    r.remove(BUF, 1);
    r.remove(BUF, 3);
    for addr in [0x6000_0000, 0x7000_0000] {
        assert!(r.switch_buffer(
            BUF,
            Buf12 {
                buf: M(BUF),
                addr,
                len: 0x10000,
            },
        ));
    }
    assert_eq!(
        r.reap(1),
        1,
        "the twice-switched entry goes at the first Destroy's epoch"
    );
    assert!(r.get(BUF).is_none());
    assert_eq!(r.reap(3), 0, "the second Destroy added no grave");
}

#[test]
fn abort_stores_nothing_and_ends_cleanly() {
    let reg = reg2();
    let cmds = with(
        gfx_setup(),
        [targets(RTV, 0), draw(), Cmd12::SetPso { pso: 12345 }],
    );
    let (enc, r, _) = run_with(&reg, &cmds, BarrierMode::Full, &mut NoHooks);
    assert_eq!(r.err(), Some(ListFail::Missing(12345)));
    let t = enc.trace();
    assert_eq!(
        &t[t.len() - 3..],
        ["store Color(0) DontCare", "end", "endbuf"]
    );
}

/// S2's render-pass form: `BeginPass` carries only flags; targets, clears and DISCARD accesses
/// follow as their own records (cmd12 0x25), and the pass forms as for OMSetRenderTargets.
#[test]
fn s2_pass_form_and_discard_records() {
    let cmds = with(
        gfx_setup(),
        [
            Cmd12::BeginPass { flags: 0 },
            targets(RTV, DSV),
            Cmd12::ClearRtv {
                view: RTV,
                color: [0.0, 0.0, 0.0, 1.0],
                rects: List::Slice(&[]),
            },
            Cmd12::DiscardView { view: DSV },
            draw(),
            Cmd12::DiscardView { view: RTV },
            Cmd12::EndPass,
        ],
    );
    let (enc, _) = run(&cmds);
    let p = &passes(&enc.calls)[0];
    assert_eq!(p.colors[0].load, LoadAction::Clear);
    assert!(
        enc.calls
            .contains(&Call::Store(Attachment::Color(0), StoreAction::DontCare))
    );
    assert_eq!(
        (
            p.depth.as_ref().unwrap().load,
            p.stencil.as_ref().unwrap().load
        ),
        (LoadAction::DontCare, LoadAction::DontCare)
    );
    // A one-subresource range discards that slice only.
    let reg = reg2();
    let slices = |cmd: Cmd12<'static>| {
        let cmds = with(
            gfx_setup(),
            [cmd, targets(ARRV0, 0), draw(), targets(ARRV1, 0), draw()],
        );
        let (enc, r, _) = run_with(&reg, &cmds, BarrierMode::Full, &mut NoHooks);
        r.unwrap();
        passes(&enc.calls)
            .iter()
            .map(|p| p.colors[0].load)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        slices(Cmd12::DiscardResource {
            resource: ARR,
            first: 1,
            count: 1
        }),
        [LoadAction::Load, LoadAction::DontCare]
    );
    // A long partial range is a hint the list may keep: nothing is discarded.
    assert_eq!(
        slices(Cmd12::DiscardResource {
            resource: ARR,
            first: 1,
            count: 100
        }),
        [LoadAction::Load, LoadAction::Load]
    );
    // Subresource 1 of a one-mip, one-slice depth-stencil texture is its stencil plane.
    let cmds = with(
        gfx_setup(),
        [
            Cmd12::DiscardResource {
                resource: SMALL_DS,
                first: 1,
                count: 1,
            },
            targets(RTV, SMALL_DSV),
            draw(),
            Cmd12::EndPass,
        ],
    );
    let (enc, r, _) = run_with(&reg, &cmds, BarrierMode::Full, &mut NoHooks);
    r.unwrap();
    let p = &passes(&enc.calls)[0];
    assert_eq!(
        (
            p.depth.as_ref().unwrap().load,
            p.stencil.as_ref().unwrap().load
        ),
        (LoadAction::Load, LoadAction::DontCare)
    );
}

/// D3D12's footprint size (TotalBytes) has no padding after the last row: an upload buffer sized
/// by GetRequiredIntermediateSize is exactly that long.
#[test]
fn footprint_total_bytes_excludes_last_row_padding() {
    let reg = reg2();
    let up = |row_pitch| Cmd12::CopyTexture {
        dst: loc_sub(RT, 0),
        at: [0; 3],
        src: TexLoc {
            kind: 1,
            subresource: 0,
            resource: BUF,
            offset: 0,
            format: 28,
            width: 16,
            height: 2,
            depth: 1,
            row_pitch,
        },
        src_box: None,
    };
    // 65472 + 64 bytes: exactly BUF's 0x10000.
    run_with(&reg, &[up(65472)], BarrierMode::Full, &mut NoHooks)
        .1
        .unwrap();
    assert_eq!(
        run_with(&reg, &[up(65473)], BarrierMode::Full, &mut NoHooks)
            .1
            .err(),
        Some(ListFail::Malformed("footprint past its buffer"))
    );
}

#[test]
fn switch_after_recreate_leaves_the_old_incarnation_to_its_reap() {
    let r = reg();
    r.remove(BUF, 10);
    r.insert(BUF, buf(BUF, 0x4000_0000, 0x10000));
    assert!(r.switch_buffer(
        BUF,
        Buf12 {
            buf: M(BUF),
            addr: 0x6000_0000,
            len: 0x10000,
        },
    ));
    assert_eq!(r.reap(10), 0, "the live (switched) entry stays");
    assert!(matches!(&*r.get(BUF).unwrap(), Obj12::Buffer(b) if b.addr == 0x6000_0000));
    assert!(
        r.resolve_va(0x5_0000_0010).is_none(),
        "the destroyed incarnation's placement went with its reap"
    );
    assert!(
        !r.switch_buffer(
            BUF,
            Buf12 {
                buf: M(BUF),
                addr: 0x7000_0000,
                len: 16,
            },
        ),
        "shorter storage is refused"
    );
    assert!(matches!(&*r.get(BUF).unwrap(), Obj12::Buffer(b) if b.addr == 0x6000_0000));
}

#[test]
fn layered_views_fall_back() {
    let reg = reg2();
    const LAYERED: u32 = 90;
    reg.insert(
        LAYERED,
        Obj12::View(View12 {
            resource: ARR,
            target: ViewTarget::Texture {
                tex: M(ARR),
                level: 0,
                slice: 0,
                slices: 2,
                width: 64,
                height: 32,
                samples: 1,
                is_depth: false,
                has_stencil: false,
            },
        }),
    );
    let fall = Some(ListFail::Fallback(Cause::LayeredView));
    let cmds = with(gfx_setup(), [targets(LAYERED, 0), draw()]);
    assert_eq!(
        run_with(&reg, &cmds, BarrierMode::Full, &mut NoHooks)
            .1
            .err(),
        fall
    );
    let clear = Cmd12::ClearRtv {
        view: LAYERED,
        color: [0.0; 4],
        rects: List::Slice(&[]),
    };
    assert_eq!(
        run_with(&reg, &[clear], BarrierMode::Full, &mut NoHooks)
            .1
            .err(),
        fall
    );
}

#[test]
fn depth_stencil_footprint_copies_fall_back() {
    let reg = reg2();
    let cmd = Cmd12::CopyTexture {
        dst: loc_sub(SMALL_DS, 0),
        at: [0; 3],
        src: TexLoc {
            kind: 1,
            subresource: 0,
            resource: BUF,
            offset: 0,
            format: 41,
            width: 32,
            height: 16,
            depth: 1,
            row_pitch: 256,
        },
        src_box: None,
    };
    assert_eq!(
        run_with(&reg, &[cmd], BarrierMode::Full, &mut NoHooks)
            .1
            .err(),
        Some(ListFail::Fallback(Cause::Plane))
    );
}

// ---- S3a: records from vmmate_gpucmd::cmd12 ----

/// The Cmd12 bytes of `cmds` (the producer's Writer), one range.
fn bytes_of(cmds: &[Cmd12]) -> Vec<u8> {
    let mut v = Vec::new();
    let mut w = cmd12::Writer::new(&mut v);
    for c in cmds {
        w.push(c).unwrap_or_else(|e| panic!("{c:?}: {e:?}"));
    }
    v
}

fn gfx_list() -> Vec<Cmd12<'static>> {
    with(
        gfx_setup(),
        [
            Cmd12::SetHeaps {
                res: HEAP,
                smp: SMP,
            },
            Cmd12::BeginPass { flags: 0 },
            targets(RTV, DSV),
            Cmd12::ClearRtv {
                view: RTV,
                color: [0.25, 0.5, 0.75, 1.0],
                rects: List::Slice(&[]),
            },
            Cmd12::ClearDsv {
                view: DSV,
                flags: clear_flags::DEPTH | clear_flags::STENCIL,
                depth: 1.0,
                stencil: 255,
                rects: List::Slice(&[]),
            },
            Cmd12::RootConsts {
                bind: Bind::Graphics,
                param: 0,
                first: 0,
                values: List::Slice(&[1, 2]),
            },
            Cmd12::RootView {
                bind: Bind::Graphics,
                param: 1,
                va: 0x5_0000_0040,
            },
            Cmd12::RootTable {
                bind: Bind::Graphics,
                param: 2,
                heap: HEAP,
                index: 5,
            },
            Cmd12::VertexBuffers {
                first: 0,
                views: List::Slice(&[VbView {
                    va: 0x5_0000_0100,
                    size: 256,
                    stride: 16,
                }]),
            },
            Cmd12::IndexBuffer {
                va: 0x5_0001_0000,
                size: 600,
                format: cmd12::FORMAT_R32_UINT,
            },
            Cmd12::Scissors(List::Slice(&[Rect {
                left: 2,
                top: 2,
                right: 30,
                bottom: 20,
            }])),
            Cmd12::BlendFactor([0.5; 4]),
            Cmd12::StencilRef(3),
            Cmd12::DepthBounds { min: 0.0, max: 0.5 },
            draw(),
            Cmd12::DrawIndexed {
                indices: 6,
                instances: 1,
                first_index: 3,
                base_vertex: 2,
                first_instance: 0,
            },
            Cmd12::DiscardView { view: RTV },
            Cmd12::EndPass,
            transition(RT, state::RENDER_TARGET, state::COPY_SOURCE),
            Cmd12::CopyResource { dst: RT_B, src: RT },
            Cmd12::Resolve {
                dst: RT,
                dst_sub: 0,
                src: MSAA,
                src_sub: 0,
                format: 28,
            },
        ],
    )
}

fn compute_list() -> Vec<Cmd12<'static>> {
    with(
        compute_setup(),
        [
            Cmd12::SetHeaps { res: HEAP, smp: 0 },
            Cmd12::RootTable {
                bind: Bind::Compute,
                param: 2,
                heap: HEAP,
                index: 7,
            },
            dispatch(),
            uav_barrier(BUF),
            Cmd12::ExecuteIndirect {
                stride: 12,
                max: 2,
                args: BUF2,
                args_offset: 64,
                count: 0,
                count_offset: 0,
                sig: sig1(indirect_arg::DISPATCH),
            },
            Cmd12::ClearUav {
                view: UAV,
                uint: true,
                values: [0; 4],
                rects: List::Slice(&[]),
            },
            Cmd12::CopyBuffer {
                dst: BUF2,
                dst_offset: 0,
                src: BUF,
                src_offset: 16,
                size: 32,
            },
            Cmd12::CopyTexture {
                dst: TexLoc {
                    kind: 1,
                    subresource: 0,
                    resource: BUF,
                    offset: 256,
                    format: 28,
                    width: 16,
                    height: 8,
                    depth: 1,
                    row_pitch: 256,
                },
                at: [0; 3],
                src: loc_sub(TEX, 1),
                src_box: None,
            },
        ],
    )
}

#[test]
fn byte_ranges_give_the_slice_trace() {
    let reg = reg();
    for (name, cmds) in [("gfx", gfx_list()), ("compute", compute_list())] {
        let (want, r, _) = run_with(&reg, &cmds, BarrierMode::Full, &mut NoHooks);
        r.unwrap_or_else(|e| panic!("{name}: {e:?}"));
        // One range, and the same records split over two ranges (a record never spans two).
        let all = bytes_of(&cmds);
        let (a, b) = cmds.split_at(cmds.len() / 2);
        let (a, b) = (bytes_of(a), bytes_of(b));
        let lim = Limits { max_id: 100 };
        for ranges in [vec![&all[..]], vec![&a[..], &b[..]]] {
            let mut src = ByteRanges {
                ranges: &ranges,
                lim,
            };
            let (got, r, _) = run_src(&reg, &mut src, BarrierMode::Full, &mut NoHooks);
            r.unwrap_or_else(|e| panic!("{name}: {e:?}"));
            assert_eq!(got.calls, want.calls, "{name}");
        }
        // The producer's arena, read in place.
        // SAFETY: `all` outlives `raw` and is not written while it is read.
        let mut raw = unsafe {
            RawRanges::new(
                vec![(all.as_ptr().expose_provenance() as u64, all.len() as u32)],
                lim,
            )
        };
        let (got, r, _) = run_src(&reg, &mut raw, BarrierMode::Full, &mut NoHooks);
        r.unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(got.calls, want.calls, "{name} raw");
        assert!(want.calls.len() > 10, "{name}: {:?}", want.trace());
    }
}

#[test]
fn rejected_records_skip_the_list() {
    let reg = reg();
    let good = bytes_of(&with(gfx_setup(), [targets(RTV, 0), draw()]));
    // An unknown opcode after valid records: the scan stops there, nothing is encoded.
    let mut bad = good.clone();
    bad.extend_from_slice(&[0x77, 0x77, 1, 0]);
    let ranges = [&bad[..]];
    let mut src = ByteRanges {
        ranges: &ranges,
        lim: Limits::ANY,
    };
    let (enc, r, _) = run_src(&reg, &mut src, BarrierMode::Full, &mut NoHooks);
    assert_eq!(
        r.err(),
        Some(ListFail::Decode(Error12 {
            offset: good.len() as u32,
            err: DecodeError::UnknownOpcode(0x7777),
        }))
    );
    assert!(enc.calls.is_empty(), "{:?}", enc.trace());
    // A truncated record (its length runs past the range).
    let cut = &good[..good.len() - 4];
    let ranges = [cut];
    let mut src = ByteRanges {
        ranges: &ranges,
        lim: Limits::ANY,
    };
    let r = run_src(&reg, &mut src, BarrierMode::Full, &mut NoHooks).1;
    assert!(
        matches!(
            r.err(),
            Some(ListFail::Decode(Error12 {
                err: DecodeError::Truncated { .. },
                ..
            }))
        ),
        "truncated"
    );
    // An id above the reader's limit.
    let ranges = [&good[..]];
    let mut src = ByteRanges {
        ranges: &ranges,
        lim: Limits { max_id: PSO - 1 },
    };
    let r = run_src(&reg, &mut src, BarrierMode::Full, &mut NoHooks).1;
    assert!(
        matches!(
            r.err(),
            Some(ListFail::Decode(Error12 {
                err: DecodeError::BadValue { .. },
                ..
            }))
        ),
        "id range"
    );
}

#[test]
fn split_barriers_apply_at_their_end_half() {
    let reg = reg();
    let half = |flags| {
        Cmd12::Barriers(sl(vec![bar(
            cmd12::barrier::TRANSITION,
            flags,
            RT_B,
            state::RENDER_TARGET,
            state::PIXEL_SHADER_RESOURCE,
        )]))
    };
    let renders = |c: Cmd12<'static>| {
        let cmds = with(gfx_setup(), [targets(RTV, 0), draw(), c, draw()]);
        let (enc, r, _) = run_with(&reg, &cmds, BarrierMode::Full, &mut NoHooks);
        let s = r.unwrap().stats;
        let t = enc.trace();
        (
            t.iter().filter(|c| c.starts_with("render")).count(),
            s.d3d_barriers,
        )
    };
    assert_eq!(
        renders(half(barrier_flags::BEGIN_ONLY)),
        (1, 0),
        "a begin half orders nothing"
    );
    assert_eq!(
        renders(half(barrier_flags::END_ONLY)),
        (2, 1),
        "the end half is the barrier (full mode splits the pass)"
    );
    assert_eq!(renders(half(0)), (2, 1));
    // A record mixing both halves keeps only the end halves.
    let mixed = Cmd12::Barriers(sl(vec![
        bar(cmd12::barrier::UAV, barrier_flags::BEGIN_ONLY, BUF, 0, 0),
        bar(cmd12::barrier::UAV, barrier_flags::END_ONLY, BUF2, 0, 0),
    ]));
    let t = trace(&with(compute_setup(), [dispatch(), mixed, dispatch()]));
    assert_eq!(
        t.iter().filter(|c| c.starts_with("ebar")).count(),
        1,
        "{t:?}"
    );
    // Subresource scope is the whole resource: a barrier on any subresource of a bound target
    // ends the pass in exact mode.
    let sub = Cmd12::Barriers(sl(vec![Barrier {
        subresource: 3,
        ..bar(
            cmd12::barrier::TRANSITION,
            0,
            RT,
            state::RENDER_TARGET,
            state::PIXEL_SHADER_RESOURCE,
        )
    }]));
    let cmds = with(gfx_setup(), [targets(RTV, 0), draw(), sub, draw()]);
    let t = run_with(&reg, &cmds, BarrierMode::Exact, &mut NoHooks)
        .0
        .trace();
    assert_eq!(
        t.iter().filter(|c| c.starts_with("render")).count(),
        2,
        "{t:?}"
    );
    // An unknown kind (only a slice source can carry one; the reader refuses it).
    let r = run_with(
        &reg,
        &[Cmd12::Barriers(sl(vec![bar(9, 0, BUF, 0, 0)]))],
        BarrierMode::Full,
        &mut NoHooks,
    )
    .1;
    assert_eq!(r.err(), Some(ListFail::Malformed("barrier kind")));
}

#[test]
fn indirect_kinds_from_inline_signatures() {
    let reg = reg();
    let ei = |stride, args, args_offset, count, sig| Cmd12::ExecuteIndirect {
        stride,
        max: 1,
        args,
        args_offset,
        count,
        count_offset: 0,
        sig,
    };
    let ib = Cmd12::IndexBuffer {
        va: 0x5_0001_0000,
        size: 600,
        format: cmd12::FORMAT_R16_UINT,
    };
    let (enc, out) = run(&with(
        gfx_setup(),
        [
            targets(RTV, 0),
            ib,
            ei(20, BUF2, 0x100, 0, sig1(indirect_arg::DRAW_INDEXED)),
        ],
    ));
    assert!(
        enc.calls.contains(&Call::DrawIndexedIndirect(
            Prim::Triangle,
            IndexType::U16,
            0x2000_0000,
            600,
            0x2000_0100
        )),
        "{:?}",
        enc.calls
    );
    assert_eq!(out.stats.indirect, 1);
    let (enc, _) = run(&with(
        compute_setup(),
        [ei(12, BUF, 0x40, 0, sig1(indirect_arg::DISPATCH))],
    ));
    assert!(
        enc.calls
            .contains(&Call::DispatchIndirect(0x1000_0040, [8, 8, 1]))
    );
    let (enc, _) = run(&with(
        gfx_setup(),
        [
            Cmd12::SetPso { pso: MESH },
            targets(RTV, 0),
            ei(12, BUF, 0, 0, sig1(indirect_arg::DISPATCH_MESH)),
        ],
    ));
    assert!(
        enc.calls
            .contains(&Call::DrawMeshIndirect(0x1000_0000, [32, 1, 1], [64, 1, 1]))
    );
    // A root-constant argument before the draw, or a lone non-draw argument: the fill route.
    let two = sl(vec![
        IndirectArg {
            kind: 5,
            a: 0,
            b: 0,
            c: 1,
        },
        IndirectArg {
            kind: indirect_arg::DRAW,
            a: 0,
            b: 0,
            c: 0,
        },
    ]);
    for sig in [two, sig1(3), sig1(11)] {
        let (enc, r, _) = run_with(
            &reg,
            &with(gfx_setup(), [targets(RTV, 0), ei(32, BUF, 0, 0, sig)]),
            BarrierMode::Full,
            &mut NoHooks,
        );
        assert_eq!(r.err(), Some(ListFail::Fallback(Cause::IndirectComplex)));
        assert!(enc.calls.is_empty(), "a scan-time cause");
    }
    // A count buffer.
    let r = run_with(
        &reg,
        &[ei(16, BUF, 0, BUF2, sig1(indirect_arg::DRAW))],
        BarrierMode::Full,
        &mut NoHooks,
    )
    .1;
    assert_eq!(r.err(), Some(ListFail::Fallback(Cause::IndirectCount)));
    // Arguments that start past the buffer's end; at the end, nothing fits and nothing runs.
    let r = run_with(
        &reg,
        &with(
            gfx_setup(),
            [
                targets(RTV, 0),
                ei(16, BUF, 0x10001, 0, sig1(indirect_arg::DRAW)),
            ],
        ),
        BarrierMode::Full,
        &mut NoHooks,
    )
    .1;
    assert_eq!(
        r.err(),
        Some(ListFail::Malformed("indirect arguments past their buffer"))
    );
    let (enc, out) = run(&with(
        gfx_setup(),
        [
            targets(RTV, 0),
            ei(16, BUF, 0x10000, 0, sig1(indirect_arg::DRAW)),
        ],
    ));
    assert_eq!(out.stats.indirect, 0);
    assert!(
        !enc.calls
            .iter()
            .any(|c| matches!(c, Call::DrawIndirect(..)))
    );
    // An argument buffer that is not a buffer.
    let r = run_with(
        &reg,
        &[ei(16, RT, 0, 0, sig1(indirect_arg::DRAW))],
        BarrierMode::Full,
        &mut NoHooks,
    )
    .1;
    assert_eq!(r.err(), Some(ListFail::Missing(RT)));
}

#[test]
fn root_tables_name_a_bound_heap() {
    let reg = reg();
    let table = |heap| Cmd12::RootTable {
        bind: Bind::Graphics,
        param: 2,
        heap,
        index: 1,
    };
    let unbound = with(gfx_setup(), [table(HEAP), targets(RTV, 0), draw()]);
    assert_eq!(
        run_with(&reg, &unbound, BarrierMode::Full, &mut NoHooks)
            .1
            .err(),
        Some(ListFail::Fallback(Cause::TableHeap))
    );
    let other = with(
        gfx_setup(),
        [Cmd12::SetHeaps { res: HEAP, smp: 0 }, table(SMP)],
    );
    assert_eq!(
        run_with(&reg, &other, BarrierMode::Full, &mut NoHooks)
            .1
            .err(),
        Some(ListFail::Fallback(Cause::TableHeap)),
        "a heap that is not the bound one"
    );
    for heap in [HEAP, SMP] {
        let ok = with(
            gfx_setup(),
            [
                Cmd12::SetHeaps {
                    res: HEAP,
                    smp: SMP,
                },
                table(heap),
                targets(RTV, 0),
                draw(),
            ],
        );
        let (_, r, _) = run_with(&reg, &ok, BarrierMode::Full, &mut NoHooks);
        assert_eq!(r.unwrap().stats.draws, 1, "heap {heap}");
    }
    assert_eq!(Cause::TableHeap.name(), "table_heap");
}

#[test]
fn vertex_buffer_slots_follow_bindidx() {
    let reg = reg();
    let vb = |first| Cmd12::VertexBuffers {
        first,
        views: List::Slice(&[VbView {
            va: 0x5_0000_0000,
            size: 64,
            stride: 4,
        }]),
    };
    let (enc, _) = run(&with(gfx_setup(), [vb(15), targets(RTV, 0), draw()]));
    assert!(
        enc.calls.contains(&Call::SetVb(2 + 15, 0x1000_0000, 4)),
        "input slot 15 at buffer(17)"
    );
    let cmds = with(gfx_setup(), [vb(16), targets(RTV, 0), draw()]);
    assert_eq!(
        run_with(&reg, &cmds, BarrierMode::Full, &mut NoHooks)
            .1
            .err(),
        Some(ListFail::Fallback(Cause::VbSlot))
    );
}

#[test]
fn record_values_the_reader_bounds_are_checked_on_slices() {
    let reg = reg();
    // More than 64 root constants (only a slice source can carry them).
    let many = Cmd12::RootConsts {
        bind: Bind::Graphics,
        param: 0,
        first: 0,
        values: sl(vec![0; 65]),
    };
    assert_eq!(
        run_with(
            &reg,
            &with(gfx_setup(), [many]),
            BarrierMode::Full,
            &mut NoHooks
        )
        .1
        .err(),
        Some(ListFail::Malformed("more than 64 root constants"))
    );
    let stencil = Cmd12::ClearDsv {
        view: DSV,
        flags: clear_flags::STENCIL,
        depth: 0.0,
        stencil: 256,
        rects: List::Slice(&[]),
    };
    assert_eq!(
        run_with(&reg, &[stencil], BarrierMode::Full, &mut NoHooks)
            .1
            .err(),
        Some(ListFail::Malformed("stencil clear value"))
    );
    let bad_loc = Cmd12::CopyTexture {
        dst: TexLoc {
            kind: 2,
            ..loc_sub(RT_B, 0)
        },
        at: [0; 3],
        src: loc_sub(RT, 0),
        src_box: None,
    };
    assert_eq!(
        run_with(&reg, &[bad_loc], BarrierMode::Full, &mut NoHooks)
            .1
            .err(),
        Some(ListFail::Malformed("copy location kind"))
    );
}

#[test]
fn target_flags_and_resolve_format_are_ignored() {
    let read_only = with(
        gfx_setup(),
        [
            Cmd12::Targets {
                rtvs: List::Slice(&[RTV]),
                dsv: DSV,
                flags: 3,
            },
            draw(),
        ],
    );
    assert_eq!(
        trace(&read_only),
        trace(&with(gfx_setup(), [targets(RTV, DSV), draw()]))
    );
    let resolve = |format| {
        trace(&[Cmd12::Resolve {
            dst: RT,
            dst_sub: 0,
            src: MSAA,
            src_sub: 0,
            format,
        }])
    };
    assert_eq!(resolve(0), resolve(28));
}

/// A root-model PSO's static sampler slots are bound when the PSO is set, on the open
/// encoder kind's table, once per PSO change (S3a phase B2).
#[test]
fn pso_static_samplers_bind_at_pso_set() {
    use super::reg::Samplers12;
    const SPSO: u32 = 70;
    const SCPSO: u32 = 71;
    let reg = reg();
    let samplers = |slots: Vec<(u32, u64)>| Samplers12 {
        slots,
        keep: Vec::new(),
    };
    reg.insert(
        SPSO,
        Obj12::Gfx(GfxPso12 {
            pso: M(SPSO),
            ds: None,
            raster: Raster::default(),
            root_sig: SIG,
            mesh: None,
            tess: false,
            samplers: samplers(vec![(3, 0xaa), (5, 0xbb)]),
        }),
    );
    reg.insert(
        SCPSO,
        Obj12::Compute(ComputePso12 {
            pso: M(SCPSO),
            threads: [1, 1, 1],
            root_sig: SIG,
            samplers: samplers(vec![(0, 0xcc)]),
        }),
    );
    let mut gfx = gfx_setup();
    gfx[1] = Cmd12::SetPso { pso: SPSO };
    let cmds = with(
        gfx,
        [
            targets(RTV, 0),
            draw(),
            draw(),
            Cmd12::SetPso { pso: PSO },
            draw(),
            Cmd12::SetPso { pso: SPSO },
            draw(),
            Cmd12::SetRootSig {
                bind: Bind::Compute,
                sig: SIG,
            },
            Cmd12::SetPso { pso: SCPSO },
            dispatch(),
        ],
    );
    let (enc, r, _) = run_with(&reg, &cmds, BarrierMode::Full, &mut NoHooks);
    r.unwrap_or_else(|e| panic!("list failed: {e:?}"));
    let t = enc.trace();
    let at = |s: &str| t.iter().position(|c| c == s).unwrap();
    assert_eq!(at("sampler3") + 1, at("sampler5"));
    assert!(at("pso70") < at("sampler3") && at("sampler3") < at("draw"));
    // bound again only when the PSO set changes back to SPSO (PSO binds none)
    assert_eq!(t.iter().filter(|c| *c == "sampler3").count(), 2);
    assert_eq!(t.iter().filter(|c| *c == "sampler5").count(), 2);
    // the compute PSO's on the compute table
    assert!(at("compute") < at("sampler0") && at("sampler0") < at("dispatch"));
    let ids: Vec<u64> = enc
        .calls
        .iter()
        .filter_map(|c| match c {
            Call::Sampler(_, id) => Some(*id),
            _ => None,
        })
        .collect();
    assert_eq!(ids, [0xaa, 0xbb, 0xaa, 0xbb, 0xcc]);
}
/// Draw counts and an unbound index buffer are immediates the close shape
/// leaves out, so a draw that does no work must fail on its targets exactly as a live one does
/// (a CHECK with zero counts would otherwise pass a list its execute then loses).
#[test]
fn zero_count_draws_check_the_targets_a_live_draw_opens() {
    let reg = reg2();
    const LAYERED: u32 = 90;
    reg.insert(
        LAYERED,
        Obj12::View(View12 {
            resource: ARR,
            target: ViewTarget::Texture {
                tex: M(ARR),
                level: 0,
                slice: 0,
                slices: 2,
                width: 64,
                height: 32,
                samples: 1,
                is_depth: false,
                has_stencil: false,
            },
        }),
    );
    let fall = Some(ListFail::Fallback(Cause::LayeredView));
    let draw_n = |instances: u32| Cmd12::Draw {
        vertices: 3,
        instances,
        first_vertex: 0,
        first_instance: 0,
    };
    let indexed = Cmd12::DrawIndexed {
        indices: 3,
        instances: 1,
        first_index: 0,
        base_vertex: 0,
        first_instance: 0,
    };
    for d in [draw_n(0), draw_n(1), indexed] {
        let cmds = with(gfx_setup(), [targets(LAYERED, 0), d]);
        assert_eq!(
            run_with(&reg, &cmds, BarrierMode::Full, &mut NoHooks)
                .1
                .err(),
            fall,
            "{d:?}: the same verdict whatever the counts or the index buffer"
        );
    }
    let cmds = with(gfx_setup(), [targets(BUF, 0), draw_n(0)]);
    assert_eq!(
        run_with(&reg, &cmds, BarrierMode::Full, &mut NoHooks)
            .1
            .err(),
        Some(ListFail::Missing(BUF)),
        "a target that is not a texture view"
    );
    let ok = with(gfx_setup(), [targets(RTV, 0), draw_n(0), draw_n(0)]);
    let (enc, r, _) = run_with(&reg, &ok, BarrierMode::Full, &mut NoHooks);
    assert_eq!(r.map(|o| o.stats.skipped), Ok(2));
    assert!(
        !enc.trace().iter().any(|s| s.starts_with("render")),
        "zero-count draws still open no pass"
    );
}

#[path = "tests_s5.rs"]
mod s5;
