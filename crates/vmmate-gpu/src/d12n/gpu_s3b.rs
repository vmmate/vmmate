//! S3b GPU probe: Metal 4 command buffers
//! encoded on two threads at once (a barrier starts both; their encode phases must overlap),
//! each from its own allocator, committed together in one `commit:count:` while a third thread
//! keeps adding write-combined data pages to the residency set. Each command buffer reads the
//! previous one's output, so the result proves the commit order across both jobs. One data page
//! is written after the last residency commit. Validation is on in the child must_pass starts.
//! Run only under gpu-tests, outside FPS windows:
//! LK_MAX_WAIT=1800 MTL_DEBUG_LAYER=1 scripts/with-lock.sh gpu-tests scripts/nocrash.sh cargo test -p vmmate-gpu --lib -- --test-threads=1 --include-ignored --nocapture d12n::gpu_s3b::

use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::enc::{Enc12, Stages, Visibility};
use super::mtl4::gpu::{CHILD, GPU_WAIT, must_pass, rig};
use super::mtl4::{Job12, Tables12};
use super::root::DataPages;

const KERNEL: &str = "#include <metal_stdlib>
using namespace metal;
kernel void cs_main(device const uint* src [[buffer(0)]], device uint* dst [[buffer(1)]],
                    uint i [[thread_position_in_grid]]) { dst[i] = src[i] + 1u; }
";

/// Command buffers per thread (64 in the commit).
const PER: usize = 32;
/// Words in each command buffer's slot of the output.
const WORDS: usize = 64;
/// Most pages the third thread adds (it must still be adding when the commit returns).
const MAX_ADDS: usize = 4000;

#[test]
#[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
fn two_threads_allocators_commit_together() {
    vmmate_gpulock::gpu_test_guard!();
    if std::env::var_os(CHILD).is_none() {
        return must_pass("d12n::gpu_s3b::two_threads_allocators_commit_together");
    }
    assert_eq!(
        std::env::var("MTL_DEBUG_LAYER").as_deref(),
        Ok("1"),
        "the probe child runs with Metal validation"
    );
    let Some((dev, queue, res, _tables, event)) = rig("d12n-mtl4 s3b") else {
        return;
    };
    let lib = dev.compile(KERNEL).expect("MSL");
    let pso = dev
        .new_compute_pipeline(&lib.function("cs_main").unwrap())
        .expect("compute pipeline");
    let src: Vec<u8> = (0..WORDS as u32)
        .flat_map(|i| (i * 3).to_le_bytes())
        .collect();
    let a = dev.new_buffer_with_bytes(&src).expect("src");
    let dst = dev.new_buffer(2 * PER * WORDS * 4).expect("dst");
    res.add_buffer(&a);
    res.add_buffer(&dst);
    // the last residency commit before the workers: thread 1's data page comes after it
    res.commit();
    let slot = |k: usize| dst.gpu_address() + (k * WORDS * 4) as u64;
    let go = Barrier::new(3);
    let stop = AtomicBool::new(false);
    let adds = AtomicUsize::new(0);
    let encode = |t: usize| -> (Job12, Instant, Instant) {
        let mut tables = Tables12::new(&dev).expect("tables");
        let mut job = Job12::new(&dev, &res, 4).expect("job");
        go.wait();
        let start = Instant::now();
        // thread 1's last buffer reads a data page holding what the slot before it will hold
        let page_src = if t == 1 {
            let words: Vec<u8> = (0..WORDS as u32)
                .flat_map(|i| (i * 3 + 2 * PER as u32 - 1).to_le_bytes())
                .collect();
            Some(job.pages.pages.write(&words, 256).expect("data page"))
        } else {
            None
        };
        let (mut enc, _) = job.encoder(&dev, &res, &mut tables);
        for i in 0..PER {
            let k = t * PER + i;
            enc.begin_buffer();
            enc.use_residency();
            assert!(enc.open_compute());
            enc.queue_barrier(Stages::ALL, Stages::ALL, Visibility::DEVICE);
            enc.set_compute_pso(&pso);
            let from = match page_src {
                Some(p) if i == PER - 1 => p,
                _ if k == 0 => a.gpu_address(),
                _ => slot(k - 1),
            };
            enc.set_address(0, from);
            enc.set_address(1, slot(k));
            enc.dispatch([1, 1, 1], [WORDS as u32, 1, 1]);
            enc.end_encoder();
            enc.end_buffer();
        }
        assert_eq!(enc.error(), None);
        (job, start, Instant::now())
    };
    let (j0, j1, pages, during, commit_us) = std::thread::scope(|s| {
        let adder = s.spawn(|| {
            let mut pages = Vec::new();
            go.wait();
            while !stop.load(Ordering::Acquire) && pages.len() < MAX_ADDS {
                let p = dev.new_write_combined_buffer(4096).expect("page");
                res.add_buffer(&p);
                pages.push(p);
                adds.fetch_add(1, Ordering::AcqRel);
            }
            pages
        });
        let h0 = s.spawn(|| encode(0));
        let h1 = s.spawn(|| encode(1));
        let mut j0 = h0.join().unwrap();
        let mut j1 = h1.join().unwrap();
        let before = adds.load(Ordering::Acquire);
        let t0 = Instant::now();
        Job12::commit_chain(&mut [&mut j0.0, &mut j1.0], &queue, &res, 1, None).expect("commit");
        queue.signal_event(&event, 1);
        let commit_us = t0.elapsed().as_micros();
        let after = adds.load(Ordering::Acquire);
        stop.store(true, Ordering::Release);
        let pages = adder.join().unwrap();
        // it passed the barrier before either encode began and stops only at MAX_ADDS or stop
        assert!(
            after < MAX_ADDS,
            "the page adder was still adding when the commit returned ({before} before, {after} after)"
        );
        (j0, j1, pages, after - before, commit_us)
    });
    assert!(event.wait(1, GPU_WAIT), "GPU timeout");
    let ((_, s0, e0), (_, s1, e1)) = (&j0, &j1);
    let origin = (*s0).min(*s1);
    let us = |t: Instant| t.duration_since(origin).as_micros();
    let overlap = (*e0).min(*e1).saturating_duration_since((*s0).max(*s1));
    assert!(
        overlap > Duration::ZERO,
        "the two encode phases overlap (thread 0 {}..{} us, thread 1 {}..{} us)",
        us(*s0),
        us(*e0),
        us(*s1),
        us(*e1)
    );
    let mut out = vec![0u8; 2 * PER * WORDS * 4];
    dst.read(0, &mut out).expect("read back");
    let got: Vec<u32> = out
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect();
    for (k, chunk) in got.chunks(WORDS).enumerate() {
        let want: Vec<u32> = (0..WORDS as u32).map(|i| i * 3 + k as u32 + 1).collect();
        assert_eq!(
            chunk,
            &want[..],
            "command buffer {k} (each reads the one before)"
        );
    }
    println!(
        "FACT d12n-mtl4 s3b: two threads encoded at once (thread 0 {}..{} us, thread 1 {}..{} us, overlap {} us); 64 command buffers from their two allocators, each reading the one before, ran in order from one commit:count: ({commit_us} us); a data page added after the last residency commit was resident; a third thread added {} write-combined pages to the residency set meanwhile ({during} while commit_chain ran, holding the set's lock)",
        us(*s0),
        us(*e0),
        us(*s1),
        us(*e1),
        overlap.as_micros(),
        pages.len()
    );
    for p in &pages {
        res.remove_buffer(p);
    }
    res.commit();
    drop((j0, j1));
}

/// S6b probe: through the real `Executor` with encode-ahead workers on, a
/// bundle-shaped list (an inlined bundle: the root signature set again, two PSOs alternating,
/// 30 draws) and a predicated list each render once encoded at Execute12 and once encoded ahead
/// by a worker. The two images must match, and the draws must show over the clear. Validation
/// is on in the child.
mod ahead_vs_execute {
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;
    use std::time::{Duration, Instant};

    use vmmate_gpucmd::cmd::{
        ArenaRange, Box3, BufferDesc, ColorAttachment, DepthAttachment, ListRef, LoadAction,
        Texture2DDesc, ViewDesc, ViewKind, present_flags,
    };
    use vmmate_gpucmd::cmd12::{self, Bind, Cmd12};
    use vmmate_gpucmd::{
        Any, Cmd, Consumer, Data, Ext, List, OwnedRing, Producer, hello_flags, tbdrspec,
    };
    use vmmate_metal as mtl;

    use super::super::enc::Raster;
    use super::super::mtl4::gpu::{CHILD, must_pass};
    use super::super::reg::{GfxPso12, Obj12, RootSig12, RootSlot};
    use crate::Executor;

    const W: u32 = 64;
    const H: u32 = 32;
    /// Inserted into Reg12 directly, so below the executor-made ids (Limits::max_id).
    const SIG: u32 = 5;
    const PSO1: u32 = 6;
    const PSO2: u32 = 7;
    const RT: u32 = 10;
    const RTV: u32 = 11;
    const PRED: u32 = 12;
    const QH: u32 = 13;
    /// Where the readback lands in the upload heap.
    const RB: u64 = 1 << 20;

    const SHADER: &str = "#include <metal_stdlib>
using namespace metal;
struct V { float4 pos [[position]]; };
vertex V vs_main(uint vid [[vertex_id]], constant float4 *root [[buffer(0)]]) {
    V o;
    o.pos = float4((vid == 2 ? -0.8 : -1.0) + root[1].x, vid == 1 ? 1.0 : -1.0, 0.0, 1.0);
    return o;
}
fragment float4 ps_one(constant float4 *root [[buffer(0)]]) { return root[0]; }
fragment float4 ps_two(constant float4 *root [[buffer(0)]]) { return root[0].bgra; }
";

    struct Rig {
        _ring: OwnedRing,
        p: Producer,
        c: Consumer,
        ex: Executor,
        heap: Vec<u8>,
    }

