//! GPU probes for S5 (queries, predication, suspend/resume), all `#[ignore]`: hand-written MSL
//! without loops, each in a child with Metal validation on (`super::mtl4::gpu::must_pass`),
//! bounded waits, a child never killed. Run them only explicitly, through the gate
//! invocation, outside the FPS windows and never while ~/.vmmate/locks/quiet exists:
//!   scripts/with-lock.sh gpu-tests scripts/nocrash.sh cargo test -p vmmate-gpu --lib \
//!     -- --test-threads=1 --include-ignored --nocapture d12n::gpu_s5::

use std::sync::Arc;

use vmmate_metal as mtl;

use super::barrier::BarrierMode;
use vmmate_gpucmd::cmd12::{self, Barrier, Bind, Cmd12, IndirectArg};
use vmmate_gpucmd::wire::List;

use super::d3d::{indirect_arg, pass_flags, query_kind};
use super::enc::Raster;
use super::list::predicate::{PREDICATE_ENTRY, PREDICATE_MSL};
use super::list::query::ticks_ns;
use super::list::query::{BINARY_ENTRY, QUERY_MSL, TICKS_ENTRY};
use super::list::suspend::links;
use super::list::{NoHooks, encode_linked, encode_list};
use super::mtl4::gpu::{CHILD, GPU_WAIT, must_pass, rig};
use super::mtl4::{Job12, Mtl, Residency12, Tables12, timestamp_heap};
use super::reg::{
    Buf12, ComputePso12, GfxPso12, Kernels12, Obj12, Reg12, RootSig12, RootSlot, View12, ViewTarget,
};

const W: u32 = 64;
const H: u32 = 32;
const SIG: u32 = 1;
const PSO: u32 = 2;
const RT: u32 = 10;
const RTV: u32 = 11;
const QH: u32 = 20;
const DST: u32 = 21;

/// A triangle at the left half's bottom, moved right by root[1].x, coloured root[0].
const SHADER: &str = "#include <metal_stdlib>
using namespace metal;
struct V { float4 pos [[position]]; };
vertex V vs_main(uint vid [[vertex_id]], constant float4 *root [[buffer(0)]]) {
    V o;
    o.pos = float4((vid == 2 ? 0.0 : -1.0) + root[1].x, vid == 1 ? 1.0 : -1.0, 0.0, 1.0);
    return o;
}
fragment float4 ps_main(constant float4 *root [[buffer(0)]]) { return root[0]; }
";

/// One increment per threadgroup into the buffer the root record's view names.
const COUNT_KERNEL: &str = "#include <metal_stdlib>
using namespace metal;
struct Root { device atomic_uint *counter; };
kernel void cs_count(constant Root &root [[buffer(0)]]) {
    atomic_fetch_add_explicit(root.counter, 1u, memory_order_relaxed);
}
";

fn reg_on(dev: &mtl::Device, res: &Residency12) -> Reg12<Mtl> {
    let dummy = dev.new_buffer(64 << 10).expect("dummy buffer");
    res.add_buffer(&dummy);
    Reg12::new(Buf12 {
        addr: dummy.gpu_address(),
        len: 64 << 10,
        buf: dummy,
    })
}

/// Builds the S5 kernels into `reg`, as the executor does once per device.
fn set_kernels(dev: &mtl::Device, reg: &Reg12<Mtl>) {
    let plib = dev.compile(PREDICATE_MSL).expect("predicate MSL");
    let predicate = dev
        .new_compute_pipeline(&plib.function(PREDICATE_ENTRY).unwrap())
        .expect("predicate kernel");
    let blib = dev.compile(QUERY_MSL).expect("query MSL");
    let binary = dev
        .new_compute_pipeline(&blib.function(BINARY_ENTRY).unwrap())
        .expect("binary kernel");
    let ticks = dev
        .new_compute_pipeline(&blib.function(TICKS_ENTRY).unwrap())
        .expect("ticks kernel");
    assert!(reg.set_kernels(Kernels12 {
        predicate,
        binary,
        ticks
    }));
}

