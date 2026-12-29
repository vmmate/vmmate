//! Chunk mode (docs/designs/d3d12-parallel.md): lists recorded on chunk recorders (ahead of
//! time or on pool workers) and spliced into the device recorder in submission order give the
//! consumer the same effects as the same lists recorded on the device recorder. Lists start
//! from cleared state (the D3D12 contract), and effects are compared as a reference consumer
//! sees them: each draw and dispatch with the state it runs with, clears (load-action clears
//! included), uploads with their bytes, copies, in order. Pass splits and restated state are
//! not differences.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use vmmate_gpucmd::cmd::{BufferDesc, LoadAction, ShaderStage, UavDesc};
use vmmate_gpucmd::{Any, Cmd, Ext};

use super::{Rec, Scene, bind_triangle, recorder, settle, take, target, triangle_objects};
use crate::pool::{Pool, Taken};
use crate::recorder::chunk::{ChunkMaps, ChunkOut};
use crate::recorder::{HEAP_CHUNK, Recorder, Target};

/// The objects every list uses (made on the device recorder before the lists).
struct Objs {
    s: Scene,
    rt: [Target; 2],
    srv: u32,
    cb: u32,
    cs: u32,
    bufs: [u32; 3],
    big: u32,
    uavs: [u32; 2],
}

const BIG: usize = HEAP_CHUNK as usize + 4097;

fn objects(r: &mut Recorder) -> Objs {
    let s = triangle_objects(r);
    let (tex, t0) = target(r);
    let (_, t1) = target(r);
    let srv = r.create_view(
        vmmate_gpucmd::cmd::ViewKind::ShaderResource,
        vmmate_gpucmd::cmd::ViewDesc {
            resource: tex,
            format: t0.format,
            dimension: 4,
            slices: 1,
            ..Default::default()
        },
    );
    let cb = r.create_buffer(
        BufferDesc {
            size: 256,
            bind_flags: 4,
            ..Default::default()
        },
        None,
    );
    let cs = r.create_shader(ShaderStage::Compute, &[0xEE; 200]);
    let buf = |r: &mut Recorder, size: u32| {
        r.create_buffer(
            BufferDesc {
                size,
                bind_flags: 0x80 | 0x8,
                ..Default::default()
            },
            None,
        )
    };
    let bufs = [buf(r, 64 << 10), buf(r, 64 << 10), buf(r, 64 << 10)];
    let big = buf(r, BIG as u32);
    let uav = |r: &mut Recorder, resource: u32| {
        r.create_uav(UavDesc {
            resource,
            format: 39,
            dimension: 1,
            count: 16,
            flags: 1,
            ..Default::default()
        })
    };
    let uavs = [uav(r, bufs[0]), uav(r, bufs[1])];
    Objs {
        s,
        rt: [t0, t1],
        srv,
        cb,
        cs,
        bufs,
        big,
        uavs,
    }
}

/// One D3D11-level call (or a few) of a list's replay.
#[derive(Clone, Debug)]
enum Op {
    /// Render target `k` and the triangle's bindings.
    Target(usize),
    Clear(usize, [f32; 4]),
    /// A whole write of the inline constant buffer, bound to the vertex and compute stages
    /// (what `apply_consts` does with root constants).
    Consts(u8),
    /// 16 bytes of it (spoils a chunk that did not write it whole first).
    PartialConsts(u8),
    Srv(u32, bool),
    Draw(u32),
    /// `len` bytes (pattern `seed`) at the start of buffer `k`.
    Upload(usize, usize, u8),
    /// HEAP_CHUNK + 4097 bytes into the big buffer (split in two parts, both staged at the
    /// splice).
    BigUpload(u8),
    Copy(usize, usize),
    /// A copy of the inline constant buffer into buffer `k` (it stops being inline).
    CopyFromCb(usize),
    /// Compute UAV slot -> UAV `k` (None: unbound).
    Uav(u32, Option<usize>),
    Dispatch(u32),
    /// An object created inside the list (spoils a chunk).
    Create,
    /// D3D12 stream-output target: buffer 2 (true) or none.
    So(bool),
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31) ^ seed)
        .collect()
}