    impl Rig {
        fn run(&mut self, cmds: &[Any<'_>]) {
            for c in cmds {
                self.p.try_push(c).expect("ring has room");
            }
            self.p.commit();
            self.ex
                .drain_mut(&mut self.c, &mut self.heap, &mut |_| {})
                .expect("no ring error");
        }

        fn run_with(&mut self, cmds: &[Any<'_>], sink: &mut dyn crate::Sink) {
            for c in cmds {
                self.p.try_push(c).expect("ring has room");
            }
            self.p.commit();
            self.ex
                .drain_with(&mut self.c, &mut self.heap, sink)
                .expect("no ring error");
        }

        /// The render target's pixels after everything sent so far.
        fn pixels(&mut self) -> Vec<u8> {
            let len = (W * H * 4) as usize;
            let fence = self.p.completed_fence() + 1;
            self.run(&[
                Ext::Readback {
                    resource: RT,
                    subresource: 0,
                    src_box: None,
                    offset: RB,
                    len: len as u64,
                    row_pitch: W * 4,
                    depth_pitch: 0,
                }
                .into(),
                Cmd::Fence { value: fence }.into(),
            ]);
            let end = Instant::now() + Duration::from_secs(10);
            while self.p.completed_fence() < fence {
                assert!(Instant::now() < end, "fence {fence} not completed");
                self.run(&[]);
            }
            self.heap[RB as usize..RB as usize + len].to_vec()
        }
    }

    fn arena(cmds: &[Cmd12]) -> Vec<u32> {
        let mut bytes = Vec::new();
        let mut w = cmd12::Writer::new(&mut bytes);
        for c in cmds {
            w.push(c).unwrap_or_else(|e| panic!("{c:?}: {e:?}"));
        }
        bytes
            .chunks(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect()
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

    /// What the front sends before a list's draws: root signature, PSO, topology, viewport,
    /// targets and a clear.
    fn head() -> Vec<Cmd12<'static>> {
        vec![
            Cmd12::SetRootSig {
                bind: Bind::Graphics,
                sig: SIG,
            },
            Cmd12::SetPso { pso: PSO1 },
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
            Cmd12::Targets {
                rtvs: List::Slice(&[RTV]),
                dsv: 0,
                flags: 0,
            },
            Cmd12::ClearRtv {
                view: RTV,
                color: [0.0, 0.2, 0.4, 1.0],
                rects: List::Slice(&[]),
            },
        ]
    }

    /// D3D12Bundles' list with its bundle inlined (native12.rs `record`): the bundle sets the
    /// root signature again, then alternates two PSOs over 30 draws.
    fn bundle_list() -> Vec<Cmd12<'static>> {
        let mut c = head();
        c.extend([
            Cmd12::SetRootSig {
                bind: Bind::Graphics,
                sig: SIG,
            },
            Cmd12::Topology(4),
        ]);
        for i in 0..30u32 {
            c.push(Cmd12::SetPso {
                pso: if i % 2 == 0 { PSO1 } else { PSO2 },
            });
            c.push(root(
                [i as f32 / 30.0, 1.0 - i as f32 / 30.0, 0.5, 1.0],
                i as f32 * 1.8 / 30.0,
            ));
            c.push(draw());
        }
        c
    }

    /// D3D12PredicationQueries' shape: a draw predicated on a buffer, SetPredication(null), an
    /// unpredicated draw, padded past AHEAD_MIN so it can be claimed.
    fn predicated_list(op: u32) -> Vec<Cmd12<'static>> {
        let mut c = head();
        for _ in 0..60 {
            c.push(root([0.0, 0.0, 0.0, 1.0], 0.0));
        }
        c.extend([
            root([1.0, 0.0, 0.0, 1.0], 0.2),
            Cmd12::Predicate {
                buffer: PRED,
                offset: 0,
                op,
            },
            draw(),
            Cmd12::Predicate {
                buffer: 0,
                offset: 0,
                op: 0,
            },
            root([0.0, 1.0, 0.0, 1.0], 1.0),
            draw(),
        ]);
        c
    }