/// A zeroed shared buffer in the residency set and in `reg` as `id` (mapped at `va` unless 0).
fn buffer(
    dev: &mtl::Device,
    res: &Residency12,
    reg: &Reg12<Mtl>,
    id: u32,
    len: usize,
    va: u64,
) -> mtl::Buffer {
    let b = dev.new_buffer_with_bytes(&vec![0; len]).expect("buffer");
    res.add_buffer(&b);
    reg.insert(
        id,
        Obj12::Buffer(Buf12 {
            addr: b.gpu_address(),
            len: len as u64,
            buf: b.clone(),
        }),
    );
    if va != 0 {
        assert!(reg.map_va(id, va, len as u64, 0));
    }
    b
}

fn u64s(b: &mtl::Buffer, n: usize) -> Vec<u64> {
    let mut out = vec![0u8; n * 8];
    b.read(0, &mut out).expect("read back");
    out.as_chunks::<8>()
        .0
        .iter()
        .map(|c| u64::from_le_bytes(*c))
        .collect()
}

/// The render state of the draw probes: root signature of 8 constants, PSO, an RTV.
fn render_rig(dev: &mtl::Device, res: &Residency12, reg: &Reg12<Mtl>) -> mtl::Texture {
    reg.insert(
        SIG,
        Obj12::RootSig(RootSig12 {
            len: 32,
            params: vec![RootSlot::Consts { offset: 0, num: 8 }],
        }),
    );
    let lib = dev.compile(SHADER).expect("MSL");
    let (vs, ps) = (
        lib.function("vs_main").unwrap(),
        lib.function("ps_main").unwrap(),
    );
    let pso = dev
        .new_render_pipeline(&mtl::PipelineDesc {
            vertex: &vs,
            fragment: Some(&ps),
            colors: &[Some(mtl::PixelFormat::Rgba8Unorm)],
            depth: None,
            blend: &[],
            alpha_to_coverage: false,
            samples: 1,
            input_primitive: None,
            attributes: &[],
            layouts: &[],
        })
        .expect("pipeline");
    reg.insert(
        PSO,
        Obj12::Gfx(GfxPso12 {
            pso,
            ds: None,
            raster: Raster::default(),
            root_sig: SIG,
            mesh: None,
            tess: false,
            samplers: Default::default(),
        }),
    );
    let target = dev
        .new_texture_2d(
            mtl::PixelFormat::Rgba8Unorm,
            W,
            H,
            mtl::TextureUsage::RENDER_TARGET,
            mtl::StorageMode::Shared,
        )
        .expect("render target");
    res.add_texture(&target);
    let view = target
        .view(
            mtl::PixelFormat::Rgba8Unorm,
            mtl::TextureType::D2,
            0..1,
            0..1,
        )
        .expect("RTV");
    reg.insert(
        RTV,
        Obj12::View(View12 {
            resource: RT,
            target: ViewTarget::Texture {
                tex: Arc::new(view),
                level: 0,
                slice: 0,
                slices: 1,
                width: W,
                height: H,
                samples: 1,
                is_depth: false,
                has_stencil: false,
            },
        }),
    );
    target
}

fn setup() -> Vec<Cmd12<'static>> {
    vec![
        Cmd12::SetRootSig {
            bind: Bind::Graphics,
            sig: SIG,
        },
        Cmd12::SetPso { pso: PSO },
        Cmd12::Topology(4),
        Cmd12::Viewports(List::Slice(
            vec![cmd12::Viewport {
                x: 0.0,
                y: 0.0,
                width: W as f32,
                height: H as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            }]
            .leak(),
        )),
    ]
}

fn root(color: [f32; 4], dx: f32) -> Cmd12<'static> {
    Cmd12::RootConsts {
        bind: Bind::Graphics,
        param: 0,
        first: 0,
        values: List::Slice(
            color
                .iter()
                .chain(&[dx, 0.0, 0.0, 0.0])
                .map(|f| f.to_bits())
                .collect::<Vec<u32>>()
                .leak(),
        ),
    }
}

