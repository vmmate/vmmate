//! S7 GPU probe (DGS9, D3D12DynamicIndexing): a DXIL pixel shader whose unbounded arrays
//! (\`Texture2D tex[] : register(t0, space1)\`, \`SamplerState smp[] : register(s0, space1)\`)
//! sit behind bounded root descriptor tables builds as a Pso12 and draws on a native list with
//! a dynamic, non-zero index. Before S7 the root-model translation refused such an array
//! ("not in the root signature") and every list binding the PSO replayed as pso_failed. Every
//! index the shader reads stays inside the table (the translation clamps it to the range), so
//! the GPU never reads past a record. Validation is on in the child must_pass starts. Run only
//! under gpu-tests, outside FPS windows:
//! LK_MAX_WAIT=1800 MTL_DEBUG_LAYER=1 scripts/with-lock.sh gpu-tests scripts/nocrash.sh cargo test -p vmmate-gpu --lib -- --test-threads=1 --include-ignored --nocapture d12n::gpu_s7::

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use vmmate_gpucmd::cmd::{
    ArenaRange, ListRef, Pso12Desc, RootParam12, RootRange12, SamplerDesc, ShaderStage,
    Texture2DDesc, ViewDesc, ViewKind, heap_record, list_flags, verdict,
};
use vmmate_gpucmd::cmd12::{self, Bind, Cmd12};
use vmmate_gpucmd::slotmap::{Entry, HEAP_TABLE, attach};
use vmmate_gpucmd::{Any, Cmd, Consumer, Data, Ext, List, OwnedRing, Producer, hello_flags};
use vmmate_metal as mtl;

use super::mtl4::gpu::{CHILD, must_pass};
use crate::Executor;

const W: u32 = 64;
const H: u32 = 32;
const VS: u32 = 3;
const PS: u32 = 4;
const SIG: u32 = 5;
const PSO: u32 = 6;
const RT: u32 = 10;
const RTV: u32 = 11;
/// Red, green and blue 1x1 textures, their SRVs at T0 + 10.
const T0: u32 = 20;
const SMP: u32 = 40;
const HEAP: u32 = 900;
const SHEAP: u32 = 901;
/// Where the readback lands in the upload heap.
const RB: u64 = 1 << 20;
const TEXELS: [u32; 3] = [0xff00_00ff, 0xff00_ff00, 0xffff_0000];

fn cso(name: &str) -> Vec<u8> {
    let p = format!(
        "{}/../vmmate-dxil/tests/bindless/bindless-{name}.cso",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
}

/// The executor's slot map for the shader object (as tests/bindless.rs): spaces 1 (SRVs) and
/// sampler space 1 as heap tables, cb0 at slot 0.
fn slot_map() -> Vec<Entry> {
    let heap = |class, t| Entry {
        class,
        space: 1,
        lower: 0,
        count: u32::MAX,
        slot: HEAP_TABLE | t,
    };
    vec![
        heap(0, 0),
        heap(3, 6),
        Entry {
            class: 2,
            space: 0,
            lower: 0,
            count: 1,
            slot: 0,
        },
    ]
}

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

fn texel(id: u32, rgba: u32) -> Any<'static> {
    let bytes: &'static [u8] = Box::leak(Box::new(rgba.to_le_bytes()));
    Cmd::CreateTexture2D {
        id,
        desc: Texture2DDesc {
            width: 1,
            height: 1,
            mip_levels: 1,
            array_size: 1,
            format: 28,
            sample_count: 1,
            bind_flags: 0x8,
            ..Default::default()
        },
        row_pitch: 4,
        init: Data::Inline(bytes),
    }
    .into()
}

/// The list: the bounded tables at heap records 0 (SRVs) and 0 (samplers), cb0 = (ti, 0, 0, 0).
fn list(ti: u32) -> Vec<Cmd12<'static>> {
    vec![
        Cmd12::SetRootSig {
            bind: Bind::Graphics,
            sig: SIG,
        },
        Cmd12::SetPso { pso: PSO },
        Cmd12::SetHeaps {
            res: HEAP,
            smp: SHEAP,
        },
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
        Cmd12::RootConsts {
            bind: Bind::Graphics,
            param: 0,
            first: 0,
            values: List::Slice(vec![ti, 0, 0, 0].leak()),
        },
        Cmd12::RootTable {
            bind: Bind::Graphics,
            param: 1,
            heap: HEAP,
            index: 0,
        },
        Cmd12::RootTable {
            bind: Bind::Graphics,
            param: 2,
            heap: SHEAP,
            index: 0,
        },
        Cmd12::Draw {
            vertices: 3,
            instances: 1,
            first_vertex: 0,
            first_instance: 0,
        },
    ]
}