fn apply(r: &mut Recorder, o: &Objs, list: &[Op]) {
    r.clear_state();
    // `Replay::begin_list`: a list starts without stream-output targets
    if r.so12_bound() {
        r.so_targets12([(0, 0, 0, 0, 0); 4]);
    }
    for op in list {
        match *op {
            Op::Target(k) => {
                r.set_render_targets(&[o.rt[k]], None);
                bind_triangle(r, &o.s);
            }
            Op::Clear(k, c) => r.clear_render_target(o.rt[k].view, c),
            Op::Consts(v) => {
                r.update_buffer(o.cb, 0, &[v; 256]);
                r.set_constant_buffers(ShaderStage::Vertex, 0, &[o.cb]);
                r.set_constant_buffers(ShaderStage::Compute, 0, &[o.cb]);
            }
            Op::PartialConsts(v) => r.update_buffer(o.cb, 32, &[v; 16]),
            Op::Srv(slot, on) => {
                r.set_shader_resources(ShaderStage::Pixel, slot, &[if on { o.srv } else { 0 }])
            }
            Op::Draw(n) => r.draw(3 * n, 1, 0, 0),
            Op::Upload(k, len, seed) => r.update_buffer(o.bufs[k], 0, &pattern(len, seed)),
            Op::BigUpload(seed) => r.update_buffer(o.big, 0, &pattern(BIG, seed)),
            Op::Copy(d, s) => r.copy_resource(o.bufs[d], o.bufs[s]),
            Op::CopyFromCb(k) => r.copy_resource(o.bufs[k], o.cb),
            Op::Uav(slot, k) => r.set_uavs(
                ShaderStage::Compute,
                slot,
                &[k.map_or(0, |k| o.uavs[k])],
                None,
            ),
            Op::Dispatch(x) => {
                r.set_shader(ShaderStage::Compute, o.cs);
                r.dispatch(x, 1, 1);
            }
            Op::So(on) => {
                let mut t = [(0, 0, 0, 0, 0); 4];
                if on {
                    t[0] = (o.bufs[2], 0, 4096, 0, 0);
                }
                assert!(r.so_targets12(t));
            }
            Op::Create => {
                r.create_buffer(
                    BufferDesc {
                        size: 64,
                        bind_flags: 1,
                        ..Default::default()
                    },
                    None,
                );
            }
        }
    }
}

fn fnv(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &x| {
        (h ^ x as u64).wrapping_mul(0x100_0000_01b3)
    })
}