fn draw() -> Cmd12<'static> {
    Cmd12::Draw {
        vertices: 3,
        instances: 1,
        first_vertex: 0,
        first_instance: 0,
    }
}

fn rgba(px: &[u8], x: u32, y: u32) -> [u8; 4] {
    let i = ((y * W + x) * 4) as usize;
    [px[i], px[i + 1], px[i + 2], px[i + 3]]
}

/// Encodes `cmds` into a fresh job, commits it at `serial`, waits for it and returns it.
#[allow(clippy::too_many_arguments, reason = "the probe rig's parts")]
fn run(
    dev: &mtl::Device,
    queue: &mtl::Mtl4Queue,
    res: &Arc<Residency12>,
    tables: &mut Tables12,
    event: &mtl::SharedEvent,
    reg: &Reg12<Mtl>,
    cmds: &[Cmd12],
    serial: u64,
    stamps: bool,
) -> Job12 {
    let mut job = Job12::new(dev, res, 4).expect("job");
    if stamps {
        // scaled into sampleTimestamps' ns (list::query::STAMP_UNIT_HZ)
        let heap = timestamp_heap(dev, 16).expect("timestamp heap");
        job.set_stamps(Some(heap)).expect("a new job takes a heap");
    }
    {
        let (mut enc, pages) = job.encoder(dev, res, tables);
        encode_list(
            reg,
            &mut cmds.to_vec()[..],
            &mut enc,
            pages,
            &mut NoHooks,
            BarrierMode::Full,
        )
        .unwrap_or_else(|e| panic!("list failed: {e:?}"));
        assert_eq!(enc.error(), None);
    }
    job.commit(queue, res, event, serial, None).expect("commit");
    assert!(event.wait(serial, GPU_WAIT), "GPU timeout");
    job
}

/// The predicate kernel on the GPU: a predicated dispatch and a predicated ExecuteIndirect
/// dispatch run or are skipped for each value and op (zero-threadgroup indirect dispatches are
/// legal), and the dispatch after SetPredication(null) always runs.
#[test]
#[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
fn predicate_kernel_runs_or_skips_dispatches() {
    vmmate_gpulock::gpu_test_guard!();
    if std::env::var_os(CHILD).is_none() {
        return must_pass("d12n::gpu_s5::predicate_kernel_runs_or_skips_dispatches");
    }
    let Some((dev, queue, res, mut tables, event)) = rig("d12n-s5 predicate") else {
        return;
    };
    let reg = reg_on(&dev, &res);
    set_kernels(&dev, &reg);
    let lib = dev.compile(COUNT_KERNEL).expect("count MSL");
    let count = dev
        .new_compute_pipeline(&lib.function("cs_count").unwrap())
        .expect("count kernel");
    const CSIG: u32 = 3;
    const CPSO: u32 = 4;
    const CNT: u32 = 30;
    const PRED: u32 = 31;
    const ARGS: u32 = 32;
    reg.insert(
        CSIG,
        Obj12::RootSig(RootSig12 {
            len: 8,
            params: vec![RootSlot::View { offset: 0 }],
        }),
    );
    reg.insert(
        CPSO,
        Obj12::Compute(ComputePso12 {
            pso: count,
            threads: [1, 1, 1],
            root_sig: CSIG,
            samplers: Default::default(),
        }),
    );
    let cnt = buffer(&dev, &res, &reg, CNT, 256, 0x10_0000_0000);
    let pred = buffer(&dev, &res, &reg, PRED, 16, 0);
    let args = buffer(&dev, &res, &reg, ARGS, 64, 0x10_0001_0000);
    args.write(0, &[2u32, 1, 1].map(u32::to_le_bytes).concat())
        .expect("arguments");
    let mut fact = String::from("FACT d12n-s5 predicate:");
    for (serial, (value, op)) in [(0u64, 0u32), (7, 0), (0, 1), (7, 1)]
        .into_iter()
        .enumerate()
    {
        cnt.write(0, &[0; 4]).expect("reset");
        pred.write(8, &value.to_le_bytes()).expect("value");
        let cmds = [
            Cmd12::SetRootSig {
                bind: Bind::Compute,
                sig: CSIG,
            },
            Cmd12::SetPso { pso: CPSO },
            Cmd12::RootView {
                bind: Bind::Compute,
                param: 0,
                va: 0x10_0000_0000,
            },
            Cmd12::Predicate {
                buffer: PRED,
                offset: 8,
                op,
            },
            Cmd12::Dispatch { x: 4, y: 1, z: 1 },
            Cmd12::ExecuteIndirect {
                stride: 12,
                max: 1,
                args: ARGS,
                args_offset: 0,
                count: 0,
                count_offset: 0,
                sig: List::Slice(&[IndirectArg {
                    kind: indirect_arg::DISPATCH,
                    a: 0,
                    b: 0,
                    c: 0,
                }]),
            },
            Cmd12::Predicate {
                buffer: 0,
                offset: 0,
                op: 0,
            },
            Cmd12::Dispatch { x: 1, y: 1, z: 1 },
        ];
        run(
            &dev,
            &queue,
            &res,
            &mut tables,
            &event,
            &reg,
            &cmds,
            serial as u64 + 1,
            false,
        );
        let mut got = [0u8; 4];
        cnt.read(0, &mut got).expect("count");
        let got = u32::from_le_bytes(got);
        let skip = (value == 0) == (op == 0);
        let want = if skip { 1 } else { 4 + 2 + 1 };
        assert_eq!(got, want, "value {value}, op {op}");
        fact += &format!(" value {value} op {op}: {got} groups;");
    }
    println!("{fact} the kernel zeroed or kept the arguments of both indirect forms");
}