    /// The executor with `workers` encode-ahead workers (`VMMATE_D3D12_MTL4_WORKERS`), its
    /// render target, predicate and query buffers, root signature and two PSOs. None: no Metal 4.
    fn rig(workers: &str) -> Option<Rig> {
        // SAFETY: this child runs this one test, before any executor exists; nothing reads the
        // environment concurrently.
        unsafe {
            std::env::set_var("VMMATE_D3D12_MTL4_HELLO", "1");
            std::env::set_var("VMMATE_D3D12_MTL4_WORKERS", workers);
        }
        let dev = mtl::Device::system_default().expect("Metal device");
        if let Some(why) = dev.mtl4_commands_unavailable() {
            println!("FACT d12n-s6b: skipped, no Metal 4 command buffers: {why}");
            return None;
        }
        let mut ring = OwnedRing::new(1 << 20).unwrap();
        // SAFETY: the ring's memory outlives both ends (kept in the Rig).
        let p = unsafe { Producer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
        // SAFETY: as above.
        let c = unsafe { Consumer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
        let mut rig = Rig {
            _ring: ring,
            p,
            c,
            ex: Executor::new(dev.clone()).expect("executor"),
            heap: vec![0; 2 << 20],
        };
        let flags = rig.ex.gpu_hello().flags;
        assert_ne!(
            flags & hello_flags::D3D12_MTL4,
            0,
            "native lists offered: {flags:#x}"
        );
        assert_eq!(
            flags & hello_flags::D3D12_MTL4_EARLY != 0,
            workers != "0",
            "encode-ahead offered with workers only: {flags:#x}"
        );
        rig.run(&[
            // the native side starts at the first D3D12-native record (Executor::exec_ext12)
            Ext::AllocReset {
                alloc: 999,
                epoch: 1,
                ack: 0,
            }
            .into(),
            Cmd::CreateTexture2D {
                id: RT,
                desc: Texture2DDesc {
                    width: W,
                    height: H,
                    mip_levels: 1,
                    array_size: 1,
                    format: 28,
                    sample_count: 1,
                    bind_flags: 0x28,
                    ..Default::default()
                },
                row_pitch: 0,
                init: Data::None,
            }
            .into(),
            Cmd::CreateView {
                id: RTV,
                kind: ViewKind::RenderTarget,
                desc: ViewDesc {
                    resource: RT,
                    format: 28,
                    dimension: 4,
                    ..Default::default()
                },
            }
            .into(),
            Cmd::CreateBuffer {
                id: QH,
                desc: BufferDesc {
                    size: 256,
                    bind_flags: 0x8 | 0x80,
                    ..Default::default()
                },
                init: Data::None,
            }
            .into(),
            Cmd::CreateBuffer {
                id: PRED,
                desc: BufferDesc {
                    size: 256,
                    bind_flags: 0x8 | 0x80,
                    ..Default::default()
                },
                init: Data::None,
            }
            .into(),
        ]);
        {
            let lib = dev.compile(SHADER).expect("MSL");
            let vs = lib.function("vs_main").unwrap();
            let pso = |ps: &str| {
                dev.new_render_pipeline(&mtl::PipelineDesc {
                    vertex: &vs,
                    fragment: Some(&lib.function(ps).unwrap()),
                    colors: &[Some(mtl::PixelFormat::Rgba8Unorm)],
                    depth: None,
                    blend: &[],
                    alpha_to_coverage: false,
                    samples: 1,
                    input_primitive: None,
                    attributes: &[],
                    layouts: &[],
                })
                .expect("pipeline")
            };
            let reg = rig.ex.n12.as_ref().expect("native side").native.reg();
            reg.insert(
                SIG,
                Obj12::RootSig(RootSig12 {
                    len: 32,
                    params: vec![RootSlot::Consts { offset: 0, num: 8 }],
                }),
            );
            for (id, ps) in [(PSO1, "ps_one"), (PSO2, "ps_two")] {
                reg.insert(
                    id,
                    Obj12::Gfx(GfxPso12 {
                        pso: pso(ps),
                        ds: None,
                        raster: Raster::default(),
                        root_sig: SIG,
                        mesh: None,
                        tess: false,
                        samplers: Default::default(),
                    }),
                );
            }
        }
        Some(rig)
    }

    #[test]
    #[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
    fn ahead_encode_matches_execute() {
        vmmate_gpulock::gpu_test_guard!();
        if std::env::var_os(CHILD).is_none() {
            return must_pass("d12n::gpu_s3b::ahead_vs_execute::ahead_encode_matches_execute");
        }
        let Some(mut rig) = rig("2") else {
            return;
        };
        let words: Vec<AtomicU64> = (0..2).map(|_| AtomicU64::new(0)).collect();
        let word = |i: usize| (&words[i] as *const AtomicU64).expose_provenance() as u64;
        let mut list = 100u32;
        let mut fact = String::from("FACT d12n-s6b ahead:");
        // the predicated rounds: op 0 (EQUAL_ZERO) on a zero buffer skips the first draw, op 1 runs it
        let rounds: [(&str, Vec<Cmd12>); 3] = [
            ("bundle", bundle_list()),
            ("predicated op0", predicated_list(0)),
            ("predicated op1", predicated_list(1)),
        ];
        for (name, cmds) in &rounds {
            let words_of = arena(cmds);
            let mut images = Vec::new();
            for ahead in [false, true] {
                list += 1;
                let side = rig.ex.n12.as_mut().expect("native side");
                side.native.ahead_min = if ahead { 0 } else { u32::MAX };
                let before = side.native.counters().clone();
                let range = ArenaRange {
                    addr: words_of.as_ptr().expose_provenance() as u64,
                    len: (words_of.len() * 4) as u32,
                };
                rig.run(&[Ext::ListClosed {
                    list,
                    generation: 1,
                    alloc: list,
                    n_cmds: cmds.len() as u32,
                    flags: 0,
                    word: word(0),
                    device: word(1),
                    ranges: List::Slice(std::slice::from_ref(&range)),
                }
                .into()]);
                assert!(
                    rig.ex.n12.as_ref().unwrap().native.settle_ahead(),
                    "{name}: the workers settled"
                );
                rig.run(&[Ext::Execute12 {
                    queue: 0,
                    lists: List::Slice(
                        Vec::from([ListRef {
                            list,
                            generation: 1,
                        }])
                        .leak(),
                    ),
                }
                .into()]);
                let px = rig.pixels();
                let after = rig.ex.n12.as_ref().unwrap().native.counters().clone();
                assert_eq!(
                    after.native,
                    before.native + 1,
                    "{name} (ahead {ahead}): native"
                );
                assert_eq!(
                    after.lost, before.lost,
                    "{name} (ahead {ahead}): nothing lost"
                );
                assert_eq!(
                    after.early,
                    before.early + u64::from(ahead),
                    "{name}: encoded ahead exactly when claimed (ahead {ahead})"
                );
                images.push(px);
            }
            let clear = [0u8, 51, 102, 255];
            let drawn = images[0].chunks(4).filter(|p| *p != clear).count();
            assert!(
                drawn > 0,
                "{name}: the draws show over the clear at Execute12"
            );
            let differ = images[0]
                .chunks(4)
                .zip(images[1].chunks(4))
                .filter(|(a, b)| a != b)
                .count();
            let c = rig.ex.n12.as_ref().unwrap().native.counters().clone();
            let ahead_clear = images[1].chunks(4).filter(|p| *p == clear).count();
            assert_eq!(
                differ, 0,
                "{name}: the ahead encode drew what the Execute12 encode drew ({drawn} drawn pixels at Execute12, {ahead_clear} clear ahead; gate_expired {} lost {:?})",
                c.gate_expired, c.lost
            );
            fact += &format!(" {name}: {drawn} drawn pixels, identical ahead;");
        }
        println!("{fact}");
        // the producer's memory (arenas, words) outlives every group: wait for the GPU first
        let _ = rig.pixels();
    }

    /// D3D12PredicationQueries' frame loop (26 records a list, never claimed): two allocators in
    /// turn, each frame clears, draws a quad predicated on the last frame's binary occlusion
    /// result (EQUAL_ZERO), SetPredication(null), an unpredicated quad, then the occlusion query
    /// (a quad drawn in the clear colour, never occluded) and its ResolveQueryData into the
    /// predicate buffer. After `FRAMES` frames the unpredicated
    /// quad must show, and the predicated one too (the query draw is never occluded).
    fn predication_loop(workers: &str) {
        const FRAMES: u32 = 600;
        let Some(mut rig) = rig(workers) else {
            return;
        };
        let words: Vec<AtomicU64> = (0..3).map(|_| AtomicU64::new(0)).collect();
        let word = |i: usize| (&words[i] as *const AtomicU64).expose_provenance() as u64;
        let clear = [0.0, 0.2, 0.4, 1.0];
        let mut cmds = head();
        cmds.extend([
            Cmd12::Topology(5),
            root([1.0, 0.0, 0.0, 1.0], 0.1),
            Cmd12::Predicate {
                buffer: PRED,
                offset: 0,
                op: 0,
            },
            draw(),
            Cmd12::Predicate {
                buffer: 0,
                offset: 0,
                op: 0,
            },
            root([0.0, 1.0, 0.0, 1.0], 1.2),
            draw(),
            root(clear, 0.6),
            Cmd12::BeginQuery {
                heap: QH,
                kind: 1,
                index: 0,
            },
            draw(),
            Cmd12::EndQuery {
                heap: QH,
                kind: 1,
                index: 0,
            },
            Cmd12::ResolveQuery {
                heap: QH,
                kind: 1,
                first: 0,
                count: 1,
                dst: PRED,
                dst_offset: 0,
            },
        ]);
        let a = arena(&cmds);
        let range = ArenaRange {
            addr: a.as_ptr().expose_provenance() as u64,
            len: (a.len() * 4) as u32,
        };
        let before = rig
            .ex
            .n12
            .as_ref()
            .expect("native side")
            .native
            .counters()
            .clone();
        for f in 0..FRAMES {
            let (list, alloc) = (200 + f % 2, 300 + f % 2);
            let generation = f / 2 + 1;
            let mut recs: Vec<Any> = Vec::new();
            if f >= 2 {
                recs.push(
                    Ext::AllocReset {
                        alloc,
                        epoch: u64::from(generation),
                        ack: 0,
                    }
                    .into(),
                );
            }
            recs.push(
                Ext::ListClosed {
                    list,
                    generation,
                    alloc,
                    n_cmds: cmds.len() as u32,
                    flags: 0,
                    word: word(f as usize % 2),
                    device: word(2),
                    ranges: List::Slice(std::slice::from_ref(&range)),
                }
                .into(),
            );
            recs.push(
                Ext::Execute12 {
                    queue: 0,
                    lists: List::Slice(Vec::from([ListRef { list, generation }]).leak()),
                }
                .into(),
            );
            rig.run(&recs);
            if f % 2 == 1 {
                // the sample's two frames in flight: wait for the frame before last
                let _ = rig.pixels();
            }
        }
        let px = rig.pixels();
        let after = rig.ex.n12.as_ref().unwrap().native.counters().clone();
        let at = |x: u32| {
            let i = ((H - 2) * W + x) as usize * 4;
            [px[i], px[i + 1], px[i + 2], px[i + 3]]
        };
        let (far, near) = (at(6), at(41));
        println!(
            "FACT d12n-s6b predication loop (workers {workers}): {FRAMES} frames, native {} early {} lost {:?}; predicated quad {far:?}, unpredicated quad {near:?}",
            after.native - before.native,
            after.early - before.early,
            after.lost
        );
        assert_eq!(after.lost, before.lost, "no list lost (workers {workers})");
        assert_eq!(
            after.gate_expired, before.gate_expired,
            "a readback's sync waits for the group (workers {workers})"
        );
        assert_eq!(
            after.native - before.native,
            u64::from(FRAMES),
            "every frame native"
        );
        assert_eq!(
            after.early, before.early,
            "26-record lists are never claimed"
        );
        assert_eq!(
            near,
            [0, 255, 0, 255],
            "the unpredicated quad shows (workers {workers})"
        );
        assert_eq!(
            far,
            [255, 0, 0, 255],
            "the predicated quad shows (workers {workers})"
        );
    }

    #[test]
    #[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
    fn predication_loop_with_a_worker() {
        vmmate_gpulock::gpu_test_guard!();
        if std::env::var_os(CHILD).is_none() {
            return must_pass("d12n::gpu_s3b::ahead_vs_execute::predication_loop_with_a_worker");
        }
        predication_loop("1");
    }

    #[test]
    #[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
    fn predication_loop_without_workers() {
        vmmate_gpulock::gpu_test_guard!();
        if std::env::var_os(CHILD).is_none() {
            return must_pass("d12n::gpu_s3b::ahead_vs_execute::predication_loop_without_workers");
        }
        predication_loop("0");
    }

    /// The DGS capture's shape (its readback list replays: `list fallback (cpu-copy)`): a native
    /// group renders the back buffer, then a classic GPU copy of it into app memory
    /// (`ReadbackMemory`) and a Fence follow in the same drain, with no app wait between. A
    /// classic buffer held for a CPU-signalled event comes before the group, which blocks this
    /// thread until another one signals. The copy must read the group's pixels (the classic
    /// gate), never the image the target held before.
    #[test]
    #[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
    fn a_held_group_orders_the_classic_readback_after_it() {
        vmmate_gpulock::gpu_test_guard!();
        if std::env::var_os(CHILD).is_none() {
            return must_pass(
                "d12n::gpu_s3b::ahead_vs_execute::a_held_group_orders_the_classic_readback_after_it",
            );
        }
        let Some(mut rig) = rig("0") else {
            return;
        };
        let words: Vec<AtomicU64> = (0..2).map(|_| AtomicU64::new(0)).collect();
        let word = |i: usize| (&words[i] as *const AtomicU64).expose_provenance() as u64;
        let (bundle, pred) = (arena(&bundle_list()), arena(&predicated_list(1)));
        let n_bundle = bundle_list().len() as u32;
        let n_pred = predicated_list(1).len() as u32;
        let exec = |list: u32, words_of: &[u32], n_cmds: u32| -> [Any<'static>; 2] {
            let range = ArenaRange {
                addr: words_of.as_ptr().expose_provenance() as u64,
                len: (words_of.len() * 4) as u32,
            };
            [
                Ext::ListClosed {
                    list,
                    generation: 1,
                    alloc: list,
                    n_cmds,
                    flags: 0,
                    word: word(0),
                    device: word(1),
                    ranges: List::Slice(Vec::from([range]).leak()),
                }
                .into(),
                Ext::Execute12 {
                    queue: 0,
                    lists: List::Slice(
                        Vec::from([ListRef {
                            list,
                            generation: 1,
                        }])
                        .leak(),
                    ),
                }
                .into(),
            ]
        };
        rig.run(&exec(500, &bundle, n_bundle));
        let want = rig.pixels();
        rig.run(&exec(501, &pred, n_pred));
        let before = rig.pixels();
        assert_ne!(want, before, "the two lists draw different images");
        let len = (W * H * 4) as usize;
        let layout = std::alloc::Layout::from_size_align(1 << 14, 1 << 14).expect("layout");
        // SAFETY: a non-zero size.
        let mem = unsafe { std::alloc::alloc_zeroed(layout) };
        assert!(!mem.is_null(), "readback memory");
        let hold = rig.ex.device.new_shared_event().expect("event");
        assert!(
            rig.ex.main_buffer().encode_wait_timeout(&hold, 1, 5),
            "the hold encoded"
        );
        let fence = rig.p.completed_fence() + 1;
        let [closed, execute] = exec(502, &bundle, n_bundle);
        let h = hold.retained();
        let opener = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            let at = Instant::now();
            h.signal(1);
            at
        });
        rig.run(&[
            closed,
            execute,
            Ext::ReadbackMemory {
                resource: RT,
                subresource: 0,
                src_box: None,
                addr: mem.expose_provenance() as u64,
                len: 1 << 14,
                row_pitch: W * 4,
                depth_pitch: 0,
            }
            .into(),
            Cmd::Fence { value: fence }.into(),
        ]);
        let back = Instant::now();
        assert!(
            back >= opener.join().expect("opener thread"),
            "the group did not wait behind the hold"
        );
        let end = back + Duration::from_secs(10);
        while rig.p.completed_fence() < fence {
            assert!(Instant::now() < end, "fence {fence} not completed");
            rig.run(&[]);
        }
        // SAFETY: `len` <= the allocation; the GPU copy finished before the fence.
        let got = unsafe { std::slice::from_raw_parts(mem, len) }.to_vec();
        let c = rig.ex.n12.as_ref().unwrap().native.counters().clone();
        let stale = got
            .chunks(4)
            .zip(before.chunks(4))
            .filter(|(a, b)| a == b)
            .count();
        let differ = got
            .chunks(4)
            .zip(want.chunks(4))
            .filter(|(a, b)| a != b)
            .count();
        println!(
            "FACT d12n-s6c held group: classic readback after a group held 100 ms: {differ} of {} pixels differ from the group's image ({stale} equal the previous image); gate_timeouts {} gate_expired {}",
            W * H,
            c.gate_timeouts,
            c.gate_expired
        );
        let _ = rig.pixels();
        // SAFETY: allocated above with `layout`; the GPU is done with it (fence, then a sync).
        unsafe { std::alloc::dealloc(mem, layout) };
        assert_eq!(differ, 0, "the readback holds the held group's image");
    }