/// The reference consumer: the effects of a stream (see the module docs). Graphics state
/// restarts at each BeginPass (the stream contract), compute state (keys `cs*`) persists.
fn effects(recs: &[Rec]) -> Vec<String> {
    let mut st: BTreeMap<String, String> = BTreeMap::new();
    let mut out = Vec::new();
    let show = |st: &BTreeMap<String, String>, compute: bool| {
        st.iter()
            .filter(|(k, _)| k.starts_with("cs") == compute)
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let set = |st: &mut BTreeMap<String, String>, k: String, v: String, empty: bool| {
        if empty {
            st.remove(&k);
        } else {
            st.insert(k, v);
        }
    };
    let pre = |s: ShaderStage| {
        if s == ShaderStage::Compute {
            "cs".to_string()
        } else {
            format!("{s:?}.")
        }
    };
    for rec in recs {
        let c = rec.any();
        let data = rec.data.as_deref().map(fnv);
        match c {
            Any::Core(Cmd::BeginPass { colors, depth }) => {
                // compute state and stream-output targets persist across passes
                st.retain(|k, _| k.starts_with("cs") || k.starts_with("so"));
                let rtvs: Vec<u32> = colors.iter().map(|a| a.rtv).collect();
                st.insert("pass".into(), format!("{rtvs:?} {}", depth.dsv));
                for a in colors.iter() {
                    if a.load == LoadAction::Clear {
                        out.push(format!("clear {} {:?}", a.rtv, a.clear));
                    }
                }
            }
            Any::Core(Cmd::EndPass) => {
                st.remove("pass");
            }
            Any::Core(Cmd::ClearRenderTargetView { rtv, color }) => {
                out.push(format!("clear {rtv} {color:?}"))
            }
            Any::Core(Cmd::SetVertexBuffers {
                start_slot,
                buffers,
            }) => {
                for (i, b) in buffers.iter().enumerate() {
                    let k = format!("vb{}", start_slot as usize + i);
                    set(&mut st, k, format!("{b:?}"), b.buffer == 0);
                }
            }
            Any::Core(Cmd::SetConstantBuffer {
                stage,
                slot,
                buffer,
                offset,
                size,
            }) => {
                let k = format!("{}cb{slot}", pre(stage));
                set(&mut st, k, format!("{buffer}+{offset}:{size}"), buffer == 0);
            }
            Any::Core(Cmd::SetConstantBytes { stage, slot, bytes }) => {
                let k = format!("{}cb{slot}", pre(stage));
                set(&mut st, k, format!("bytes {:x}", fnv(bytes)), false);
            }
            Any::Core(Cmd::SetShaderResources {
                stage,
                start_slot,
                views,
            }) => {
                for (i, v) in views.iter().enumerate() {
                    let k = format!("{}srv{}", pre(stage), start_slot as usize + i);
                    set(&mut st, k, v.to_string(), v == 0);
                }
            }
            Any::Core(Cmd::SetSamplers {
                stage,
                start_slot,
                samplers,
            }) => {
                for (i, v) in samplers.iter().enumerate() {
                    let k = format!("{}smp{}", pre(stage), start_slot as usize + i);
                    set(&mut st, k, v.to_string(), v == 0);
                }
            }
            Any::Core(
                Cmd::SetState { .. }
                | Cmd::SetDynamic { .. }
                | Cmd::SetIndexBuffer { .. }
                | Cmd::SetViewports { .. }
                | Cmd::SetScissors { .. },
            ) => {
                st.insert(rec.op(), format!("{c:?}"));
            }
            Any::Core(Cmd::Draw { .. } | Cmd::DrawIndexed { .. }) => {
                out.push(format!("{c:?} | {}", show(&st, false)))
            }
            Any::Core(Cmd::UpdateSubresource {
                id,
                subresource,
                dst_box,
                ..
            }) => out.push(format!("update {id} {subresource} {dst_box:?} {data:?}")),
            Any::Core(Cmd::Fence { .. }) => {}
            Any::Core(_) => out.push(format!("{} {data:?}", rec.op())),
            Any::Ext(Ext::SetComputeShader { shader }) => {
                set(&mut st, "cs.shader".into(), shader.to_string(), shader == 0)
            }
            Any::Ext(Ext::SetUnorderedAccessViews {
                stage,
                start_slot,
                views,
                ..
            }) => {
                for (i, v) in views.iter().enumerate() {
                    let k = format!("{}uav{}", pre(stage), start_slot as usize + i);
                    set(&mut st, k, v.to_string(), v == 0);
                }
            }
            Any::Ext(Ext::SetStreamOutputTargets12 { buffers, .. }) => set(
                &mut st,
                "so".into(),
                format!("{buffers:?}"),
                buffers.iter().all(|&b| b == 0),
            ),
            Any::Ext(Ext::SetGeometryShader { shader }) => {
                set(&mut st, "gs".into(), shader.to_string(), shader == 0)
            }
            Any::Ext(Ext::Dispatch { .. } | Ext::DispatchIndirect { .. }) => {
                out.push(format!("{c:?} | {}", show(&st, true)))
            }
            Any::Ext(_) => out.push(format!("{c:?}")),
        }
    }
    out
}

/// The lists recorded on the device recorder, in order: the reference.
fn serial(lists: &[Vec<Op>]) -> Vec<String> {
    let (mut r, log) = recorder();
    let o = objects(&mut r);
    settle(&mut r, &log);
    for l in lists {
        apply(&mut r, &o, l);
    }
    r.flush();
    effects(&take(&log))
}

/// The device recorder (behind its mutex, as the COM layer holds it) with the objects made.
fn device() -> (Arc<Mutex<Recorder>>, super::Log, Objs) {
    let (mut r, log) = recorder();
    let o = objects(&mut r);
    settle(&mut r, &log);
    (Arc::new(Mutex::new(r)), log, o)
}

/// Lists `chunked(i)` recorded on chunk recorders, all before the first splice (the device
/// moves on meanwhile), the rest on the device; then spliced or replayed in order. Returns the
/// effects and the spoiled chunks.
fn parallel(lists: &[Vec<Op>], chunked: impl Fn(usize) -> bool) -> (Vec<String>, usize) {
    let (dev, log, o) = device();
    let cfg = Recorder::chunk_cfg(&dev).expect("cfg");
    let chunks: Vec<Option<Result<ChunkOut, &str>>> = (0..lists.len())
        .map(|i| {
            chunked(i).then(|| {
                let mut c = Recorder::new_chunk(&cfg, None).expect("chunk recorder");
                assert!(c.is_chunk());
                apply(&mut c, &o, &lists[i]);
                c.finish_chunk()
            })
        })
        .collect();
    let mut spoiled = 0;
    for (i, c) in chunks.iter().enumerate() {
        let mut d = dev.lock().unwrap();
        match c {
            Some(Ok(out)) => {
                d.splice(out);
            }
            Some(Err(_)) => {
                spoiled += 1;
                apply(&mut d, &o, &lists[i]);
            }
            None => apply(&mut d, &o, &lists[i]),
        }
    }
    dev.lock().unwrap().flush();
    (effects(&take(&log)), spoiled)
}

fn lists_a() -> Vec<Vec<Op>> {
    use Op::*;
    vec![
        vec![
            Target(0),
            Clear(0, [1.0, 0.0, 0.0, 1.0]),
            Consts(1),
            Srv(2, true),
            Draw(1),
            Uav(1, Some(0)),
            Dispatch(4),
            Clear(1, [0.0, 1.0, 0.0, 1.0]),
        ],
        vec![
            Target(1),
            Consts(2),
            Draw(2),
            Upload(0, 100, 7),
            Upload(1, 9000, 8),
            Dispatch(2),
            Copy(2, 1),
            Target(0),
            Draw(1),
        ],
        vec![
            Target(0),
            Draw(3),
            Consts(3),
            PartialConsts(9),
            Draw(1),
            Uav(0, Some(1)),
            Dispatch(1),
            BigUpload(5),
            Clear(0, [0.0, 0.0, 1.0, 1.0]),
        ],
        vec![Dispatch(3), Target(1), Srv(2, false), Draw(1)],
    ]
}

#[test]
fn spliced_chunks_have_the_serial_effects() {
    let lists = lists_a();
    let want = serial(&lists);
    assert!(want.iter().filter(|e| e.starts_with("Core(Draw")).count() >= 6);
    for mask in 0..(1u32 << lists.len()) {
        let (got, spoiled) = parallel(&lists, |i| mask & (1 << i) != 0);
        assert_eq!(spoiled, 0, "mask {mask:b}");
        assert_eq!(got, want, "mask {mask:b}");
    }
}

#[test]
fn a_chunk_starts_with_its_compute_state_unknown() {
    use Op::*;
    // list 1 dispatches with UAV 1 unbound after list 0 bound it: the consumer must see it
    // unbound whichever list was a chunk
    let lists = vec![
        vec![Uav(1, Some(0)), Uav(2, Some(1)), Dispatch(1)],
        vec![Uav(2, Some(1)), Dispatch(2)],
        vec![Dispatch(3)],
    ];
    let want = serial(&lists);
    assert!(
        want[1].contains("csuav2=") && !want[1].contains("csuav1="),
        "{want:?}"
    );
    for mask in 0..8 {
        assert_eq!(
            parallel(&lists, |i| mask & (1 << i) != 0).0,
            want,
            "mask {mask:b}"
        );
    }
}

#[test]
fn spoiled_chunks_replay_on_the_device_with_the_serial_effects() {
    use Op::*;
    let lists = vec![
        vec![Target(0), Consts(4), Draw(1)],
        // a partial write of constants the chunk never wrote: their other bytes may be stale
        vec![Target(0), PartialConsts(5), Draw(1)],
        vec![Target(1), Create, Draw(1)],
        vec![Target(1), Consts(6), Draw(2)],
    ];
    let want = serial(&lists);
    let (got, spoiled) = parallel(&lists, |_| true);
    assert_eq!(spoiled, 2);
    assert_eq!(got, want);
}

#[test]
fn constants_a_chunk_wrote_reach_a_buffer_materialised_before_its_splice() {
    use Op::*;
    // list 0 (direct) materialises the constant buffer on the device after list 1's chunk
    // copied it inline; list 2 copies what the GPU buffer holds
    let lists = vec![vec![CopyFromCb(0)], vec![Consts(7)], vec![CopyFromCb(1)]];
    let want = serial(&lists);
    assert!(want.iter().any(|e| e.starts_with("update ")), "{want:?}");
    for mask in 0..8 {
        assert_eq!(
            parallel(&lists, |i| mask & (1 << i) != 0).0,
            want,
            "mask {mask:b}"
        );
    }
}

#[test]
fn a_spliced_chunk_draws_without_the_previous_lists_stream_output() {
    use Op::*;
    // list 0 binds stream output (a serial class: on the device); list 1 only draws
    let lists = vec![
        vec![Target(0), So(true), Draw(1)],
        vec![Target(0), Draw(2)],
        vec![Target(1), So(true), Draw(1)],
        vec![Target(1), Draw(1)],
    ];
    let want = serial(&lists);
    let draws: Vec<&String> = want.iter().filter(|e| e.starts_with("Core(Draw")).collect();
    assert_eq!(draws.len(), 4);
    assert!(
        draws[0].contains(" so=") && !draws[1].contains(" so="),
        "{want:?}"
    );
    let (got, spoiled) = parallel(&lists, |i| i % 2 == 1);
    assert_eq!(spoiled, 0);
    assert_eq!(got, want);
}

#[test]
fn an_executes_chunks_share_one_byte_budget() {
    use Op::*;
    let (dev, _log, o) = device();
    // room for about one big upload (HEAP_CHUNK + 4097 bytes of records) at a time
    let cfg = Recorder::chunk_cfg(&dev).unwrap().with_budget(3 * BIG / 2);
    let record = |list: &[Op]| {
        let mut c = Recorder::new_chunk(&cfg, None).unwrap();
        apply(&mut c, &o, list);
        c.finish_chunk()
    };
    let a = record(&[BigUpload(1)]).expect("fits the budget");
    assert!(cfg.budget_used() >= a.bytes());
    // a second one while the first is not spliced yet spoils, and gives its bytes back
    assert!(record(&[BigUpload(2)]).is_err());
    let after_spoil = cfg.budget_used();
    assert!(after_spoil < BIG * 3 / 2 && after_spoil >= a.bytes());
    // small chunks still fit beside it
    let b = record(&[Upload(0, 100, 3), Dispatch(1)]).expect("small chunk");
    dev.lock().unwrap().splice(&a);
    drop(a);
    let c = record(&[BigUpload(3)]).expect("fits once the first is gone");
    drop((b, c));
    assert_eq!(cfg.budget_used(), 0);
}

#[test]
fn large_uploads_are_split_and_staged_at_the_splice() {
    use Op::*;
    let lists = vec![vec![BigUpload(1), Upload(0, 5000, 2)], vec![BigUpload(3)]];
    let want = serial(&lists);
    assert_eq!(want.iter().filter(|e| e.starts_with("update")).count(), 5);
    let (got, spoiled) = parallel(&lists, |_| true);
    assert_eq!(spoiled, 0);
    assert_eq!(got, want);
}

#[test]
fn a_chunk_records_nothing_into_the_device_ring() {
    let (dev, log, o) = device();
    let cfg = Recorder::chunk_cfg(&dev).unwrap();
    let mut c = Recorder::new_chunk(&cfg, None).unwrap();
    apply(&mut c, &o, &lists_a()[1]);
    let out = c.finish_chunk().unwrap();
    assert!(out.commands() > 10 && out.bytes() > 9000);
    dev.lock().unwrap().flush();
    assert!(effects(&take(&log)).is_empty());
}

#[test]
fn chunk_ids_come_from_the_device_counter() {
    let (dev, _log, _o) = device();
    let cfg = Recorder::chunk_cfg(&dev).unwrap();
    let mut c = Recorder::new_chunk(&cfg, None).unwrap();
    let a = dev.lock().unwrap().alloc_id();
    let b = c.alloc_id();
    let d = dev.lock().unwrap().alloc_id();
    assert!(a < b && b < d, "{a} {b} {d}");
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn random_list(g: &mut Rng) -> Vec<Op> {
    let mut l = Vec::new();
    if g.below(8) != 0 {
        l.push(Op::Target(g.below(2) as usize));
    }
    for _ in 0..g.below(40) + 1 {
        let op = match g.below(100) {
            0..=9 => Op::Target(g.below(2) as usize),
            10..=17 => Op::Clear(g.below(2) as usize, [g.below(4) as f32, 0.0, 0.0, 1.0]),
            18..=29 => Op::Consts(g.below(256) as u8),
            30..=31 => Op::PartialConsts(g.below(256) as u8),
            32..=37 => Op::Srv(g.below(4) as u32, g.below(2) == 0),
            38..=57 => Op::Draw(g.below(3) as u32 + 1),
            58..=67 => Op::Upload(
                g.below(3) as usize,
                g.below(12_000) as usize + 1,
                g.below(256) as u8,
            ),
            68..=71 => {
                let d = g.below(3) as usize;
                Op::Copy(d, (d + 1 + g.below(2) as usize) % 3)
            }
            72..=81 => Op::Uav(
                g.below(3) as u32,
                (g.below(3) != 0).then(|| g.below(2) as usize),
            ),
            82..=98 => Op::Dispatch(g.below(8) as u32 + 1),
            _ => Op::Create,
        };
        l.push(op);
    }
    l
}

fn spawn_std(name: &str, f: Box<dyn FnOnce() + Send>) -> bool {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(f)
        .is_ok()
}

/// Many Executes of random lists through the pool: workers record chunks with random delays,
/// the submitting thread splices them in order or replays the rest; the effects equal the
/// serial recording's.
#[test]
fn stress_random_lists_through_the_pool_have_the_serial_effects() {
    // each worker keeps its chunk recorder's mappings between lists (as the DLL's pool does)
    let pool: Pool<Option<ChunkMaps>, Result<ChunkOut, &'static str>> =
        Pool::new(3, spawn_std, Arc::new(|| Some(None)));
    let mut g = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut total, mut parallel_lists, mut spoiled_lists) = (0, 0, 0);
    let (mut draws, mut dispatches) = (0, 0);
    for round in 0..12 {
        let lists: Vec<Vec<Op>> = (0..g.below(24) + 2).map(|_| random_list(&mut g)).collect();
        let delays: Vec<u64> = lists.iter().map(|_| g.below(300)).collect();
        let eligible: Vec<bool> = lists.iter().map(|_| g.below(5) != 0).collect();
        let want = serial(&lists);
        let (dev, log, o) = device();
        let cfg = Recorder::chunk_cfg(&dev).unwrap();
        let job = |w: &mut Option<ChunkMaps>, i: usize| {
            std::thread::sleep(Duration::from_micros(delays[i]));
            let mut c = Recorder::new_chunk(&cfg, w.take())?;
            apply(&mut c, &o, &lists[i]);
            let out = c.finish_chunk();
            *w = c.into_chunk_maps();
            Some(out)
        };
        let st = pool.run(
            lists.len(),
            |i| eligible[i],
            &job,
            |i, t| {
                let mut d = dev.lock().unwrap();
                match t {
                    Taken::Done(Ok(out)) => {
                        d.splice(&out);
                    }
                    Taken::Done(Err(_)) => {
                        spoiled_lists += 1;
                        apply(&mut d, &o, &lists[i]);
                    }
                    Taken::Direct | Taken::Spoiled => apply(&mut d, &o, &lists[i]),
                }
            },
        );
        dev.lock().unwrap().flush();
        assert_eq!(effects(&take(&log)), want, "round {round}");
        draws += want.iter().filter(|e| e.starts_with("Core(Draw")).count();
        dispatches += want
            .iter()
            .filter(|e| e.starts_with("Ext(Dispatch"))
            .count();
        total += lists.len();
        parallel_lists += st.parallel as usize;
    }
    assert!(total > 100, "{total}");
    assert!(parallel_lists > total / 4, "{parallel_lists} of {total}");
    assert!(spoiled_lists > 0);
    assert!(
        draws > 200 && dispatches > 100,
        "{draws} draws, {dispatches} dispatches"
    );
}

#[test]
fn a_worker_reuses_its_chunk_mappings() {
    let lists = lists_a();
    let want = serial(&lists[..2]);
    let (dev, log, o) = device();
    let cfg = Recorder::chunk_cfg(&dev).unwrap();
    assert!(!dev.lock().unwrap().is_chunk());
    let mut c = Recorder::new_chunk(&cfg, None).unwrap();
    apply(&mut c, &o, &lists[0]);
    let a = c.finish_chunk().unwrap();
    let maps = c.into_chunk_maps().expect("a chunk recorder's mappings");
    let ring = maps.ring_addr();
    let mut c = Recorder::new_chunk(&cfg, Some(maps)).unwrap();
    apply(&mut c, &o, &lists[1]);
    let b = c.finish_chunk().unwrap();
    assert_eq!(c.into_chunk_maps().unwrap().ring_addr(), ring);
    {
        let mut d = dev.lock().unwrap();
        d.splice(&a);
        d.splice(&b);
        d.flush();
    }
    assert_eq!(effects(&take(&log)), want);
    // the device recorder has no chunk mappings to give
    let (r, _) = recorder();
    assert!(r.into_chunk_maps().is_none());
}

/// F1: the pass a splice splits is the executor's merge case (vmmate-gpu passes.rs): the
/// next chunk's BeginPass has the same attachments and loads them, and a clear a chunk left
/// pending goes out right before it (the executor folds it into the load action).
#[test]
fn a_splice_leaves_the_executors_pass_merge_case() {
    use Op::*;
    let (dev, log, o) = device();
    let cfg = Recorder::chunk_cfg(&dev).unwrap();
    let record = |list: &[Op]| {
        let mut c = Recorder::new_chunk(&cfg, None).unwrap();
        apply(&mut c, &o, list);
        c.finish_chunk().unwrap()
    };
    let a = record(&[Target(0), Draw(1)]);
    let b = record(&[Target(0), Draw(2), Clear(0, [0.5, 0.0, 0.0, 1.0])]);
    let c = record(&[Target(0), Draw(1)]);
    {
        let mut d = dev.lock().unwrap();
        for x in [&a, &b, &c] {
            d.splice(x);
        }
        d.flush();
    }
    let recs = take(&log);
    let cmds: Vec<Cmd> = recs
        .iter()
        .filter_map(|r| match r.any() {
            Any::Core(
                c @ (Cmd::BeginPass { .. } | Cmd::EndPass | Cmd::ClearRenderTargetView { .. }),
            ) => Some(c),
            _ => None,
        })
        .collect();
    let passes: Vec<(Vec<u32>, Vec<LoadAction>)> = cmds
        .iter()
        .filter_map(|c| match c {
            Cmd::BeginPass { colors, .. } => Some((
                colors.iter().map(|a| a.rtv).collect(),
                colors.iter().map(|a| a.load).collect(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(passes.len(), 3, "{cmds:?}");
    for p in &passes[1..] {
        assert_eq!(p.0, passes[0].0, "same attachments: {cmds:?}");
        assert!(
            p.1.iter().all(|&l| l == LoadAction::Load),
            "loaded: {cmds:?}"
        );
    }
    // b's pending clear is the last thing before c's BeginPass
    let at = cmds
        .iter()
        .rposition(|c| matches!(c, Cmd::BeginPass { .. }))
        .unwrap();
    assert!(
        matches!(&cmds[at - 1], Cmd::ClearRenderTargetView { rtv, .. } if *rtv == o.rt[0].view),
        "{cmds:?}"
    );
}

#[test]
fn chunk_upload_flushes_held_clear_before_update() {
    let (mut r, log) = recorder();
    let (tex, rt) = target(&mut r);
    settle(&mut r, &log);
    let dev = Arc::new(Mutex::new(r));
    let cfg = Recorder::chunk_cfg(&dev).unwrap();
    let color = [1.0, 0.0, 1.0, 1.0];
    let texels = [0x66u8; 4 * 4 * 4];
    let mut c = Recorder::new_chunk(&cfg, None).unwrap();
    c.set_render_targets(&[rt], None);
    c.clear_render_target(rt.view, color);
    c.update_subresource(
        tex,
        0,
        Some(vmmate_gpucmd::cmd::Box3 {
            left: 0,
            top: 0,
            front: 0,
            right: 4,
            bottom: 4,
            back: 1,
        }),
        vmmate_gpucmd::cmd::Box3 {
            right: 64,
            bottom: 64,
            back: 1,
            ..Default::default()
        },
        &crate::recorder::Upload {
            src: &texels,
            src_pitch: 16,
            row_bytes: 16,
            rows: 4,
            block: 1,
        },
    );
    let out = c.finish_chunk().unwrap();
    {
        let mut d = dev.lock().unwrap();
        d.splice(&out);
        d.flush();
    }
    let recs = take(&log);
    assert_eq!(
        super::ops(&recs),
        ["ClearRenderTargetView", "UpdateSubresource", "Fence"]
    );
    assert_eq!(
        recs[0].cmd(),
        Cmd::ClearRenderTargetView {
            rtv: rt.view,
            color
        }
    );
}

// D3D11 deferred contexts' chunks (docs/designs/d3d11-deferred-par.md)
#[path = "chunk11_tests.rs"]
mod chunk11_tests;