/// Occlusion through the visibility buffer: a query across a pass split accumulates (twice
/// one draw's count), a binary query counts too and its ResolveQueryData (the binary kernel)
/// reads 1, also across a split, a query with no draw reads 0 although its slot held garbage,
/// and ResolveQueryData copies the counts.
#[test]
#[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
fn occlusion_queries_count_and_resolve() {
    vmmate_gpulock::gpu_test_guard!();
    if std::env::var_os(CHILD).is_none() {
        return must_pass("d12n::gpu_s5::occlusion_queries_count_and_resolve");
    }
    let Some((dev, queue, res, mut tables, event)) = rig("d12n-s5 occlusion") else {
        return;
    };
    let reg = reg_on(&dev, &res);
    set_kernels(&dev, &reg);
    let _target = render_rig(&dev, &res, &reg);
    let qh = buffer(&dev, &res, &reg, QH, 64, 0);
    qh.write(0, &[0xab; 64]).expect("garbage");
    let dst = buffer(&dev, &res, &reg, DST, 128, 0);
    let (occ, bin) = (query_kind::OCCLUSION, query_kind::BINARY_OCCLUSION);
    let q = |begin: bool, kind: u32, index: u32| {
        if begin {
            Cmd12::BeginQuery {
                heap: QH,
                kind,
                index,
            }
        } else {
            Cmd12::EndQuery {
                heap: QH,
                kind,
                index,
            }
        }
    };
    let mut cmds = setup();
    cmds.extend([
        Cmd12::ClearRtv {
            view: RTV,
            color: [0.0, 0.0, 0.0, 1.0],
            rects: List::Slice(&[]),
        },
        Cmd12::Targets {
            rtvs: List::Slice(&[RTV]),
            dsv: 0,
            flags: 0,
        },
        root([1.0, 0.0, 0.0, 1.0], 0.0),
        q(true, occ, 0),
        draw(),
        Cmd12::Barriers(List::Slice(&[Barrier {
            kind: cmd12::barrier::UAV,
            flags: 0,
            resource: 0,
            after_resource: 0,
            subresource: 0,
            before: 0,
            after: 0,
        }])),
        draw(),
        q(false, occ, 0),
        q(true, bin, 1),
        draw(),
        q(false, bin, 1),
        q(true, occ, 2),
        q(false, occ, 2),
        q(true, occ, 3),
        draw(),
        q(false, occ, 3),
        q(true, bin, 4),
        draw(),
        Cmd12::Barriers(List::Slice(&[Barrier {
            kind: cmd12::barrier::UAV,
            flags: 0,
            resource: 0,
            after_resource: 0,
            subresource: 0,
            before: 0,
            after: 0,
        }])),
        draw(),
        q(false, bin, 4),
        Cmd12::ResolveQuery {
            heap: QH,
            kind: occ,
            first: 0,
            count: 5,
            dst: DST,
            dst_offset: 0,
        },
        Cmd12::ResolveQuery {
            heap: QH,
            kind: bin,
            first: 1,
            count: 4,
            dst: DST,
            dst_offset: 40,
        },
    ]);
    run(
        &dev,
        &queue,
        &res,
        &mut tables,
        &event,
        &reg,
        &cmds,
        1,
        false,
    );
    let got = u64s(&dst, 9);
    assert!(got[3] > 0, "one draw counts samples: {got:?}");
    assert_eq!(got[0], 2 * got[3], "accumulated across the split: {got:?}");
    assert_eq!(got[1], got[3], "a binary query counts: {got:?}");
    assert_eq!(got[2], 0, "zeroed, no draw: {got:?}");
    assert_eq!(got[4], got[0], "a binary query across a split: {got:?}");
    assert_eq!(
        &got[5..9],
        [1, 0, 1, 1],
        "binary resolve of queries 1 to 4: {got:?}"
    );
    println!(
        "FACT d12n-s5 occlusion: split query {} samples = 2 x {}, binary queries count ({} and {} across a split) and resolve to 1 through the binary kernel, empty query 0 (slot zeroed over garbage), counts resolved by copy",
        got[0], got[3], got[1], got[4]
    );
}