fn rig() -> Option<Rig> {
    // SAFETY: this child runs this one test, before any executor exists; nothing reads the
    // environment concurrently.
    unsafe {
        std::env::set_var("VMMATE_D3D12_MTL4_HELLO", "1");
        std::env::set_var("VMMATE_D3D12_MTL4_WORKERS", "0");
    }
    let dev = mtl::Device::system_default().expect("Metal device");
    if let Some(why) = dev.mtl4_commands_unavailable() {
        println!("FACT d12n-s7: skipped, no Metal 4 command buffers: {why}");
        return None;
    }
    let mut ring = OwnedRing::new(1 << 20).unwrap();
    // SAFETY: the ring's memory outlives both ends (kept in the Rig).
    let p = unsafe { Producer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
    // SAFETY: as above.
    let c = unsafe { Consumer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
    let rig = Rig {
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
    Some(rig)
}

/// DGS9: the pipeline builds, the list passes its check and runs natively, and the dynamic
/// index picks each table entry.
#[test]
#[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
fn an_unbounded_array_draws_through_a_bounded_root_table() {
    vmmate_gpulock::gpu_test_guard!();
    if std::env::var_os(CHILD).is_none() {
        return must_pass("d12n::gpu_s7::an_unbounded_array_draws_through_a_bounded_root_table");
    }
    let Some(mut rig) = rig() else {
        return;
    };
    let vs = cso("vs");
    let ps = attach(&cso("ps"), &slot_map()).expect("slot map attached");
    let mut cmds: Vec<Any<'_>> = vec![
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
    ];
    for (i, &c) in TEXELS.iter().enumerate() {
        let i = i as u32;
        cmds.push(texel(T0 + i, c));
        cmds.push(
            Cmd::CreateView {
                id: T0 + 10 + i,
                kind: ViewKind::ShaderResource,
                desc: ViewDesc {
                    resource: T0 + i,
                    dimension: 4,
                    mip_levels: 1,
                    ..Default::default()
                },
            }
            .into(),
        );
    }
    let more: [Any<'_>; 5] = [
        Cmd::CreateSampler {
            id: SMP,
            desc: SamplerDesc {
                filter: 0,
                address: [3; 3],
                max_anisotropy: 1,
                comparison: 1,
                max_lod: f32::MAX,
                ..Default::default()
            },
        }
        .into(),
        Ext::DescriptorHeap {
            id: HEAP,
            count: 64,
            samplers: false,
        }
        .into(),
        Ext::DescriptorHeap {
            id: SHEAP,
            count: 8,
            samplers: true,
        }
        .into(),
        Cmd::CreateShader {
            id: VS,
            stage: ShaderStage::Vertex,
            dxbc: Data::Inline(&vs),
        }
        .into(),
        Cmd::CreateShader {
            id: PS,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps),
        }
        .into(),
    ];
    cmds.extend(more);
    rig.run(&cmds);
    use heap_record::{SAMPLER, SRV};
    let srvs: Vec<u32> = (0..3).flat_map(|i| [SRV, T0 + 10 + i, 0, 0]).collect();
    let smps = [SAMPLER, SMP, 0, 0];
    // the signature: cb0 as 4 root constants, an SRV table of 3 (t0..t2, space 1) and a
    // sampler table of 1 (s0, space 1): bounded ranges behind the shader's unbounded arrays
    let params = [
        RootParam12 {
            kind: 0,
            visibility: 0,
            offset: 0,
            reg: 0,
            space: 0,
            first: 0,
            num: 4,
        },
        RootParam12 {
            kind: 4,
            visibility: 0,
            offset: 16,
            reg: 0,
            space: 0,
            first: 0,
            num: 1,
        },
        RootParam12 {
            kind: 4,
            visibility: 0,
            offset: 24,
            reg: 0,
            space: 0,
            first: 1,
            num: 1,
        },
    ];
    let ranges = [
        RootRange12 {
            class: 0,
            base: 0,
            count: 3,
            space: 1,
            table_offset: 0,
            flags: 0,
        },
        RootRange12 {
            class: 3,
            base: 0,
            count: 1,
            space: 1,
            table_offset: 0,
            flags: 0,
        },
    ];
    let mut shaders = [0u32; 8];
    shaders[0] = VS;
    shaders[4] = PS;
    let mut rtv_formats = [0u32; 8];
    rtv_formats[0] = 28;
    let pso_word = AtomicU64::new(0);
    rig.run(&[
        Ext::HeapWrite {
            heap: HEAP,
            first: 0,
            entries: List::Slice(&srvs),
        }
        .into(),
        Ext::HeapWrite {
            heap: SHEAP,
            first: 0,
            entries: List::Slice(&smps),
        }
        .into(),
        Ext::RootSig12 {
            id: SIG,
            flags: 0,
            size: 32,
            params: List::Slice(&params),
            ranges: List::Slice(&ranges),
            samplers: List::Slice(&[]),
        }
        .into(),
        Ext::Pso12 {
            id: PSO,
            word: (&pso_word as *const AtomicU64).expose_provenance() as u64,
            desc: Pso12Desc {
                root_sig: SIG,
                kind: 0,
                shaders,
                sample_mask: u32::MAX,
                topology: 3,
                rtv_count: 1,
                rtv_formats,
                samples: 1,
                ..Default::default()
            },
        }
        .into(),
    ]);
    let end = Instant::now() + Duration::from_secs(90);
    let state = loop {
        let s = verdict::pso_state(pso_word.load(Ordering::Acquire), PSO);
        if s != 0 {
            break s;
        }
        assert!(Instant::now() < end, "the Pso12 build settled");
        std::thread::sleep(Duration::from_millis(5));
        rig.run(&[]);
    };
    assert_eq!(rig.ex.stats().errors, 0, "no executor errors");
    assert_eq!(
        state,
        verdict::PSO_READY,
        "the Pso12 with unbounded arrays on bounded tables built"
    );
    let words: Vec<AtomicU64> = (0..2).map(|_| AtomicU64::new(0)).collect();
    let word = |i: usize| (&words[i] as *const AtomicU64).expose_provenance() as u64;
    let mut fact = String::from(
        "FACT d12n-s7 dynamicindexing: DXIL ps with unbounded tex[]/smp[] (space 1) on bounded root tables (3 SRVs, 1 sampler): Pso12 ready",
    );
    for (n, ti) in [1u32, 2].into_iter().enumerate() {
        let id = 100 + n as u32;
        let cmds = list(ti);
        let words_of = arena(&cmds);
        let before = rig
            .ex
            .n12
            .as_ref()
            .expect("native side")
            .native
            .counters()
            .clone();
        let range = ArenaRange {
            addr: words_of.as_ptr().expose_provenance() as u64,
            len: (words_of.len() * 4) as u32,
        };
        rig.run(&[Ext::ListClosed {
            list: id,
            generation: 1,
            alloc: id,
            n_cmds: cmds.len() as u32,
            // checked at its close, as the front sends it (where DGS9 refused it)
            flags: list_flags::CHECK,
            word: word(0),
            device: word(1),
            ranges: List::Slice(std::slice::from_ref(&range)),
        }
        .into()]);
        rig.run(&[Ext::Execute12 {
            queue: 0,
            lists: List::Slice(
                Vec::from([ListRef {
                    list: id,
                    generation: 1,
                }])
                .leak(),
            ),
        }
        .into()]);
        let px = rig.pixels();
        let after = rig.ex.n12.as_ref().unwrap().native.counters().clone();
        let code = verdict::list_code(words[0].load(Ordering::Acquire), id, 1);
        let want = TEXELS[ti as usize].to_le_bytes();
        let hits = px.chunks(4).filter(|p| *p == want).count();
        fact += &format!(
            ", ti={ti}: verdict {code:?}, checks +{}, native +{}, check_fail {:?}, lost {:?}, {hits}/{} px = texel {ti}",
            after.checks - before.checks,
            after.native - before.native,
            after.check_fail,
            after.lost,
            W * H
        );
        assert_eq!(
            code,
            Some(verdict::CHECK_OK),
            "ti={ti}: the list passed its check"
        );
        assert_eq!(after.checks, before.checks + 1, "ti={ti}: one check");
        assert_eq!(
            after.native,
            before.native + 1,
            "ti={ti}: the list ran natively"
        );
        assert_eq!(
            after.check_fail, before.check_fail,
            "ti={ti}: no check failure"
        );
        assert_eq!(after.lost, before.lost, "ti={ti}: nothing lost");
        assert!(
            hits > (W * H / 4) as usize,
            "ti={ti}: the draw samples table entry {ti}: {:?}",
            &px[..16]
        );
    }
    assert_eq!(rig.ex.stats().errors, 0, "no executor errors");
    println!("{fact}");
}