    /// What the classic TBDR speculation does to a depth target it learned is transient
    /// (`VMMATE_TBDR_SPEC` on: its own storage made `Purgeable::Empty`), when a native group
    /// then clears that target and depth-tests its draws: the D12N-DGS3 uniform-clear frames.
    #[test]
    #[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
    fn a_purged_depth_target_under_a_native_group() {
        vmmate_gpulock::gpu_test_guard!();
        if std::env::var_os(CHILD).is_none() {
            return must_pass(
                "d12n::gpu_s3b::ahead_vs_execute::a_purged_depth_target_under_a_native_group",
            );
        }
        const DS: u32 = 14;
        const DSV: u32 = 15;
        const PSO3: u32 = 8;
        let Some(mut rig) = rig("0") else {
            return;
        };
        rig.run(&[
            Cmd::CreateTexture2D {
                id: DS,
                desc: Texture2DDesc {
                    width: W,
                    height: H,
                    mip_levels: 1,
                    array_size: 1,
                    format: 40,
                    sample_count: 1,
                    bind_flags: 0x40,
                    ..Default::default()
                },
                row_pitch: 0,
                init: Data::None,
            }
            .into(),
            Cmd::CreateView {
                id: DSV,
                kind: ViewKind::DepthStencil,
                desc: ViewDesc {
                    resource: DS,
                    format: 40,
                    dimension: 3,
                    ..Default::default()
                },
            }
            .into(),
        ]);
        {
            let dev = rig.ex.device.clone();
            let lib = dev.compile(SHADER).expect("MSL");
            let pso = dev
                .new_render_pipeline(&mtl::PipelineDesc {
                    vertex: &lib.function("vs_main").unwrap(),
                    fragment: Some(&lib.function("ps_one").unwrap()),
                    colors: &[Some(mtl::PixelFormat::Rgba8Unorm)],
                    depth: Some(mtl::PixelFormat::Depth32Float),
                    blend: &[],
                    alpha_to_coverage: false,
                    samples: 1,
                    input_primitive: None,
                    attributes: &[],
                    layouts: &[],
                })
                .expect("pipeline");
            let ds = dev
                .new_depth_stencil_state(&mtl::DepthStencilDesc {
                    depth_compare: mtl::CompareFunction::Less,
                    depth_write: true,
                    stencil: None,
                })
                .expect("depth state");
            rig.ex
                .n12
                .as_ref()
                .expect("native side")
                .native
                .reg()
                .insert(
                    PSO3,
                    Obj12::Gfx(GfxPso12 {
                        pso,
                        ds: Some(std::sync::Arc::new(ds)),
                        raster: Raster::default(),
                        root_sig: SIG,
                        mesh: None,
                        tess: false,
                        samplers: Default::default(),
                    }),
                );
        }
        let mut cmds = head();
        cmds.extend([
            Cmd12::SetPso { pso: PSO3 },
            Cmd12::Targets {
                rtvs: List::Slice(&[RTV]),
                dsv: DSV,
                flags: 0,
            },
            Cmd12::ClearDsv {
                view: DSV,
                flags: 1,
                depth: 1.0,
                stencil: 0,
                rects: List::Slice(&[]),
            },
            root([1.0, 0.0, 0.0, 1.0], 0.5),
            draw(),
        ]);
        let words_of = arena(&cmds);
        let words: Vec<AtomicU64> = (0..2).map(|_| AtomicU64::new(0)).collect();
        let word = |i: usize| (&words[i] as *const AtomicU64).expose_provenance() as u64;
        let clear = [0u8, 51, 102, 255];
        let frame = |rig: &mut Rig, list: u32| {
            let range = ArenaRange {
                addr: words_of.as_ptr().expose_provenance() as u64,
                len: (words_of.len() * 4) as u32,
            };
            rig.run(&[
                Ext::ListClosed {
                    list,
                    generation: 1,
                    alloc: list,
                    n_cmds: cmds.len() as u32,
                    flags: 0,
                    word: word(0),
                    device: word(1),
                    ranges: List::Slice(Vec::from([range]).leak()),
                }
                .into(),
                Ext::Execute12 {
                    queue: 0,
                    lists: List::Slice(
                        Vec::from([ListRef {
                            list,
                            generation: 1,
                        }])
                        .leak(),
                    ),
                }
                .into(),
            ]);
            rig.pixels().chunks(4).filter(|p| *p != clear).count()
        };
        let before = frame(&mut rig, 600);
        let depth = match rig.ex.objects.get(&DS) {
            Some(crate::Object::Texture(t, _)) => t.clone(),
            _ => panic!("depth texture"),
        };
        let prev = depth.set_purgeable(mtl::Purgeable::Empty);
        let after: Vec<usize> = (601..605).map(|l| frame(&mut rig, l)).collect();
        let c = rig.ex.n12.as_ref().unwrap().native.counters().clone();
        println!(
            "FACT d12n-s6c purged depth: drawn {before} pixels with the depth target resident; after Purgeable::Empty (was {prev:?}, purged {}): drawn {after:?}; native {} lost {:?}",
            depth.purged(),
            c.native,
            c.lost
        );
        assert!(before > 0, "the depth-tested draw shows");
        assert!(
            after.iter().all(|&a| a == before),
            "a purged depth target still takes the native group's clear and draws"
        );
    }