/// Timestamps through the job's counter heap: one at the command-buffer level, one in a render
/// encoder, both resolved before ResolveQueryData copies them, one in a compute encoder
/// resolved at the list end; ticks increase.
#[test]
#[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
fn timestamps_resolve_in_order() {
    vmmate_gpulock::gpu_test_guard!();
    if std::env::var_os(CHILD).is_none() {
        return must_pass("d12n::gpu_s5::timestamps_resolve_in_order");
    }
    let Some((dev, queue, res, mut tables, event)) = rig("d12n-s5 timestamps") else {
        return;
    };
    let reg = reg_on(&dev, &res);
    set_kernels(&dev, &reg);
    let _target = render_rig(&dev, &res, &reg);
    let qh = buffer(&dev, &res, &reg, QH, 64, 0);
    let dst = buffer(&dev, &res, &reg, DST, 64, 0);
    let stamp = |index: u32| Cmd12::EndQuery {
        heap: QH,
        kind: query_kind::TIMESTAMP,
        index,
    };
    let mut cmds = setup();
    cmds.extend([
        stamp(0),
        Cmd12::Targets {
            rtvs: List::Slice(&[RTV]),
            dsv: 0,
            flags: 0,
        },
        root([0.0, 1.0, 0.0, 1.0], 0.0),
        draw(),
        stamp(1),
        draw(),
        Cmd12::ResolveQuery {
            heap: QH,
            kind: query_kind::TIMESTAMP,
            first: 0,
            count: 2,
            dst: DST,
            dst_offset: 0,
        },
        stamp(2),
    ]);
    // the stamp sequence again and again (host-side loop): an ordering race between the stamp
    // writes shows up as a run whose values go backwards (review 2026-11-27: 1 of 1 on 5f9a0a9399)
    let runs: u64 = std::env::var("D12N_STAMP_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    let hz = dev.timestamp_frequency();
    let mut backwards = Vec::new();
    for serial in 1..=runs {
        let before = dev.sample_timestamps().1;
        let job = run(
            &dev,
            &queue,
            &res,
            &mut tables,
            &event,
            &reg,
            &cmds,
            serial,
            true,
        );
        let after = dev.sample_timestamps().1;
        let copied = u64s(&dst, 2);
        let heap = u64s(&qh, 3);
        let ticks = job
            .stamp_heap()
            .expect("timestamp heap")
            .resolve(0, 3)
            .expect("CPU resolve");
        let want: Vec<u64> = ticks
            .iter()
            .map(|&t| ticks_ns(t, hz).expect("a 32-bit scale"))
            .collect();
        assert_eq!(
            heap, want,
            "run {serial}: the query heap holds the counter heap's ticks scaled to ns (vmm_ticks after each resolve)"
        );
        assert_eq!(
            copied[..],
            heap[..2],
            "run {serial}: the copy read the scaled values"
        );
        // GetClockCalibration's GPU value comes from sampleTimestamps (S5 glue item 2), in ns,
        // the unit the front reports (1 GHz): ResolveQueryData's values must land in its bracket
        assert!(
            before <= heap[0].min(heap[1]).min(heap[2])
                && heap[0].max(heap[1]).max(heap[2]) <= after,
            "run {serial}: native values {heap:?} outside sampleTimestamps {before}..{after}: native timestamps must stay off"
        );
        let deltas = [
            heap[1] as i64 - heap[0] as i64,
            heap[2] as i64 - heap[1] as i64,
        ];
        println!(
            "FACT d12n-s5 timestamps run {serial}: ns {heap:?} (deltas {deltas:?}), job buffers {}",
            job.buffers()
        );
        if deltas.iter().any(|&d| d < 0) {
            backwards.push((serial, deltas));
        }
    }
    println!(
        "FACT d12n-s5 timestamps: {} of {RUNS} runs went backwards: {backwards:?}",
        backwards.len(),
        RUNS = runs
    );
    assert!(
        backwards.is_empty(),
        "timestamps must be monotonic in list order: {backwards:?}"
    );
}

/// A pass suspended in one list and resumed in the next, in two jobs committed together:
/// one clear, both halves drawn, one store.
#[test]
#[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
fn suspended_pass_resumes_across_jobs() {
    vmmate_gpulock::gpu_test_guard!();
    if std::env::var_os(CHILD).is_none() {
        return must_pass("d12n::gpu_s5::suspended_pass_resumes_across_jobs");
    }
    let Some((dev, queue, res, mut tables, event)) = rig("d12n-s5 suspend") else {
        return;
    };
    let reg = reg_on(&dev, &res);
    let target = render_rig(&dev, &res, &reg);
    let begin = |flags| Cmd12::BeginPass { flags };
    let targets = Cmd12::Targets {
        rtvs: List::Slice(&[RTV]),
        dsv: 0,
        flags: 0,
    };
    let mut first = setup();
    first.extend([
        begin(pass_flags::SUSPENDING),
        targets,
        Cmd12::ClearRtv {
            view: RTV,
            color: [0.0, 0.0, 0.0, 1.0],
            rects: List::Slice(&[]),
        },
        root([1.0, 0.0, 0.0, 1.0], 0.0),
        draw(),
        Cmd12::EndPass,
    ]);
    let mut second = setup();
    second.extend([
        begin(pass_flags::RESUMING),
        targets,
        root([0.0, 1.0, 0.0, 1.0], 1.0),
        draw(),
        Cmd12::EndPass,
    ]);
    let mut lists = [first, second];
    let l = {
        let mut refs: Vec<&mut [Cmd12]> = lists.iter_mut().map(Vec::as_mut_slice).collect();
        links(&reg, &mut refs)
    };
    let mut jobs = Vec::new();
    let mut shape = None;
    for (cmds, link) in lists.iter_mut().zip(l) {
        let link = link.unwrap_or_else(|c| panic!("chain refused: {c:?}"));
        let mut job = Job12::new(&dev, &res, 4).expect("job");
        {
            let (mut enc, pages) = job.encoder(&dev, &res, &mut tables);
            encode_linked(
                &reg,
                &mut cmds[..],
                link,
                &mut shape,
                &mut enc,
                pages,
                &mut NoHooks,
                BarrierMode::Full,
            )
            .unwrap_or_else(|e| panic!("list failed: {e:?}"));
            assert_eq!(enc.error(), None);
        }
        jobs.push(job);
    }
    let [a, b] = &mut jobs[..] else {
        unreachable!("two jobs")
    };
    Job12::commit_chain(&mut [a, b], &queue, &res, 1, None).expect("commit");
    queue.signal_event(&event, 1);
    assert!(event.wait(1, GPU_WAIT), "GPU timeout");
    let px = target.read_all().expect("pixels");
    let (left, right, none) = (
        rgba(&px, 2, H - 3),
        rgba(&px, W / 2 + 2, H - 3),
        rgba(&px, W / 2 - 4, 2),
    );
    assert_eq!(left, [255, 0, 0, 255], "suspended half");
    assert_eq!(right, [0, 255, 0, 255], "resumed half");
    assert_eq!(none, [0, 0, 0, 255], "cleared once");
    println!(
        "FACT d12n-s5 suspend: a pass suspended in job 1 and resumed in job 2, committed in one commit:count:, kept both halves {left:?} {right:?} and the clear {none:?}"
    );
}

/// A COMPUTE queue's native list on the MTL4 queue, ordered with async lane 1 the way the executor
/// does it. Per round a direct-queue buffer (lane 0) waits for a CPU gate and signals the chain;
/// lane 1 waits for the chain (the compute queue's Wait on the direct fence) and signals; a helper
/// thread performs a bounded CPU wait for lane 1's value before committing the native list (stamp,
/// dispatch, stamp, dispatch, stamp) on the MTL4 queue; a later lane-1 buffer waits for the group
/// (the classic gate) and signals again. While the CPU holds the gate nothing past it may run;
/// once released the stamps are monotonic, after the release, and after the previous round's.
#[test]
#[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
fn compute_queue_list_waits_for_a_direct_signal() {
    vmmate_gpulock::gpu_test_guard!();
    if std::env::var_os(CHILD).is_none() {
        return must_pass("d12n::gpu_s5::compute_queue_list_waits_for_a_direct_signal");
    }
    let Some((dev, queue, res, mut tables, event)) = rig("d12n-s5 compute queue") else {
        return;
    };
    let reg = reg_on(&dev, &res);
    set_kernels(&dev, &reg);
    let lib = dev.compile(COUNT_KERNEL).expect("count MSL");
    let count = dev
        .new_compute_pipeline(&lib.function("cs_count").unwrap())
        .expect("count kernel");
    const CSIG: u32 = 3;
    const CPSO: u32 = 4;
    const CNT: u32 = 30;
    const CNT_VA: u64 = 0x10_0000_0000;
    reg.insert(
        CSIG,
        Obj12::RootSig(RootSig12 {
            len: 8,
            params: vec![RootSlot::View { offset: 0 }],
        }),
    );
    reg.insert(
        CPSO,
        Obj12::Compute(ComputePso12 {
            pso: count,
            threads: [1, 1, 1],
            root_sig: CSIG,
            samplers: Default::default(),
        }),
    );
    let cnt = buffer(&dev, &res, &reg, CNT, 256, CNT_VA);
    let qh = buffer(&dev, &res, &reg, QH, 64, 0);
    let stamp = |index: u32| Cmd12::EndQuery {
        heap: QH,
        kind: query_kind::TIMESTAMP,
        index,
    };
    let cmds = [
        Cmd12::SetRootSig {
            bind: Bind::Compute,
            sig: CSIG,
        },
        Cmd12::SetPso { pso: CPSO },
        Cmd12::RootView {
            bind: Bind::Compute,
            param: 0,
            va: CNT_VA,
        },
        stamp(0),
        Cmd12::Dispatch { x: 4, y: 1, z: 1 },
        stamp(1),
        Cmd12::Dispatch { x: 4, y: 1, z: 1 },
        stamp(2),
    ];
    let lane0 = dev.new_queue().expect("lane 0 queue");
    let lane1 = dev.new_queue().expect("lane 1 queue");
    let gate = dev.new_shared_event().expect("CPU gate");
    let chain = dev.new_shared_event().expect("lane 0 chain");
    let l1 = dev.new_shared_event().expect("lane 1 event");
    let classic =
        |q: &mtl::Queue, wait: (&mtl::SharedEvent, u64), signal: (&mtl::SharedEvent, u64)| {
            let mut cb = q.command_buffer();
            assert!(cb.encode_wait_timeout(wait.0, wait.1, 10));
            cb.encode_signal(signal.0, signal.1);
            cb.commit();
        };
    let hold = std::time::Duration::from_millis(30);
    let rounds = 20u64;
    let mut last = 0u64;
    let mut held_ok = 0;
    for r in 1..=rounds {
        // the direct queue's work and Signal, held by the CPU gate
        classic(&lane0, (&gate, r), (&chain, r));
        // the compute queue's Wait on the direct fence, then lane 1's committed tail
        classic(&lane1, (&chain, r), (&l1, 2 * r - 1));
        // lane 1's later work waits for the group (the classic gate) before its signal point
        classic(&lane1, (&event, r), (&l1, 2 * r));
        let mut job = Job12::new(&dev, &res, 4).expect("job");
        job.set_stamps(Some(timestamp_heap(&dev, 16).expect("timestamp heap")))
            .expect("a new job takes a heap");
        {
            let (mut enc, pages) = job.encoder(&dev, &res, &mut tables);
            encode_list(
                &reg,
                &mut cmds.to_vec()[..],
                &mut enc,
                pages,
                &mut NoHooks,
                BarrierMode::Full,
            )
            .unwrap_or_else(|e| panic!("list failed: {e:?}"));
            assert_eq!(enc.error(), None);
        }
        // bounded CPU wait for lane 1 before committing the native list on the MTL4 queue
        let release = std::thread::scope(|s| {
            let commit_job = s.spawn(|| {
                let _pool = mtl::Pool::new();
                assert!(
                    l1.wait(2 * r - 1, GPU_WAIT),
                    "round {r}: GPU timeout waiting for lane 1 before group"
                );
                job.commit(&queue, &res, &event, r, None).expect("commit");
            });
            std::thread::sleep(hold);
            let before = u64s(&cnt, 1)[0] & 0xffff_ffff;
            assert!(
                event.signaled_value() < r && l1.signaled_value() == 2 * (r - 1),
                "round {r}: nothing past the held direct signal may run (group {} lane 1 {})",
                event.signaled_value(),
                l1.signaled_value()
            );
            assert_eq!(
                before,
                8 * (r - 1),
                "round {r}: no dispatch before the signal"
            );
            held_ok += 1;
            let release = dev.sample_timestamps().1;
            gate.signal(r);
            commit_job.join().expect("commit helper");
            release
        });
        assert!(event.wait(r, GPU_WAIT), "round {r}: GPU timeout (group)");
        assert!(
            l1.wait(2 * r, GPU_WAIT),
            "round {r}: GPU timeout (lane 1 after)"
        );
        assert!(
            event.signaled_value() >= r,
            "lane 1's signal point covers the group"
        );
        let heap = u64s(&qh, 3);
        let n = u64s(&cnt, 1)[0] & 0xffff_ffff;
        println!(
            "FACT d12n-s5 compute queue round {r}: ns {heap:?} (release {release}, previous {last}), count {n}"
        );
        assert_eq!(n, 8 * r, "round {r}: both dispatches ran once");
        assert!(
            release <= heap[0] && heap[0] <= heap[1] && heap[1] <= heap[2] && last <= heap[0],
            "round {r}: stamps {heap:?} must be monotonic, after the release {release} and the previous round's {last}"
        );
        last = heap[2];
        drop(job);
    }
    println!(
        "FACT d12n-s5 compute queue: {held_ok} of {rounds} rounds held behind the direct signal, stamps monotonic"
    );
}