    #[test]
    #[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
    fn a_dontcare_classic_store_then_native_load() {
        vmmate_gpulock::gpu_test_guard!();
        if std::env::var_os(CHILD).is_none() {
            return must_pass(
                "d12n::gpu_s3b::ahead_vs_execute::a_dontcare_classic_store_then_native_load",
            );
        }
        const DUMMY: u32 = 16;
        const REPS: usize = 4;
        let Some(mut rig) = rig("0") else {
            return;
        };
        rig.ex.set_passopt(true);
        rig.run(&[Cmd::CreateTexture2D {
            id: DUMMY,
            desc: Texture2DDesc {
                width: 4,
                height: 4,
                mip_levels: 1,
                array_size: 1,
                format: 28,
                sample_count: 1,
                bind_flags: 0x20,
                ..Default::default()
            },
            row_pitch: 0,
            init: Data::None,
        }
        .into()]);
        let mut cmds = head();
        assert!(matches!(cmds.pop(), Some(Cmd12::ClearRtv { .. })));
        cmds.extend([root([1.0, 0.0, 0.0, 1.0], 0.5), draw()]);
        let words_of = arena(&cmds);
        let words: Vec<AtomicU64> = (0..2).map(|_| AtomicU64::new(0)).collect();
        let word = |i: usize| (&words[i] as *const AtomicU64).expose_provenance() as u64;
        let att_prev = [ColorAttachment {
            rtv: RTV,
            load: LoadAction::Clear,
            clear: [0.0, 1.0, 0.0, 1.0],
        }];
        let att_a = [ColorAttachment {
            rtv: RTV,
            load: LoadAction::Clear,
            clear: [0.0, 0.2, 0.4, 1.0],
        }];
        let color_prev = [0u8, 255, 0, 255];
        let color_a = [0u8, 51, 102, 255];
        let color_b = [255u8, 0, 0, 255];
        rig.ex.set_tbdr_spec(tbdrspec::Mode::Off);
        let range0 = [ArenaRange {
            addr: words_of.as_ptr().expose_provenance() as u64,
            len: (words_of.len() * 4) as u32,
        }];
        let list_ref0 = [ListRef {
            list: 700,
            generation: 1,
        }];
        rig.run(&[
            Cmd::BeginPass {
                colors: List::Slice(&att_a),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::EndPass.into(),
        ]);
        rig.run(&[
            Ext::ListClosed {
                list: 700,
                generation: 1,
                alloc: 700,
                n_cmds: cmds.len() as u32,
                flags: 0,
                word: word(0),
                device: word(1),
                ranges: List::Slice(&range0),
            }
            .into(),
            Ext::Execute12 {
                queue: 0,
                lists: List::Slice(&list_ref0),
            }
            .into(),
        ]);
        let ref_px = rig.pixels();
        let mask: Vec<bool> = ref_px.chunks(4).map(|p| p == color_b).collect();
        let drawn_want = mask.iter().filter(|&&m| m).count();
        let outside_want = (W * H) as usize - drawn_want;
        assert!(
            drawn_want > 0 && outside_want > 0,
            "partial drawn region: {drawn_want} of {}",
            W * H
        );
        let mut list = 700u32;
        let mut take = |rig: &mut Rig, same_batch: bool| {
            let mut drawn = [0usize; REPS];
            let mut outside_prev = [0usize; REPS];
            let mut outside_other = [0usize; REPS];
            let mut clear_total = [0usize; REPS];
            let mut spec_stores = [0u64; REPS];
            let mut revived = [0u64; REPS];
            let mut misses = [0u64; REPS];
            for r in 0..REPS {
                rig.ex.set_tbdr_spec(tbdrspec::Mode::On);
                for _ in 0..tbdrspec::MIN_STREAK {
                    rig.run(&[
                        Cmd::BeginPass {
                            colors: List::Slice(&att_prev),
                            depth: DepthAttachment::default(),
                        }
                        .into(),
                        Cmd::EndPass.into(),
                        Cmd::Present {
                            texture: DUMMY,
                            hwnd: 1,
                            sync_interval: 0,
                            flags: 0,
                        }
                        .into(),
                    ]);
                }
                let _ = rig.ex.tbdr_spec_stats();
                let before = rig.ex.n12.as_ref().unwrap().native.counters().clone();
                list += 1;
                let range = [ArenaRange {
                    addr: words_of.as_ptr().expose_provenance() as u64,
                    len: (words_of.len() * 4) as u32,
                }];
                let list_ref = [ListRef {
                    list,
                    generation: 1,
                }];
                let begin: Any<'_> = Cmd::BeginPass {
                    colors: List::Slice(&att_a),
                    depth: DepthAttachment::default(),
                }
                .into();
                let end: Any<'_> = Cmd::EndPass.into();
                let closed: Any<'_> = Ext::ListClosed {
                    list,
                    generation: 1,
                    alloc: list,
                    n_cmds: cmds.len() as u32,
                    flags: 0,
                    word: word(0),
                    device: word(1),
                    ranges: List::Slice(&range),
                }
                .into();
                let execute: Any<'_> = Ext::Execute12 {
                    queue: 0,
                    lists: List::Slice(&list_ref),
                }
                .into();
                if same_batch {
                    rig.run(&[begin, end, closed, execute]);
                } else {
                    rig.run(&[begin, end]);
                    rig.run(&[closed, execute]);
                }
                let spec = rig.ex.tbdr_spec_stats();
                let px = rig.pixels();
                let after_read = rig.ex.tbdr_spec_stats();
                let after = rig.ex.n12.as_ref().unwrap().native.counters().clone();
                assert_eq!(
                    after.native,
                    before.native + 1,
                    "native group ran (same_batch {same_batch}, rep {r})"
                );
                assert_eq!(
                    after.lost, before.lost,
                    "no list lost (same_batch {same_batch}, rep {r})"
                );
                spec_stores[r] = spec.spec_stores;
                revived[r] = spec.revived;
                misses[r] = after_read.misses;
                for (p, &in_draw) in px.chunks(4).zip(&mask) {
                    if p == color_a {
                        clear_total[r] += 1;
                    }
                    if in_draw {
                        if p == color_b {
                            drawn[r] += 1;
                        }
                    } else if p == color_prev {
                        outside_prev[r] += 1;
                    } else if p != color_a {
                        outside_other[r] += 1;
                    }
                }
            }
            (
                drawn,
                outside_prev,
                outside_other,
                clear_total,
                spec_stores,
                revived,
                misses,
            )
        };
        let (sep_b, sep_prev, sep_other, sep_clear, sep_spec, sep_rev, sep_miss) =
            take(&mut rig, false);
        let (bat_b, bat_prev, bat_other, bat_clear, bat_spec, bat_rev, bat_miss) =
            take(&mut rig, true);
        let c = rig.ex.n12.as_ref().unwrap().native.counters().clone();
        println!(
            "FACT d12n-s6c dontcare: mechanism=tbdr-spec(spec_apply); target={W}x{H} drawn_region={drawn_want} outside_region={outside_want}; separate drawn_b={sep_b:?} outside_prev={sep_prev:?} outside_other={sep_other:?} clear_a={sep_clear:?} spec_stores={sep_spec:?} revived={sep_rev:?} read_misses={sep_miss:?}; same_batch drawn_b={bat_b:?} outside_prev={bat_prev:?} outside_other={bat_other:?} clear_a={bat_clear:?} spec_stores={bat_spec:?} revived={bat_rev:?} read_misses={bat_miss:?}; native={} lost={:?}",
            c.native, c.lost
        );
        assert!(
            sep_b.iter().all(|&n| n == drawn_want),
            "separate: drawn region is fully B (want {drawn_want}, got {sep_b:?})"
        );
        assert!(
            bat_b.iter().all(|&n| n == drawn_want),
            "same_batch: drawn region is fully B (want {drawn_want}, got {bat_b:?})"
        );
        assert!(
            sep_clear
                .iter()
                .chain(&bat_clear)
                .all(|&n| n == outside_want),
            "the classic clear survives outside the native draw (want {outside_want}, separate {sep_clear:?}, same_batch {bat_clear:?})"
        );
    }

    const S6C_DUMMY: u32 = 16;
    const S6C_MSAA: u32 = 18;
    const S6C_MSAA_RTV: u32 = 19;
    const S6C_LIST: u32 = 800;

    struct S6cOutcome {
        spec: tbdrspec::Stats,
        got_a: usize,
        got_prev: usize,
        got_other: usize,
        c: super::super::host::Counters12,
    }

    fn s6c_rig(label: &str) -> Option<Rig> {
        // SAFETY: this child runs this one test, before any executor exists; nothing reads the
        // environment concurrently.
        unsafe {
            std::env::set_var("VMMATE_D3D12_MTL4_HELLO", "1");
            std::env::set_var("VMMATE_D3D12_MTL4_WORKERS", "0");
            std::env::set_var("VMMATE_TBDR_SPEC", "1");
        }
        let dev = mtl::Device::system_default().expect("Metal device");
        if let Some(why) = dev.mtl4_commands_unavailable() {
            println!("FACT {label}: skipped, no Metal 4 command buffers: {why}");
            return None;
        }
        let mut ring = OwnedRing::new(1 << 20).unwrap();
        // SAFETY: the ring's memory outlives both ends (kept in the Rig).
        let p = unsafe { Producer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
        // SAFETY: as above.
        let c = unsafe { Consumer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
        let mut rig = Rig {
            _ring: ring,
            p,
            c,
            ex: Executor::new(dev).expect("executor"),
            heap: vec![0; 2 << 20],
        };
        let flags = rig.ex.gpu_hello().flags;
        assert_ne!(
            flags & hello_flags::D3D12_MTL4,
            0,
            "native lists offered: {flags:#x}"
        );
        assert!(
            rig.ex.n12.is_none(),
            "native side must not be active before the first 1.39 record"
        );
        rig.ex.set_passopt(true);
        Some(rig)
    }

    fn s6c_warm(rig: &mut Rig) -> tbdrspec::Stats {
        rig.run(&[
            Cmd::CreateTexture2D {
                id: RT,
                desc: Texture2DDesc {
                    width: W,
                    height: H,
                    mip_levels: 1,
                    array_size: 1,
                    format: 28,
                    sample_count: 1,
                    bind_flags: 0x28,
                    ..Default::default()
                },
                row_pitch: 0,
                init: Data::None,
            }
            .into(),
            Cmd::CreateView {
                id: RTV,
                kind: ViewKind::RenderTarget,
                desc: ViewDesc {
                    resource: RT,
                    format: 28,
                    dimension: 4,
                    ..Default::default()
                },
            }
            .into(),
            Cmd::CreateTexture2D {
                id: S6C_MSAA,
                desc: Texture2DDesc {
                    width: W,
                    height: H,
                    mip_levels: 1,
                    array_size: 1,
                    format: 28,
                    sample_count: 4,
                    bind_flags: 0x20,
                    ..Default::default()
                },
                row_pitch: 0,
                init: Data::None,
            }
            .into(),
            Cmd::CreateView {
                id: S6C_MSAA_RTV,
                kind: ViewKind::RenderTarget,
                desc: ViewDesc {
                    resource: S6C_MSAA,
                    format: 28,
                    dimension: 6,
                    ..Default::default()
                },
            }
            .into(),
            Cmd::CreateTexture2D {
                id: S6C_DUMMY,
                desc: Texture2DDesc {
                    width: 4,
                    height: 4,
                    mip_levels: 1,
                    array_size: 1,
                    format: 28,
                    sample_count: 1,
                    bind_flags: 0x20,
                    ..Default::default()
                },
                row_pitch: 0,
                init: Data::None,
            }
            .into(),
        ]);
        let att_rt = [ColorAttachment {
            rtv: RTV,
            load: LoadAction::Clear,
            clear: [1.0, 0.0, 0.0, 1.0],
        }];
        let att_prev = [ColorAttachment {
            rtv: S6C_MSAA_RTV,
            load: LoadAction::Clear,
            clear: [0.0, 1.0, 0.0, 1.0],
        }];
        rig.run(&[
            Cmd::BeginPass {
                colors: List::Slice(&att_rt),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::EndPass.into(),
        ]);
        for _ in 0..tbdrspec::MIN_TRANSIENT {
            rig.run(&[
                Cmd::BeginPass {
                    colors: List::Slice(&att_prev),
                    depth: DepthAttachment::default(),
                }
                .into(),
                Cmd::EndPass.into(),
                Cmd::Present {
                    texture: S6C_DUMMY,
                    hwnd: 1,
                    sync_interval: 0,
                    flags: 0,
                }
                .into(),
            ]);
        }
        rig.ex.tbdr_spec_stats()
    }

    fn s6c_clear_and_resolve(rig: &mut Rig) -> S6cOutcome {
        let att_a = [ColorAttachment {
            rtv: S6C_MSAA_RTV,
            load: LoadAction::Clear,
            clear: [0.0, 0.2, 0.4, 1.0],
        }];
        let color_prev = [0u8, 255, 0, 255];
        let color_a = [0u8, 51, 102, 255];
        let cmds = [Cmd12::Resolve {
            dst: RT,
            dst_sub: 0,
            src: S6C_MSAA,
            src_sub: 0,
            format: 28,
        }];
        let words_of = arena(&cmds);
        let words: Vec<AtomicU64> = (0..2).map(|_| AtomicU64::new(0)).collect();
        let word = |i: usize| (&words[i] as *const AtomicU64).expose_provenance() as u64;
        let range = [ArenaRange {
            addr: words_of.as_ptr().expose_provenance() as u64,
            len: (words_of.len() * 4) as u32,
        }];
        let list_ref = [ListRef {
            list: S6C_LIST,
            generation: 1,
        }];
        rig.run(&[
            Cmd::BeginPass {
                colors: List::Slice(&att_a),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::EndPass.into(),
            Ext::ListClosed {
                list: S6C_LIST,
                generation: 1,
                alloc: S6C_LIST,
                n_cmds: cmds.len() as u32,
                flags: 0,
                word: word(0),
                device: word(1),
                ranges: List::Slice(&range),
            }
            .into(),
            Ext::Execute12 {
                queue: 0,
                lists: List::Slice(&list_ref),
            }
            .into(),
        ]);
        let spec = rig.ex.tbdr_spec_stats();
        let px = rig.pixels();
        let c = rig
            .ex
            .n12
            .as_ref()
            .expect("native side")
            .native
            .counters()
            .clone();
        let mut got_a = 0usize;
        let mut got_prev = 0usize;
        let mut got_other = 0usize;
        for p in px.chunks(4) {
            if p == color_a {
                got_a += 1;
            } else if p == color_prev {
                got_prev += 1;
            } else {
                got_other += 1;
            }
        }
        S6cOutcome {
            spec,
            got_a,
            got_prev,
            got_other,
            c,
        }
    }

    /// Safety-net probe for late native activation while a classic render encoder lingers on a
    /// memoryless stand-in (a ring that renders classically before its first 1.39 record): TB2
    /// promotes a 4x MSAA colour target to transient, opens a memoryless stand-in, and then the
    /// first 1.39 records activate the native side mid-pass. Content loss is expected there;
    /// `spec_stop_n12` must detect and count it (`spec_late == 1`).
    #[test]
    #[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
    fn a_late_activation_under_a_memoryless_standin() {
        vmmate_gpulock::gpu_test_guard!();
        if std::env::var_os(CHILD).is_none() {
            return must_pass(
                "d12n::gpu_s3b::ahead_vs_execute::a_late_activation_under_a_memoryless_standin",
            );
        }
        let Some(mut rig) = s6c_rig("d12n-s6c late activation (safety net)") else {
            return;
        };
        let warm = s6c_warm(&mut rig);
        assert!(
            rig.ex.n12.is_none(),
            "native side still inactive after TB2 warming"
        );
        let S6cOutcome {
            spec,
            got_a,
            got_prev,
            got_other,
            c,
        } = s6c_clear_and_resolve(&mut rig);
        let total = (W * H) as usize;
        println!(
            "FACT d12n-s6c late activation (safety net): target={W}x{H}x4msaa total={total} got_a={got_a} got_prev={got_prev} got_other={got_other}; warm(transients={} spec_stores={} memoryless={}) pass(spec_stores={} memoryless={} revived={}); native={} resolve_passes={} spec_late={} lost={:?}",
            warm.transients,
            warm.spec_stores,
            warm.memoryless,
            spec.spec_stores,
            spec.memoryless,
            spec.revived,
            c.native,
            c.stats.resolve_passes,
            c.spec_late,
            c.lost
        );
        assert_eq!(c.native, 1, "native resolve list ran");
        assert_eq!(c.stats.resolve_passes, 1, "native resolve pass ran");
        assert!(c.lost.is_empty(), "no native list lost: {:?}", c.lost);
        assert_eq!(
            c.spec_late, 1,
            "late activation under memoryless stand-in detected and counted"
        );
    }

    /// A D3D12 device sends a no-op `Ext::Va12` at creation before any other work, activating
    /// the native side before the first classic pass: TB2 never speculates or attaches
    /// memoryless stand-ins, `spec_late` stays 0, and colour A survives into the native resolve.
    #[test]
    #[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
    fn a_d3d12_device_activates_before_its_first_pass() {
        vmmate_gpulock::gpu_test_guard!();
        if std::env::var_os(CHILD).is_none() {
            return must_pass(
                "d12n::gpu_s3b::ahead_vs_execute::a_d3d12_device_activates_before_its_first_pass",
            );
        }
        let Some(mut rig) = s6c_rig("d12n-s6c device activation") else {
            return;
        };
        rig.run(&[Ext::Va12 {
            va: 0,
            len: 0,
            buffer: u32::MAX,
            offset: 0,
            flags: 0,
        }
        .into()]);
        assert!(
            rig.ex.n12_active(),
            "creation-time Va12 activates native side before first pass"
        );
        assert!(
            !rig.ex.n12_failed,
            "native side activated without failure flag"
        );
        assert!(
            rig.ex.last_error().is_none(),
            "no error after no-op activation Va12: {:?}",
            rig.ex.last_error()
        );
        let side = rig.ex.n12.as_ref().expect("native side");
        assert_eq!(
            side.native.reg().version(),
            0,
            "no-op activation Va12 leaves Reg12 version unchanged"
        );
        assert!(
            side.native.off().is_none(),
            "native side stays enabled after no-op activation Va12"
        );
        let warm = s6c_warm(&mut rig);
        let S6cOutcome {
            spec,
            got_a,
            got_prev,
            got_other,
            c,
        } = s6c_clear_and_resolve(&mut rig);
        let total = (W * H) as usize;
        println!(
            "FACT d12n-s6c device activation: target={W}x{H}x4msaa total={total} got_a={got_a} got_prev={got_prev} got_other={got_other}; warm(transients={} spec_stores={} memoryless={}) pass(spec_stores={} memoryless={} revived={}); native={} resolve_passes={} spec_late={} lost={:?}",
            warm.transients,
            warm.spec_stores,
            warm.memoryless,
            spec.spec_stores,
            spec.memoryless,
            spec.revived,
            c.native,
            c.stats.resolve_passes,
            c.spec_late,
            c.lost
        );
        assert_eq!(c.native, 1, "native resolve list ran");
        assert_eq!(c.stats.resolve_passes, 1, "native resolve pass ran");
        assert!(c.lost.is_empty(), "no native list lost: {:?}", c.lost);
        assert_eq!(
            got_a, total,
            "classic clear colour A survives into native resolve (got_a {got_a}, got_prev {got_prev}, got_other {got_other})"
        );
        assert_eq!(
            warm.spec_stores + spec.spec_stores,
            0,
            "no TB2 speculative stores once activated at device creation"
        );
        assert_eq!(
            warm.memoryless + spec.memoryless,
            0,
            "no TB2 memoryless stand-ins once activated at device creation"
        );
        assert_eq!(c.spec_late, 0, "no late activation before first pass");
    }

    /// A D3D11/9/8 executor on Metal 4 hardware still has `n12_probe` in its hello, but never
    /// receives a 1.39 record: the native side stays inactive and TB2 speculation and
    /// memoryless stand-ins continue to work.
    #[test]
    #[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
    fn a_d3d11_executor_still_speculates() {
        vmmate_gpulock::gpu_test_guard!();
        if std::env::var_os(CHILD).is_none() {
            return must_pass("d12n::gpu_s3b::ahead_vs_execute::a_d3d11_executor_still_speculates");
        }
        let Some(mut rig) = s6c_rig("d12n-s6c d3d11 keeps tb2") else {
            return;
        };
        if rig.ex.n12_probe.is_none() {
            println!("FACT d12n-s6c d3d11 keeps tb2: skipped, no native probe");
            return;
        }
        assert_ne!(
            rig.ex.gpu_hello().flags & hello_flags::D3D12_MTL4,
            0,
            "D3D12_MTL4 hello flag set while probe is present"
        );
        let warm = s6c_warm(&mut rig);
        let att_a = [ColorAttachment {
            rtv: S6C_MSAA_RTV,
            load: LoadAction::Clear,
            clear: [0.0, 0.2, 0.4, 1.0],
        }];
        rig.run(&[
            Cmd::BeginPass {
                colors: List::Slice(&att_a),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::EndPass.into(),
            Cmd::Present {
                texture: S6C_DUMMY,
                hwnd: 1,
                sync_interval: 0,
                flags: 0,
            }
            .into(),
        ]);
        let pass = rig.ex.tbdr_spec_stats();
        println!(
            "FACT d12n-s6c d3d11 keeps tb2: target={W}x{H}x4msaa n12_active={}; warm(transients={} spec_stores={} memoryless={}) pass(transients={} spec_stores={} memoryless={})",
            rig.ex.n12_active(),
            warm.transients,
            warm.spec_stores,
            warm.memoryless,
            pass.transients,
            pass.spec_stores,
            pass.memoryless
        );
        assert!(
            rig.ex.n12_probe.is_some(),
            "native probe stays offered and unconsumed"
        );
        assert!(!rig.ex.n12_active(), "native side stays inactive");
        assert!(warm.transients >= 1, "TB2 promotes MSAA target: {warm:?}");
        assert!(warm.spec_stores >= 1, "TB2 speculates stores: {warm:?}");
        assert!(pass.memoryless >= 1, "TB2 attaches memoryless: {pass:?}");
    }

    const BENCH_COPY_DST: u32 = 17;
    const BENCH_LIST: u32 = 900;
    const BENCH_ALLOC: u32 = 900;

    /// `V_one` (`draws = 30`) and `V_1draw` (`draws = 1`): `head()`, `SetRootSig`, `Topology`,
    /// one `SetPso(PSO1)`, then `draws` copies of `bundle_list()`'s `(root, draw)` pairs.
    fn single_pso_list(draws: u32) -> Vec<Cmd12<'static>> {
        let mut c = head();
        c.extend([
            Cmd12::SetRootSig {
                bind: Bind::Graphics,
                sig: SIG,
            },
            Cmd12::Topology(4),
            Cmd12::SetPso { pso: PSO1 },
        ]);
        for i in 0..draws {
            c.push(root(
                [i as f32 / 30.0, 1.0 - i as f32 / 30.0, 0.5, 1.0],
                i as f32 * 1.8 / 30.0,
            ));
            c.push(draw());
        }
        c
    }

    struct BenchState {
        rig: Rig,
        /// Heap-allocated verdict words `[list_word, device_word]` so their address stays fixed.
        words: Box<[AtomicU64; 2]>,
        /// Monotonic generation bumped on every `ListClosed` (reusing `BENCH_LIST`/`BENCH_ALLOC`).
        generation: u32,
        /// Monotonic fence value pushed after each batch of 32 frames.
        fence: u64,
    }

    impl BenchState {
        fn counters(&self) -> super::super::host::Counters12 {
            let s = self.rig.ex.n12.as_ref().expect("native side");
            s.native.counters().clone()
        }

        fn awaiting_feedback(&self) -> bool {
            let n12 = self.rig.ex.n12.as_ref();
            n12.is_some_and(|s| s.native.awaiting_feedback())
        }

        fn wait_fence(&mut self, target: u64) {
            let end = Instant::now() + Duration::from_secs(10);
            while self.rig.p.completed_fence() < target {
                assert!(Instant::now() < end, "fence {target} not completed");
                self.rig.run(&[]);
            }
        }

        /// Retires classic CBs and trailing Metal 4 commit feedback into `Executor::stats().gpu_us`.
        fn drain_feedback(&mut self) {
            self.rig.ex.wait_idle(&self.rig.c);
            let end = Instant::now() + Duration::from_secs(2);
            while self.awaiting_feedback() {
                assert!(
                    Instant::now() < end,
                    "native commit feedback did not arrive"
                );
                self.rig.run(&[]);
                std::thread::sleep(Duration::from_micros(50));
            }
        }

        /// Runs `count` frames in batches of 32 with a `Cmd::Fence` per batch (<= 2 batches in
        /// flight). Drains per frame (like a real Present kick) so `ClassicGate::fired` counts
        /// every MTL4->classic switch and `Pool12` recycles jobs continuously; reuses one
        /// list/alloc with a bumped generation (`ListClosed` overwrites `Native12::lists` without
        /// `AllocReset` and prevents coalescing). `M_classic` appends a 1x1
        /// `Ext::CopySubresourceRegion` reading `RT` into `BENCH_COPY_DST` — the cheapest classic
        /// GPU command on `RT` (direct Metal blit, zero staging/render-pass/CPU-wait, triggering
        /// the Present-like MTL4<->classic switch, `d12n_switch = 2` per group).
        fn run_frames(&mut self, words_of: &[u32], n_cmds: u32, classic: bool, count: u32) {
            const BATCH: u32 = 32;
            let range = [ArenaRange {
                addr: words_of.as_ptr().expose_provenance() as u64,
                len: (words_of.len() * 4) as u32,
            }];
            let word = |i: usize| (&self.words[i] as *const AtomicU64).expose_provenance() as u64;
            let (word_list, word_dev) = (word(0), word(1));
            let src_box = Some(Box3 {
                left: 0,
                top: 0,
                front: 0,
                right: 1,
                bottom: 1,
                back: 1,
            });
            let copy_rt: Any<'_> = Ext::CopySubresourceRegion {
                dst: BENCH_COPY_DST,
                dst_subresource: 0,
                dst_x: 0,
                dst_y: 0,
                dst_z: 0,
                src: RT,
                src_subresource: 0,
                src_box,
            }
            .into();
            let (mut prev2, mut prev1, mut left) = (None, None, count);
            while left > 0 {
                if let Some(f) = prev2.take() {
                    self.wait_fence(f);
                }
                let chunk = left.min(BATCH);
                for _ in 0..chunk {
                    self.generation += 1;
                    let generation = self.generation;
                    let list_ref = [ListRef {
                        list: BENCH_LIST,
                        generation,
                    }];
                    let closed: Any<'_> = Ext::ListClosed {
                        list: BENCH_LIST,
                        generation,
                        alloc: BENCH_ALLOC,
                        n_cmds,
                        flags: 0,
                        word: word_list,
                        device: word_dev,
                        ranges: List::Slice(&range),
                    }
                    .into();
                    let execute: Any<'_> = Ext::Execute12 {
                        queue: 0,
                        lists: List::Slice(&list_ref),
                    }
                    .into();
                    if classic {
                        self.rig.run(&[closed, execute, copy_rt]);
                    } else {
                        self.rig.run(&[closed, execute]);
                    }
                }
                self.fence += 1;
                let f = self.fence;
                self.rig.run(&[Cmd::Fence { value: f }.into()]);
                (prev2, prev1, left) = (prev1, Some(f), left - chunk);
            }
            if let Some(f) = prev1 {
                self.wait_fence(f);
            }
        }

        /// Returns `(wall_us_per_frame, gpu_us_per_frame)`.
        fn measure(&mut self, variant: &str, cmds: &[Cmd12<'_>], classic: bool) -> (f64, f64) {
            const WARMUP: u32 = 200;
            const FRAMES: u32 = 3000;
            let mode = if classic { "M_classic" } else { "M_exec" };
            let (words_of, n_cmds) = (arena(cmds), cmds.len() as u32);
            self.run_frames(&words_of, n_cmds, classic, WARMUP);
            self.drain_feedback();
            let before = self.counters();
            // `Executor::stats().gpu_us` sums per-CB integer-truncated microseconds from both
            // native `Retire12::Finished` (`gpu_end - gpu_start`) and classic `cb.gpu_seconds()`.
            let gpu_before = self.rig.ex.stats().gpu_us;
            let t0 = Instant::now();
            self.run_frames(&words_of, n_cmds, classic, FRAMES);
            let elapsed = t0.elapsed();
            self.drain_feedback();
            let after = self.counters();
            let gpu_after = self.rig.ex.stats().gpu_us;
            let groups = after.groups - before.groups;
            let switch = after.switch - before.switch;
            let qbar = after.stats.queue_barriers - before.stats.queue_barriers;
            assert_eq!(
                groups,
                u64::from(FRAMES),
                "{variant} {mode}: every frame committed natively (lost {:?})",
                after.lost
            );
            assert_eq!(after.lost, before.lost, "{variant} {mode}: no fallback");
            let us = elapsed.as_secs_f64() * 1e6 / f64::from(FRAMES);
            let gpu_us = gpu_after.saturating_sub(gpu_before) as f64 / f64::from(FRAMES);
            println!(
                "FACT d12n-perf1 {variant} {mode} us_per_frame={us:.2} groups={groups} switch={switch} qbar={qbar} gpu_us_per_frame={gpu_us:.2}"
            );
            (us, gpu_us)
        }

        /// PQ1 `M_present` mode: presents `RT` through an offscreen `CAMetalLayer` + `LayerFeed`
        /// (`FLIP_DISTINCT`, display sync off) after each `Execute12`, with
        /// `VMMATE_D3D12_MTL4_PRESENT` overridden to `mtl4_present`. Accumulates `wait_spare_us`,
        /// `wait_fence_us`, `us_per_frame` (run_with + fences), `total_us` (run_with + fences +
        /// wait_spare), and executor-side MTL4 present phase timings. Returns `(total_us, gpu_us)`.
        fn measure_present(
            &mut self,
            variant: &str,
            cmds: &[Cmd12<'_>],
            feed: &Arc<crate::LayerFeed>,
            sink: &mut LayerSink,
            mtl4_present: bool,
        ) -> (f64, f64) {
            const WARMUP: u32 = 200;
            const FRAMES: u32 = 3000;
            const BATCH: u32 = 32;
            self.rig.ex.set_d3d12_mtl4_present(mtl4_present);
            let mode = if mtl4_present {
                "M_present_on"
            } else {
                "M_present_off"
            };
            let (words_of, n_cmds) = (arena(cmds), cmds.len() as u32);
            let range = [ArenaRange {
                addr: words_of.as_ptr().expose_provenance() as u64,
                len: (words_of.len() * 4) as u32,
            }];
            let word = |i: usize| (&self.words[i] as *const AtomicU64).expose_provenance() as u64;
            let (word_list, word_dev) = (word(0), word(1));
            let present: Any<'_> = Cmd::Present {
                texture: RT,
                hwnd: 1,
                sync_interval: 0,
                flags: present_flags::with_flip(0, present_flags::FLIP_DISTINCT),
            }
            .into();

            // Warmup (frame 0 seeds spare_for on a fresh LayerFeed; later frames wait for a spare).
            for i in 0..WARMUP {
                if i > 0 {
                    assert!(
                        feed.wait_spare(Duration::from_secs(5)),
                        "{variant} {mode}: warmup frame {i} spare"
                    );
                }
                self.generation += 1;
                let generation = self.generation;
                let list_ref = [ListRef {
                    list: BENCH_LIST,
                    generation,
                }];
                let closed: Any<'_> = Ext::ListClosed {
                    list: BENCH_LIST,
                    generation,
                    alloc: BENCH_ALLOC,
                    n_cmds,
                    flags: 0,
                    word: word_list,
                    device: word_dev,
                    ranges: List::Slice(&range),
                }
                .into();
                let execute: Any<'_> = Ext::Execute12 {
                    queue: 0,
                    lists: List::Slice(&list_ref),
                }
                .into();
                self.rig.run_with(&[closed, execute, present], sink);
            }
            self.drain_feedback();

            let before = self.counters();
            let gpu_before = self.rig.ex.stats().gpu_us;
            let phases_before = self.rig.ex.n12_present_phases();
            let mut elapsed = Duration::ZERO;
            let mut wait_spare = Duration::ZERO;
            let mut wait_fence = Duration::ZERO;
            let (mut prev2, mut prev1, mut left) = (None, None, FRAMES);
            while left > 0 {
                if let Some(f) = prev2.take() {
                    let t = Instant::now();
                    self.wait_fence(f);
                    let dt = t.elapsed();
                    wait_fence += dt;
                    elapsed += dt;
                }
                let chunk = left.min(BATCH);
                for _ in 0..chunk {
                    let ts = Instant::now();
                    assert!(
                        feed.wait_spare(Duration::from_secs(5)),
                        "{variant} {mode}: timed spare"
                    );
                    wait_spare += ts.elapsed();
                    self.generation += 1;
                    let generation = self.generation;
                    let list_ref = [ListRef {
                        list: BENCH_LIST,
                        generation,
                    }];
                    let closed: Any<'_> = Ext::ListClosed {
                        list: BENCH_LIST,
                        generation,
                        alloc: BENCH_ALLOC,
                        n_cmds,
                        flags: 0,
                        word: word_list,
                        device: word_dev,
                        ranges: List::Slice(&range),
                    }
                    .into();
                    let execute: Any<'_> = Ext::Execute12 {
                        queue: 0,
                        lists: List::Slice(&list_ref),
                    }
                    .into();
                    let t = Instant::now();
                    self.rig.run_with(&[closed, execute, present], sink);
                    elapsed += t.elapsed();
                }
                self.fence += 1;
                let f = self.fence;
                let t = Instant::now();
                self.rig.run(&[Cmd::Fence { value: f }.into()]);
                elapsed += t.elapsed();
                (prev2, prev1, left) = (prev1, Some(f), left - chunk);
            }
            if let Some(f) = prev1 {
                let t = Instant::now();
                self.wait_fence(f);
                let dt = t.elapsed();
                wait_fence += dt;
                elapsed += dt;
            }
            self.drain_feedback();
            let after = self.counters();
            let gpu_after = self.rig.ex.stats().gpu_us;
            let phases_after = self.rig.ex.n12_present_phases();
            let groups = after.groups - before.groups;
            let switch = after.switch - before.switch;
            let qbar = after.stats.queue_barriers - before.stats.queue_barriers;
            let n_present = after.present - before.present;
            let n_present_fb = after.present_fb - before.present_fb;
            let n_present_failed = after.present_failed - before.present_failed;
            let n_present_inline = after.present_inline - before.present_inline;
            assert_eq!(
                groups,
                u64::from(FRAMES),
                "{variant} {mode}: every frame committed natively (lost {:?})",
                after.lost
            );
            assert_eq!(after.lost, before.lost, "{variant} {mode}: no fallback");
            assert_eq!(n_present_failed, 0, "{variant} {mode}: no present failures");
            if mtl4_present {
                assert_eq!(
                    n_present,
                    u64::from(FRAMES),
                    "{variant} {mode}: every frame presented on MTL4"
                );
                assert_eq!(n_present_fb, 0, "{variant} {mode}: zero present fallbacks");
                assert_eq!(switch, 0, "{variant} {mode}: zero classic<->MTL4 switches");
            } else {
                assert_eq!(
                    n_present, 0,
                    "{variant} {mode}: switch off presents classically"
                );
                assert_eq!(
                    n_present_fb, 0,
                    "{variant} {mode}: switch off does not increment d12n_present_fb"
                );
                assert_eq!(
                    n_present_inline, 0,
                    "{variant} {mode}: switch off does not increment d12n_present_inline"
                );
                assert_eq!(
                    phases_after, phases_before,
                    "{variant} {mode}: switch off touches no MTL4 present phase"
                );
            }
            let frames = f64::from(FRAMES);
            let us = elapsed.as_secs_f64() * 1e6 / frames;
            let wait_spare_us = wait_spare.as_secs_f64() * 1e6 / frames;
            let wait_fence_us = wait_fence.as_secs_f64() * 1e6 / frames;
            let total_us = (elapsed + wait_spare).as_secs_f64() * 1e6 / frames;
            let gpu_us = gpu_after.saturating_sub(gpu_before) as f64 / frames;
            let wait_drw_us = phases_after
                .wait_drw_ns
                .saturating_sub(phases_before.wait_drw_ns) as f64
                / 1e3
                / frames;
            let commit_us = phases_after
                .commit_ns
                .saturating_sub(phases_before.commit_ns) as f64
                / 1e3
                / frames;
            let sig_drw_us = phases_after
                .sig_drw_ns
                .saturating_sub(phases_before.sig_drw_ns) as f64
                / 1e3
                / frames;
            let present_handoff_us = phases_after
                .present_handoff_ns
                .saturating_sub(phases_before.present_handoff_ns)
                as f64
                / 1e3
                / frames;
            println!(
                "FACT d12n-perf1 {variant} {mode} us_per_frame={us:.2} wait_spare_us={wait_spare_us:.2} wait_fence_us={wait_fence_us:.2} total_us={total_us:.2} groups={groups} switch={switch} qbar={qbar} d12n_present={n_present} d12n_present_fb={n_present_fb} d12n_present_inline={n_present_inline} wait_drw_us={wait_drw_us:.2} commit_us={commit_us:.2} sig_drw_us={sig_drw_us:.2} present_handoff_us={present_handoff_us:.2} gpu_us_per_frame={gpu_us:.2}"
            );
            (total_us, gpu_us)
        }
    }

    struct LayerSink(Arc<mtl::MetalLayer>);

    impl crate::Sink for LayerSink {
        fn present(&mut self, _f: &crate::Frame<'_>) {}
        fn target(&mut self, _p: &crate::PresentInfo) -> crate::Target {
            crate::Target::Layer(self.0.clone())
        }
    }

    /// Reads back a `framebufferOnly = NO` drawable texture via a blit into a shared buffer.
    fn read_drawable_pixels(
        tex: &mtl::Texture,
        queue: &mtl::Queue,
        staging: &mtl::Buffer,
    ) -> Vec<u8> {
        let row_bytes = (W * 4) as usize;
        let mut cb = queue.command_buffer();
        cb.blit()
            .copy_texture_to_buffer(tex, 0, 0, (0, 0, W, H), staging, 0, row_bytes)
            .expect("blit drawable to staging");
        cb.commit();
        cb.wait().expect("readback blit wait");
        let mut px = vec![0u8; (W * H * 4) as usize];
        staging.read(0, &mut px).expect("read staging");
        px
    }

    /// Distinct rendered pattern for frame `f` (`0..8`) of the PQ1 drawable probe: varies clear
    /// colour and triangle positions/colours per frame so channel ordering and recycling are
    /// verified on every frame.
    fn probe_frame_list(f: u32) -> Vec<Cmd12<'static>> {
        let t = (f + 1) as f32 / 9.0;
        let bg = [0.1 * t, 0.25 + 0.5 * t, 0.85 - 0.6 * t, 1.0];
        let mut c = vec![
            Cmd12::SetRootSig {
                bind: Bind::Graphics,
                sig: SIG,
            },
            Cmd12::SetPso { pso: PSO1 },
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
            Cmd12::Targets {
                rtvs: List::Slice(&[RTV]),
                dsv: 0,
                flags: 0,
            },
            Cmd12::ClearRtv {
                view: RTV,
                color: bg,
                rects: List::Slice(&[]),
            },
        ];
        c.push(root(
            [1.0 - 0.1 * f as f32, 0.2, 0.3 + 0.08 * f as f32, 1.0],
            0.15 * f as f32,
        ));
        c.push(draw());
        c.push(Cmd12::SetPso { pso: PSO2 });
        c.push(root(
            [0.15, 0.9 - 0.07 * f as f32, 0.4, 1.0],
            0.5 + 0.12 * f as f32,
        ));
        c.push(draw());
        c
    }

    /// PQ1 GPU probe (Metal API validation ON in child): compares the actual `CAMetalDrawable`
    /// texture contents (`framebufferOnly = NO`) between classic in-CB present (`switch off`)
    /// and MTL4 queue present (`switch on`) for the exact same rendered source over 8 frames
    /// (exercising drawable pool recycling across >3 frames and per-CB `CAMetalLayer.residencySet`).
    #[test]
    #[ignore = "GPU probe: run explicitly outside FPS windows"]
    fn mtl4_present_matches_classic_drawable_over_8_frames() {
        vmmate_gpulock::gpu_test_guard!();
        if std::env::var_os(CHILD).is_none() {
            return must_pass(
                "d12n::gpu_s3b::ahead_vs_execute::mtl4_present_matches_classic_drawable_over_8_frames",
            );
        }
        let Some(mut rig) = rig("0") else {
            return;
        };
        let dev = mtl::Device::system_default().expect("Metal device");
        let read_q = dev.new_queue().expect("readback queue");
        let read_buf = dev
            .new_buffer((W * H * 4) as usize)
            .expect("readback buffer");
        let layer = Arc::new(mtl::MetalLayer::new_offscreen().expect("CAMetalLayer"));
        layer.set_device(&dev);
        layer.set_pixel_format(mtl::PixelFormat::Bgra8Unorm);
        layer.set_drawable_size(W, H);
        layer.set_framebuffer_only(false);
        let feed = crate::open_layer_feed(&layer, &dev).expect("layer feed");
        layer.set_display_sync(false);
        layer.set_maximum_drawable_count(3);

        rig.ex.set_present_zero_copy(1);
        rig.ex.set_present_incb(true);
        rig.ex.set_test_capture_drawable(true);
        let mut sink = LayerSink(layer.clone());

        let words = Box::new([AtomicU64::new(0), AtomicU64::new(0)]);
        let word = |i: usize| (&words[i] as *const AtomicU64).expose_provenance() as u64;
        let (word_list, word_dev) = (word(0), word(1));
        let present: Any<'_> = Cmd::Present {
            texture: RT,
            hwnd: 1,
            sync_interval: 0,
            flags: present_flags::with_flip(0, present_flags::FLIP_DISTINCT),
        }
        .into();

        let mut generation = 0u32;
        let run_one = |rig: &mut Rig,
                       sink: &mut LayerSink,
                       words_of: &[u32],
                       n_cmds: u32,
                       generation: &mut u32| {
            *generation += 1;
            let g = *generation;
            let range = [ArenaRange {
                addr: words_of.as_ptr().expose_provenance() as u64,
                len: (words_of.len() * 4) as u32,
            }];
            let list_ref = [ListRef {
                list: BENCH_LIST,
                generation: g,
            }];
            let closed: Any<'_> = Ext::ListClosed {
                list: BENCH_LIST,
                generation: g,
                alloc: BENCH_ALLOC,
                n_cmds,
                flags: 0,
                word: word_list,
                device: word_dev,
                ranges: List::Slice(&range),
            }
            .into();
            let execute: Any<'_> = Ext::Execute12 {
                queue: 0,
                lists: List::Slice(&list_ref),
            }
            .into();
            rig.run_with(&[closed, execute, present], sink);
            rig.ex.wait_idle(&rig.c);
            let end = Instant::now() + Duration::from_secs(2);
            while rig
                .ex
                .n12
                .as_ref()
                .is_some_and(|s| s.native.awaiting_feedback())
            {
                assert!(Instant::now() < end, "native feedback timeout");
                rig.run(&[]);
                std::thread::sleep(Duration::from_micros(50));
            }
        };

        // Warmup frame 0 so LayerFeed learns spare_for and parks its first spare drawable.
        rig.ex.set_d3d12_mtl4_present(false);
        let warm_cmds = probe_frame_list(0);
        let warm_words = arena(&warm_cmds);
        run_one(
            &mut rig,
            &mut sink,
            &warm_words,
            warm_cmds.len() as u32,
            &mut generation,
        );
        let _ = rig.ex.take_test_last_drawable();

        let before = rig
            .ex
            .n12
            .as_ref()
            .expect("native side")
            .native
            .counters()
            .clone();
        let mut prev_px: Option<Vec<u8>> = None;
        for f in 0..8u32 {
            let cmds = probe_frame_list(f);
            let words_of = arena(&cmds);
            let n_cmds = cmds.len() as u32;

            // Classic in-CB present arm
            rig.ex.set_d3d12_mtl4_present(false);
            assert!(
                feed.wait_spare(Duration::from_secs(5)),
                "frame {f} classic spare"
            );
            run_one(&mut rig, &mut sink, &words_of, n_cmds, &mut generation);
            let classic_tex = rig
                .ex
                .take_test_last_drawable()
                .expect("classic drawable texture");
            let classic_px = read_drawable_pixels(&classic_tex, &read_q, &read_buf);
            drop(classic_tex);

            // MTL4 queue present arm
            rig.ex.set_d3d12_mtl4_present(true);
            assert!(
                feed.wait_spare(Duration::from_secs(5)),
                "frame {f} mtl4 spare"
            );
            run_one(&mut rig, &mut sink, &words_of, n_cmds, &mut generation);
            let mtl4_tex = rig
                .ex
                .take_test_last_drawable()
                .expect("mtl4 drawable texture");
            let mtl4_px = read_drawable_pixels(&mtl4_tex, &read_q, &read_buf);
            drop(mtl4_tex);

            assert_eq!(
                mtl4_px, classic_px,
                "frame {f}: MTL4 drawable pixels differed from classic in-CB present"
            );
            assert!(
                mtl4_px.iter().any(|&b| b != 0),
                "frame {f}: drawable was all zeros"
            );
            if let Some(prev) = &prev_px {
                assert_ne!(
                    &mtl4_px, prev,
                    "frame {f}: drawable did not update from previous frame"
                );
            }
            prev_px = Some(mtl4_px);
        }

        let after = rig
            .ex
            .n12
            .as_ref()
            .expect("native side")
            .native
            .counters()
            .clone();
        let n_present = after.present - before.present;
        let n_fb = after.present_fb - before.present_fb;
        let n_failed = after.present_failed - before.present_failed;
        assert_eq!(n_present, 8, "all 8 MTL4-arm frames presented on MTL4");
        assert_eq!(n_fb, 0, "zero MTL4 present fallbacks");
        assert_eq!(n_failed, 0, "zero MTL4 present commit failures");
        assert_eq!(rig.ex.last_error(), None, "no executor errors");
        println!(
            "FACT d12n-pq1: 8/8 frames matched byte-for-byte between classic in-CB and MTL4 drawable present (framebufferOnly=NO, d12n_present={n_present}, d12n_present_fb={n_fb})"
        );
        rig.ex.set_test_capture_drawable(false);
        crate::release_layer_feed(&layer);
        drop(feed);
    }

    /// GPU microbench: splits where the native D3D12 (Metal 4) path spends time
    /// per frame. D12N-FPS1C showed `dgs-bundles` native at 0.61x replay while `hellotexture`
    /// and `predication` native beat replay with the same 2 classic<->MTL4 switches per frame.
    /// Compares `V_alt` (30 draws, alternating PSO), `V_one` (30 draws, one PSO), and `V_1draw`
    /// (1 draw) in `M_exec` (MTL4 only) and `M_classic` (1x1 classic blit of `RT` after each
    /// `Execute12`) in-process without `MTL_DEBUG_LAYER`.
    ///
    /// Run explicitly outside FPS windows:
    /// `VMMATE_D12N_BENCH=1 scripts/with-lock.sh gpu-tests scripts/nocrash.sh cargo test -p vmmate-gpu --lib -- --test-threads=1 --include-ignored --nocapture d12n::gpu_s3b::ahead_vs_execute::native_frame_cost_split`
    #[test]
    #[ignore = "GPU microbench: run explicitly with VMMATE_D12N_BENCH=1 outside FPS windows"]
    fn native_frame_cost_split() {
        vmmate_gpulock::gpu_test_guard!();
        if std::env::var("VMMATE_D12N_BENCH").as_deref() != Ok("1") {
            println!("FACT d12n-perf1: skipped (VMMATE_D12N_BENCH unset)");
            return;
        }
        let Some(mut rig) = rig("0") else {
            return;
        };
        rig.run(&[Cmd::CreateTexture2D {
            id: BENCH_COPY_DST,
            desc: Texture2DDesc {
                width: 1,
                height: 1,
                mip_levels: 1,
                array_size: 1,
                format: 28,
                sample_count: 1,
                bind_flags: 0x08,
                ..Default::default()
            },
            row_pitch: 0,
            init: Data::None,
        }
        .into()]);
        let fence = rig.p.completed_fence();
        let mut bench = BenchState {
            rig,
            words: Box::new([AtomicU64::new(0), AtomicU64::new(0)]),
            generation: 0,
            fence,
        };
        let (alt, one, d1) = (bundle_list(), single_pso_list(30), single_pso_list(1));
        let ae = bench.measure("V_alt", &alt, false);
        let ac = bench.measure("V_alt", &alt, true);
        let oe = bench.measure("V_one", &one, false);
        let oc = bench.measure("V_one", &one, true);
        let de = bench.measure("V_1draw", &d1, false);
        let dc = bench.measure("V_1draw", &d1, true);
        let derived = |tag: &str, a: f64, o: f64, d: f64, sw: f64| {
            println!(
                "FACT d12n-perf1 derived {tag} pso_switch_us={:.3} per_draw_us={:.3} classic_switch_us={sw:.2}",
                (a - o) / 30.0,
                (o - d) / 29.0,
            );
        };
        derived("wall_M_exec", ae.0, oe.0, de.0, dc.0 - de.0);
        derived("wall_M_classic", ac.0, oc.0, dc.0, dc.0 - de.0);
        derived("gpu_M_exec", ae.1, oe.1, de.1, dc.1 - de.1);
        derived("gpu_M_classic", ac.1, oc.1, dc.1, dc.1 - de.1);

        // PQ1 M_present mode: offscreen CAMetalLayer + LayerFeed (display sync off; total_us
        // includes wait_spare + run_with + fences), run with VMMATE_D3D12_MTL4_PRESENT off and on
        // in the same process.
        let dev = mtl::Device::system_default().expect("Metal device");
        let layer = Arc::new(mtl::MetalLayer::new_offscreen().expect("CAMetalLayer"));
        layer.set_device(&dev);
        layer.set_pixel_format(mtl::PixelFormat::Bgra8Unorm);
        layer.set_drawable_size(W, H);
        let feed = crate::open_layer_feed(&layer, &dev).expect("layer feed");
        layer.set_display_sync(false);
        layer.set_maximum_drawable_count(3);
        bench.rig.ex.set_present_zero_copy(1);
        bench.rig.ex.set_present_incb(true);
        let mut sink = LayerSink(layer.clone());
        let ap_off = bench.measure_present("V_alt", &alt, &feed, &mut sink, false);
        let ap_on = bench.measure_present("V_alt", &alt, &feed, &mut sink, true);
        let op_off = bench.measure_present("V_one", &one, &feed, &mut sink, false);
        let op_on = bench.measure_present("V_one", &one, &feed, &mut sink, true);
        let dp_off = bench.measure_present("V_1draw", &d1, &feed, &mut sink, false);
        let dp_on = bench.measure_present("V_1draw", &d1, &feed, &mut sink, true);
        println!(
            "FACT d12n-perf1 derived M_present_delta V_alt_off_vs_exec_us={:.2} V_alt_on_vs_exec_us={:.2} V_one_off_vs_exec_us={:.2} V_one_on_vs_exec_us={:.2} V_1draw_off_vs_exec_us={:.2} V_1draw_on_vs_exec_us={:.2}",
            ap_off.0 - ae.0,
            ap_on.0 - ae.0,
            op_off.0 - oe.0,
            op_on.0 - oe.0,
            dp_off.0 - de.0,
            dp_on.0 - de.0,
        );
        crate::release_layer_feed(&layer);
        drop(feed);
    }
}
