//! GPU probes of the Metal 4 command bindings (docs/designs/d3d12-mtl4.md §13.3):
//! hand-written MSL without loops, bounded work and bounded waits, each run in a child process
//! with Metal's API validation on (`MTL_DEBUG_LAYER=1`, assertions abort).
//!
//! Gate line copied from scripts/check.sh (these tests run in it):
//!   gpu_gate "tests metal d3d9" cargo test -p vmmate-metal -p vmmate-d3d9 -- --test-threads=1
//! Run alone (outside FPS windows, never while ~/.vmmate/locks/quiet exists):
//!   scripts/with-lock.sh gpu-tests scripts/nocrash.sh cargo test -p vmmate-metal -p vmmate-d3d9 \
//!     -- --test-threads=1 --include-ignored --nocapture mtl4probe::
//!
//! Probes that record an undocumented fact rather than check our code are `#[ignore]` (run with
//! `--include-ignored`); their outcomes are written to the S1 STATE file and the plan's
//! "S1 probe facts" section. Every probe prints `FACT <probe>: ...` lines.
//!
//! Every wait is on the CPU and bounded (5 s); no Metal command waits on the GPU. A child still
//! running after 120 s is left alone.

use crate::{
    ArgumentTable, ArgumentTableDesc, Buffer, Device, Load, Mtl4Allocator, Mtl4CommandBuffer,
    Mtl4Pass, Mtl4PipelineDesc, Mtl4Queue, PassColor, PipelineDesc, PixelFormat, Primitive,
    RenderEncoderOptions, RenderPipeline, RenderStages, ResidencySet, SharedEvent, Stages,
    StorageMode, StoreAction, Texture, TextureUsage, TimestampGranularity, VertexAttribute,
    VertexFormat, VertexLayout, Visibility,
};
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const CHILD: &str = "VMMATE_MTL4_PROBE_CHILD";
const GPU_WAIT: Duration = Duration::from_secs(5);

fn is_child() -> bool {
    std::env::var_os(CHILD).is_some()
}

/// Reruns test `name` of this binary in a child (validation on or off) and returns whether it
/// passed and its output.
fn run_child(name: &str, validation: bool) -> (bool, String) {
    let exe = std::env::current_exe().expect("test binary");
    let mut cmd = Command::new(exe);
    cmd.args([
        name,
        "--exact",
        "--test-threads=1",
        "--nocapture",
        "--include-ignored",
    ])
    .env(CHILD, "1")
    .env(vmmate_gpulock::HELD_BY_VAR, std::process::id().to_string())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    if validation {
        cmd.env("MTL_DEBUG_LAYER", "1")
            .env("MTL_DEBUG_LAYER_ERROR_MODE", "assert")
            .env("MTL_DEBUG_LAYER_WARNING_MODE", "nslog");
    } else {
        cmd.env_remove("MTL_DEBUG_LAYER");
    }
    let mut child = cmd.spawn().expect("start the probe child");
    let pipe = |r: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut s = String::new();
            if let Some(mut r) = r {
                let _ = r.read_to_string(&mut s);
            }
            s
        })
    };
    let out = pipe(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let err = pipe(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let end = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(s) = child.try_wait().expect("child status") {
            break s;
        }
        assert!(
            Instant::now() < end,
            "probe child {} ({name}) still running after 120 s: left running, not killed",
            child.id()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let text = format!(
        "{}{}",
        out.join().unwrap_or_default(),
        err.join().unwrap_or_default()
    );
    // libtest prints a child's first line after its "test <name> ... " prefix
    for l in text
        .lines()
        .filter_map(|l| l.find("FACT ").map(|i| &l[i..]))
    {
        eprintln!("{l} [validation {}]", if validation { "on" } else { "off" });
    }
    if validation {
        assert!(
            text.contains("Metal API Validation Enabled"),
            "the validation layer did not load:\n{text}"
        );
    }
    let passed = status.success() && !text.contains("failed assertion");
    (passed, text)
}

/// A probe whose child must pass under validation.
fn must_pass(name: &str) {
    let (ok, text) = run_child(name, true);
    assert!(ok, "{name} failed under Metal validation:\n{text}");
}

/// The first validation assertion in `text` (one line), if any.
fn assertion(text: &str) -> Option<String> {
    text.lines()
        .find(|l| l.contains("failed assertion"))
        .map(|l| l.trim().chars().take(400).collect())
}

/// Everything a probe needs: device, MTL4 queue and objects, a residency set on the queue.
struct Rig {
    dev: Device,
    queue: Mtl4Queue,
    alloc: Mtl4Allocator,
    cb: Mtl4CommandBuffer,
    set: ResidencySet,
    event: SharedEvent,
    serial: u64,
}

impl Rig {
    /// None (with a FACT line) where this Mac has no Metal 4 command buffers.
    fn new(probe: &str) -> Option<Rig> {
        let dev = Device::system_default().expect("Metal device");
        if let Some(why) = dev.mtl4_commands_unavailable() {
            println!("FACT {probe}: skipped, no Metal 4 command buffers: {why}");
            return None;
        }
        let queue = dev.new_mtl4_queue("mtl4probe").expect("MTL4 queue");
        let set = dev.new_residency_set(16).expect("residency set");
        queue.add_residency_set(&set);
        Some(Rig {
            alloc: dev.new_mtl4_allocator().expect("allocator"),
            cb: dev.new_mtl4_command_buffer().expect("command buffer"),
            event: dev.new_shared_event().expect("event"),
            queue,
            set,
            dev,
            serial: 0,
        })
    }

    fn buffer(&self, bytes: &[u8]) -> Buffer {
        let b = self.dev.new_buffer_with_bytes(bytes).expect("buffer");
        self.set.add_buffer(&b);
        b
    }

    fn target(&self, w: u32, h: u32) -> Texture {
        let t = self
            .dev
            .new_texture_2d(
                PixelFormat::Rgba8Unorm,
                w,
                h,
                TextureUsage::RENDER_TARGET,
                StorageMode::Shared,
            )
            .expect("render target");
        self.set.add_texture(&t);
        t
    }

    fn table(&self) -> ArgumentTable {
        self.dev
            .new_argument_table(&ArgumentTableDesc {
                max_buffers: 8,
                max_textures: 0,
                max_samplers: 0,
                initialize_bindings: false,
                attribute_strides: true,
            })
            .expect("argument table")
    }

    /// Commits the rig's ended buffer, signals the next serial and waits for it (bounded).
    fn submit(&mut self) -> bool {
        self.set.commit();
        self.queue.commit(&[&self.cb]).expect("commit");
        self.serial += 1;
        self.queue.signal_event(&self.event, self.serial);
        self.event.wait(self.serial, GPU_WAIT)
    }
}

fn floats(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

fn u32s(b: &Buffer, n: usize) -> Vec<u32> {
    let mut out = vec![0u8; n * 4];
    b.read(0, &mut out).expect("read back");
    out.as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect()
}

fn color<'a>(t: &'a Texture, load: Load, store: StoreAction) -> [Option<PassColor<'a>>; 1] {
    [Some(PassColor {
        texture: t,
        level: 0,
        slice: 0,
        load,
        store,
        resolve: None,
    })]
}

const TRIANGLE: &str = "#include <metal_stdlib>
using namespace metal;
struct In { float2 pos [[attribute(0)]]; };
struct V { float4 pos [[position]]; };
vertex V vs_main(In in [[stage_in]]) { V o; o.pos = float4(in.pos, 0.0, 1.0); return o; }
fragment float4 ps_main(constant float4& color [[buffer(0)]]) { return color; }
";

/// (a) One triangle into a 4x4 target through an MTL4 render encoder: the vertex buffer bound
/// by address with a dynamic stride (MTLBufferLayoutStrideDynamic), the colour as a root
/// record by `setAddress`; once with a classic pipeline, once with an MTL4-compiler one.
#[test]
fn a_triangle_draws_through_root_addresses() {
    vmmate_gpulock::gpu_test_guard!();
    if !is_child() {
        return must_pass("mtl4probe::a_triangle_draws_through_root_addresses");
    }
    let Some(mut rig) = Rig::new("a") else { return };
    let lib = rig.dev.compile(TRIANGLE).expect("MSL");
    let (vs, ps) = (
        lib.function("vs_main").unwrap(),
        lib.function("ps_main").unwrap(),
    );
    let attrs = [VertexAttribute {
        location: 0,
        format: VertexFormat::FLOAT2,
        buffer: 1,
        offset: 0,
    }];
    let layouts = [VertexLayout {
        buffer: 1,
        stride: crate::DYNAMIC_STRIDE,
        instance_step_rate: 0,
    }];
    let colors = [Some(PixelFormat::Rgba8Unorm)];
    let classic = rig
        .dev
        .new_render_pipeline(&PipelineDesc {
            vertex: &vs,
            fragment: Some(&ps),
            colors: &colors,
            depth: None,
            blend: &[],
            alpha_to_coverage: false,
            samples: 1,
            input_primitive: None,
            attributes: &attrs,
            layouts: &layouts,
        })
        .expect("classic pipeline with a dynamic stride");
    let compiler = rig.dev.new_mtl4_compiler().expect("MTL4 compiler");
    let lib4 = compiler.compile(TRIANGLE).expect("MSL (MTL4 compiler)");
    let mtl4 = compiler
        .new_render_pipeline(&Mtl4PipelineDesc {
            vertex: (&lib4, "vs_main"),
            fragment: Some((&lib4, "ps_main")),
            colors: &colors,
            blend: &[],
            samples: 1,
            alpha_to_coverage: false,
            input_primitive: None,
            attributes: &attrs,
            layouts: &layouts,
        })
        .expect("MTL4 compiler pipeline with a dynamic stride");
    // a covering triangle, 16 bytes per vertex (x, y and padding): the stride is per binding
    let verts = rig.buffer(&floats(&[
        -1.0, -1.0, 9.0, 9.0, 3.0, -1.0, 9.0, 9.0, -1.0, 3.0, 9.0, 9.0,
    ]));
    let root = rig.buffer(&floats(&[0.2, 0.4, 0.6, 1.0, 0.8, 0.6, 0.4, 1.0]));
    for (i, p) in [&classic, &mtl4].into_iter().enumerate() {
        let target = rig.target(4, 4);
        let mut table = rig.table();
        rig.cb.begin(&rig.alloc).expect("begin");
        // the second pass decides its store action late (MTLStoreActionUnknown)
        let store = [StoreAction::Store, StoreAction::Unknown][i];
        let cs = color(&target, Load::Clear([0.0; 4]), store);
        let e = rig
            .cb
            .render_pass(
                &Mtl4Pass {
                    colors: &cs,
                    ..Mtl4Pass::default()
                },
                RenderEncoderOptions::NONE,
            )
            .expect("render pass");
        e.set_pipeline(p);
        e.set_viewport([0.0, 0.0, 4.0, 4.0, 0.0, 1.0]);
        table
            .set_address(0, root.gpu_address() + 16 * i as u64)
            .unwrap();
        table
            .set_address_stride(1, verts.gpu_address(), 16)
            .unwrap();
        e.set_argument_table(&table, RenderStages::VERTEX | RenderStages::FRAGMENT);
        e.draw(Primitive::Triangle, 0, 3, 1, 0);
        assert!(
            e.set_color_store_action(0, StoreAction::MultisampleResolve)
                .is_err(),
            "no resolve texture"
        );
        assert_eq!(
            e.set_color_store_action(0, StoreAction::Store).is_ok(),
            store == StoreAction::Unknown,
            "only an undecided attachment takes a store action"
        );
        assert!(e.set_color_store_action(0, StoreAction::Store).is_err());
        rig.cb.end().expect("end");
        assert!(rig.submit(), "GPU timeout");
        rig.alloc.reset().unwrap();
        let px = target.read_all().expect("pixels");
        let want: [u8; 4] = if i == 0 {
            [51, 102, 153, 255]
        } else {
            [204, 153, 102, 255]
        };
        assert!(
            px.as_chunks::<4>().0.iter().all(|c| *c == want),
            "pipeline {i}: {:?}",
            &px[..16]
        );
    }
    println!(
        "FACT a: classic and MTL4-compiler pipelines with dynamic vertex strides draw on an MTL4 render encoder; root record by setAddress, VB by setAddress:attributeStride: (allocator {} bytes)",
        rig.alloc.allocated_size()
    );
}

/// (b) A completed MTL4 command buffer (a 256-byte fill) committed a second time: does
/// validation object, does Metal run it again? The plan never relies on it (§13 H3).
#[test]
#[ignore = "S1 fact probe (undocumented recommit); run with --include-ignored"]
fn b_recommit_of_a_completed_buffer() {
    vmmate_gpulock::gpu_test_guard!();
    let name = "mtl4probe::b_recommit_of_a_completed_buffer";
    if !is_child() {
        for validation in [true, false] {
            let (ok, text) = run_child(name, validation);
            match (ok, assertion(&text)) {
                (_, Some(a)) => eprintln!("FACT b: validation rejects the recommit: {a}"),
                (false, None) => match text.lines().find(|l| l.contains("Assertion failed:")) {
                    Some(l) => eprintln!("FACT b: the driver aborts the recommit: {}", l.trim()),
                    None => panic!("recommit probe failed:\n{text}"),
                },
                (true, None) => {}
            }
        }
        return;
    }
    let Some(mut rig) = Rig::new("b") else { return };
    let buf = rig.buffer(&[0u8; 256]);
    rig.cb.begin(&rig.alloc).unwrap();
    let e = rig.cb.compute().unwrap();
    e.copies().fill_buffer(&buf, 0, 256, 0xAB).unwrap();
    rig.cb.end().unwrap();
    assert!(rig.submit(), "first commit timed out");
    assert_eq!(u32s(&buf, 1)[0], 0xABAB_ABAB);
    buf.write(0, &[0u8; 256]).unwrap();
    println!("FACT b: committing the completed buffer again (raw commit:count:)");
    let f = msg!(unsafe extern "C" fn(crate::Id, crate::Sel, *const crate::Id, usize));
    let raw = rig.cb.raw();
    // SAFETY: a live queue and a live, ended and completed command buffer (the probe's subject).
    unsafe { f(rig.queue.raw(), sel!("commit:count:"), &raw, 1) };
    rig.serial += 1;
    rig.queue.signal_event(&rig.event, rig.serial);
    let done = rig.event.wait(rig.serial, GPU_WAIT);
    let v = u32s(&buf, 1)[0];
    println!(
        "FACT b: second commit accepted by the API; event reached: {done}; the fill ran again: {}",
        v == 0xABAB_ABAB
    );
}

const COPY_KERNEL: &str = "#include <metal_stdlib>
using namespace metal;
kernel void cs_main(device const uint* src [[buffer(0)]], device uint* dst [[buffer(1)]],
                    uint i [[thread_position_in_grid]]) { dst[i] = src[i] + 1u; }
";

/// (c) Residency through the command buffer (no queue set): `useResidencySet:` after
/// `beginCommandBufferWithAllocator:` (what the plan does) and before it (which begin drops,
/// MTL4CommandBuffer.h; Apple forum 840795). A classic compute pipeline on the MTL4 encoder.
#[test]
fn c_residency_after_begin_serves_a_compute_read() {
    vmmate_gpulock::gpu_test_guard!();
    let name = "mtl4probe::c_residency_after_begin_serves_a_compute_read";
    if !is_child() {
        return must_pass(name);
    }
    if residency_probe(false) {
        println!("FACT c: useResidencySet after begin: the kernel read and wrote its buffers");
    }
}

/// (c, second half) `useResidencySet:` called before `begin`.
#[test]
#[ignore = "S1 fact probe (residency set used before begin); run with --include-ignored"]
fn c_residency_before_begin() {
    vmmate_gpulock::gpu_test_guard!();
    let name = "mtl4probe::c_residency_before_begin";
    if !is_child() {
        for validation in [true, false] {
            let (ok, text) = run_child(name, validation);
            match (ok, assertion(&text)) {
                (_, Some(a)) => eprintln!("FACT c: validation rejects use before begin: {a}"),
                (false, None) => panic!("residency probe failed:\n{text}"),
                (true, None) => {}
            }
        }
        return;
    }
    residency_probe(true);
}

/// Runs the copy kernel over 64 words with the buffers resident only through a set used by
/// the command buffer (before or after begin); true when it ran correctly (Metal 4 present).
fn residency_probe(before_begin: bool) -> bool {
    let probe = if before_begin { "c-before" } else { "c" };
    let dev = Device::system_default().expect("Metal device");
    if let Some(why) = dev.mtl4_commands_unavailable() {
        println!("FACT {probe}: skipped: {why}");
        return false;
    }
    let queue = dev.new_mtl4_queue("mtl4probe-c").unwrap();
    let alloc = dev.new_mtl4_allocator().unwrap();
    let mut cb = dev.new_mtl4_command_buffer().unwrap();
    let event = dev.new_shared_event().unwrap();
    let set = dev.new_residency_set(4).unwrap();
    let src: Vec<u8> = (0..64u32).flat_map(|i| (i * 3).to_le_bytes()).collect();
    let a = dev.new_buffer_with_bytes(&src).unwrap();
    let b = dev.new_buffer(256).unwrap();
    set.add_buffer(&a);
    set.add_buffer(&b);
    set.commit();
    let lib = dev.compile(COPY_KERNEL).unwrap();
    let pipe = dev
        .new_compute_pipeline(&lib.function("cs_main").unwrap())
        .expect("classic compute pipeline");
    let mut table = dev
        .new_argument_table(&ArgumentTableDesc {
            max_buffers: 2,
            max_textures: 0,
            max_samplers: 0,
            initialize_bindings: false,
            attribute_strides: false,
        })
        .unwrap();
    if before_begin {
        let f = msg!(unsafe extern "C" fn(crate::Id, crate::Sel, crate::Id));
        // SAFETY: a live, idle MTL4 command buffer and a live set (the probe's subject).
        unsafe { f(cb.raw(), sel!("useResidencySet:"), set.raw()) };
        cb.begin(&alloc).unwrap();
    } else {
        cb.begin(&alloc).unwrap();
        cb.use_residency_set(&set).unwrap();
    }
    let e = cb.compute().unwrap();
    e.set_pipeline(&pipe);
    table.set_address(0, a.gpu_address()).unwrap();
    table.set_address(1, b.gpu_address()).unwrap();
    e.set_argument_table(&table);
    e.dispatch_threadgroups([1, 1, 1], [64, 1, 1]);
    cb.end().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    queue
        .commit_with_feedback(
            &[&cb],
            Box::new(move |fb| {
                let _ = tx.send(fb);
            }),
        )
        .unwrap();
    queue.signal_event(&event, 1);
    let done = event.wait(1, GPU_WAIT);
    let fb = rx.recv_timeout(GPU_WAIT);
    let got = u32s(&b, 64);
    let right = got.iter().enumerate().all(|(i, &v)| v == i as u32 * 3 + 1);
    println!(
        "FACT {probe}: event reached {done}; feedback {:?}; kernel result correct: {right}",
        fb.as_ref().map(|f| &f.error)
    );
    if !before_begin {
        assert!(done && right, "residency after begin: {got:?}");
        assert_eq!(fb.ok().and_then(|f| f.error), None);
    }
    right
}

const BARRIER_MSL: &str = "#include <metal_stdlib>
using namespace metal;
struct V { float4 pos [[position]]; float val [[flat]]; };
constant float2 TRI[3] = { float2(-1.0, -1.0), float2(3.0, -1.0), float2(-1.0, 3.0) };
vertex V vs_write(uint vid [[vertex_id]]) { V o; o.pos = float4(TRI[vid], 0.0, 1.0); o.val = 0.0; return o; }
fragment float4 ps_write(V in [[stage_in]], device uint* b [[buffer(2)]]) { b[0] = 42u; return float4(0.0, 0.0, 1.0, 1.0); }
vertex V vs_read(uint vid [[vertex_id]], device const uint* b [[buffer(2)]]) {
    V o; o.pos = float4(TRI[vid], 0.0, 1.0); o.val = float(b[0]) / 255.0; return o; }
fragment float4 ps_read(V in [[stage_in]]) { return float4(in.val, 0.0, 0.0, 1.0); }
";

/// (d) A fragment-stage buffer write (draw 1) read by the next draw's vertex stage in one
/// render pass, with `barrierAfterEncoderStages:Fragment beforeEncoderStages:Vertex`: does
/// validation accept it, and is the read ordered? Baselines: no barrier, and the pass split
/// in two with a queue barrier (the plan's M4 rule).
#[test]
#[ignore = "S1 fact probe (fragment->vertex barrier inside a pass); run with --include-ignored"]
fn d_fragment_to_vertex_barrier_in_one_pass() {
    vmmate_gpulock::gpu_test_guard!();
    let name = "mtl4probe::d_fragment_to_vertex_barrier_in_one_pass";
    if !is_child() {
        for validation in [true, false] {
            let (ok, text) = run_child(name, validation);
            match (ok, assertion(&text)) {
                (_, Some(a)) => eprintln!("FACT d: validation rejects: {a}"),
                (false, None) => panic!("barrier probe failed:\n{text}"),
                (true, None) => {}
            }
        }
        return;
    }
    let Some(mut rig) = Rig::new("d") else { return };
    let lib = rig.dev.compile(BARRIER_MSL).expect("MSL");
    let colors = [Some(PixelFormat::Rgba8Unorm)];
    let pipe = |v: &str, f: &str| -> RenderPipeline {
        rig.dev
            .new_render_pipeline(&PipelineDesc {
                vertex: &lib.function(v).unwrap(),
                fragment: Some(&lib.function(f).unwrap()),
                colors: &colors,
                depth: None,
                blend: &[],
                alpha_to_coverage: false,
                samples: 1,
                input_primitive: None,
                attributes: &[],
                layouts: &[],
            })
            .unwrap()
    };
    let (write, read) = (pipe("vs_write", "ps_write"), pipe("vs_read", "ps_read"));
    for mode in ["none", "split", "encoder-barrier"] {
        let target = rig.target(1, 1);
        let buf = rig.buffer(&7u32.to_le_bytes());
        let mut table = rig.table();
        table.set_address(2, buf.gpu_address()).unwrap();
        rig.cb.begin(&rig.alloc).unwrap();
        let cs = color(&target, Load::Clear([0.0; 4]), StoreAction::Store);
        let pass = Mtl4Pass {
            colors: &cs,
            ..Mtl4Pass::default()
        };
        let e = rig
            .cb
            .render_pass(&pass, RenderEncoderOptions::NONE)
            .unwrap();
        e.set_argument_table(&table, RenderStages::VERTEX | RenderStages::FRAGMENT);
        e.set_pipeline(&write);
        e.draw(Primitive::Triangle, 0, 3, 1, 0);
        let e = match mode {
            "split" => {
                rig.cb.end_encoding();
                let cs = color(&target, Load::Load, StoreAction::Store);
                let e = rig
                    .cb
                    .render_pass(
                        &Mtl4Pass {
                            colors: &cs,
                            ..Mtl4Pass::default()
                        },
                        RenderEncoderOptions::NONE,
                    )
                    .unwrap();
                e.barrier_after_queue_stages(Stages::FRAGMENT, Stages::VERTEX, Visibility::NONE);
                e.set_argument_table(&table, RenderStages::VERTEX | RenderStages::FRAGMENT);
                e
            }
            "encoder-barrier" => {
                e.barrier_after_encoder_stages(Stages::FRAGMENT, Stages::VERTEX, Visibility::NONE);
                e
            }
            _ => e,
        };
        e.set_pipeline(&read);
        e.draw(Primitive::Triangle, 0, 3, 1, 0);
        rig.cb.end().unwrap();
        let done = rig.submit();
        rig.alloc.reset().unwrap();
        let px = target.read_all().unwrap();
        println!(
            "FACT d: {mode}: done {done}, buffer {}, vertex stage of draw 2 read {} (42 = ordered after draw 1's fragment write, 7 = before)",
            u32s(&buf, 1)[0],
            px[0]
        );
    }
}

/// (e) Ordering across an MTL4 queue and a classic queue through shared events, both ways:
/// MTL4 fill -> signalEvent -> classic held wait -> copy; classic fill -> signal -> bounded CPU
/// wait -> MTL4 commit -> copy.
#[test]
fn e_cross_queue_order_through_shared_events() {
    vmmate_gpulock::gpu_test_guard!();
    if !is_child() {
        return must_pass("mtl4probe::e_cross_queue_order_through_shared_events");
    }
    let Some(mut rig) = Rig::new("e") else { return };
    let classic = rig.dev.new_queue().unwrap();
    let ev = |r: &Rig| r.dev.new_shared_event().unwrap();
    let (mid, done) = (ev(&rig), ev(&rig));
    let (gate2, mid2, done2) = (ev(&rig), ev(&rig), ev(&rig));
    let [a, b, c, d] = [0u8; 4].map(|_| rig.buffer(&[0u8; 64]));
    // MTL4 -> classic: the classic buffer is committed first and held until MTL4 signals `mid`
    let mut k = classic.command_buffer();
    assert!(k.encode_wait_timeout(&mid, 1, 5));
    k.blit().copy_buffer(&a, 0, &b, 0, 64).unwrap();
    k.encode_signal(&done, 1);
    k.commit();
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(done.signaled_value(), 0, "classic waited for MTL4 signal");
    rig.cb.begin(&rig.alloc).unwrap();
    rig.cb
        .compute()
        .unwrap()
        .copies()
        .fill_buffer(&a, 0, 64, 0x11)
        .unwrap();
    rig.cb.end().unwrap();
    rig.set.commit();
    rig.queue.commit(&[&rig.cb]).unwrap();
    rig.queue.signal_event(&mid, 1);
    assert!(done.wait(1, GPU_WAIT), "MTL4 -> classic timed out");
    assert_eq!(
        u32s(&b, 1)[0],
        0x1111_1111,
        "classic copy ran before the MTL4 fill"
    );
    // classic -> MTL4: the classic fill is held on a CPU gate; the MTL4 commit follows a bounded
    // CPU wait for the classic signal
    let mut k = classic.command_buffer();
    assert!(k.encode_wait_timeout(&gate2, 1, 5));
    k.blit().fill_buffer(&c, 0, 64, 0x22).unwrap();
    k.encode_signal(&mid2, 1);
    k.commit();
    let g2 = gate2.retained();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        g2.signal(1);
    });
    assert!(
        mid2.wait(1, GPU_WAIT),
        "classic -> MTL4 timed out waiting for classic signal"
    );
    release.join().unwrap();
    rig.alloc.reset().unwrap();
    rig.cb.begin(&rig.alloc).unwrap();
    rig.cb
        .compute()
        .unwrap()
        .copies()
        .copy_buffer(&c, 0, &d, 0, 64)
        .unwrap();
    rig.cb.end().unwrap();
    rig.queue.commit(&[&rig.cb]).unwrap();
    rig.queue.signal_event(&done2, 1);
    assert!(done2.wait(1, GPU_WAIT), "classic -> MTL4 timed out");
    assert_eq!(
        u32s(&d, 1)[0],
        0x2222_2222,
        "MTL4 copy ran before the classic fill"
    );
    println!(
        "FACT e: MTL4 signalEvent -> classic held wait and classic signal -> bounded CPU wait -> MTL4 commit both order the other queue's copy"
    );
}

const HALVES: &str = "#include <metal_stdlib>
using namespace metal;
struct Rec { float4 color; float x0; };
constant float2 QUAD[6] = { float2(0,0), float2(1,0), float2(0,1), float2(1,0), float2(1,1), float2(0,1) };
vertex float4 vs_main(uint vid [[vertex_id]], constant Rec& r [[buffer(0)]]) {
    float2 q = QUAD[vid]; return float4(r.x0 + q.x, q.y * 2.0 - 1.0, 0.0, 1.0); }
fragment float4 ps_main(constant Rec& r [[buffer(0)]]) { return r.color; }
";

/// (f) One render pass suspended in one command buffer and resumed in a second, both in one
/// `commit:count:`: the left half drawn before the suspend, the right half after the resume.
#[test]
fn f_suspend_resume_across_two_command_buffers() {
    vmmate_gpulock::gpu_test_guard!();
    if !is_child() {
        return must_pass("mtl4probe::f_suspend_resume_across_two_command_buffers");
    }
    let Some(mut rig) = Rig::new("f") else { return };
    let lib = rig.dev.compile(HALVES).unwrap();
    let colors = [Some(PixelFormat::Rgba8Unorm)];
    let pipe = rig
        .dev
        .new_render_pipeline(&PipelineDesc {
            vertex: &lib.function("vs_main").unwrap(),
            fragment: Some(&lib.function("ps_main").unwrap()),
            colors: &colors,
            depth: None,
            blend: &[],
            alpha_to_coverage: false,
            samples: 1,
            input_primitive: None,
            attributes: &[],
            layouts: &[],
        })
        .unwrap();
    // two 32-byte records: red over x in [-1, 0], green over [0, 1]
    let recs = rig.buffer(&floats(&[
        1.0, 0.0, 0.0, 1.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0,
    ]));
    let target = rig.target(4, 2);
    let alloc2 = rig.dev.new_mtl4_allocator().unwrap();
    let mut cb2 = rig.dev.new_mtl4_command_buffer().unwrap();
    let (mut t1, mut t2) = (rig.table(), rig.table());
    let cs = color(
        &target,
        Load::Clear([0.0, 0.0, 1.0, 1.0]),
        StoreAction::Store,
    );
    let pass = Mtl4Pass {
        colors: &cs,
        ..Mtl4Pass::default()
    };
    rig.cb.begin(&rig.alloc).unwrap();
    let e = rig
        .cb
        .render_pass(&pass, RenderEncoderOptions::SUSPENDING)
        .unwrap();
    e.set_pipeline(&pipe);
    t1.set_address(0, recs.gpu_address()).unwrap();
    e.set_argument_table(&t1, RenderStages::VERTEX | RenderStages::FRAGMENT);
    e.draw(Primitive::Triangle, 0, 6, 1, 0);
    rig.cb.end().unwrap();
    cb2.begin(&alloc2).unwrap();
    let e = cb2
        .render_pass(&pass, RenderEncoderOptions::RESUMING)
        .unwrap();
    e.set_pipeline(&pipe);
    t2.set_address(0, recs.gpu_address() + 32).unwrap();
    e.set_argument_table(&t2, RenderStages::VERTEX | RenderStages::FRAGMENT);
    e.draw(Primitive::Triangle, 0, 6, 1, 0);
    cb2.end().unwrap();
    rig.set.commit();
    rig.queue.commit(&[&rig.cb, &cb2]).unwrap();
    rig.queue.signal_event(&rig.event, 1);
    assert!(rig.event.wait(1, GPU_WAIT), "GPU timeout");
    let px = target.read_all().unwrap();
    let row: Vec<[u8; 4]> = px.as_chunks::<4>().0.iter().take(4).copied().collect();
    assert_eq!(
        row,
        [
            [255, 0, 0, 255],
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 255, 0, 255]
        ],
        "left red before the suspend, right green after the resume, cleared once"
    );
    println!(
        "FACT f: a render pass suspended in one command buffer and resumed in the next, committed together, keeps both halves (load/clear once, store once)"
    );
}

/// (g) Commit feedback reports no error and GPU start <= end; command buffer timestamps around
/// a 1 MiB fill resolve on the CPU in order. The deliberately invalid case is skipped (no
/// invalid commit is known to be safe on this Mac).
#[test]
fn g_commit_feedback_and_timestamps() {
    vmmate_gpulock::gpu_test_guard!();
    if !is_child() {
        return must_pass("mtl4probe::g_commit_feedback_and_timestamps");
    }
    let Some(mut rig) = Rig::new("g") else { return };
    let big = rig.dev.new_buffer(1 << 20).unwrap();
    rig.set.add_buffer(&big);
    rig.set.commit();
    let heap = match rig.dev.new_timestamp_heap(2) {
        Ok(h) => Some(h),
        Err(e) => {
            println!("FACT g: no timestamp counter heap: {e}");
            None
        }
    };
    rig.cb.begin(&rig.alloc).unwrap();
    if let Some(h) = &heap {
        rig.cb.write_timestamp(h, 0).unwrap();
    }
    rig.cb
        .compute()
        .unwrap()
        .copies()
        .fill_buffer(&big, 0, 1 << 20, 3)
        .unwrap();
    if let Some(h) = &heap {
        rig.cb.write_timestamp(h, 1).unwrap();
    }
    rig.cb.end().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    rig.queue
        .commit_with_feedback(
            &[&rig.cb],
            Box::new(move |fb| {
                let _ = tx.send(fb);
            }),
        )
        .unwrap();
    rig.queue.signal_event(&rig.event, 1);
    assert!(rig.event.wait(1, GPU_WAIT), "GPU timeout");
    let fb = rx.recv_timeout(GPU_WAIT).expect("feedback within 5 s");
    assert_eq!(fb.error, None);
    assert!(fb.gpu_start > 0.0 && fb.gpu_end >= fb.gpu_start, "{fb:?}");
    let mut fact = format!(
        "FACT g: feedback error None, GPU time {:.1} us",
        (fb.gpu_end - fb.gpu_start) * 1e6
    );
    if let Some(h) = &heap {
        let t = h.resolve(0, 2).expect("resolve");
        let hz = rig.dev.timestamp_frequency();
        assert!(t[1] >= t[0] && t[0] > 0, "{t:?}");
        fact += &format!(
            "; timestamps {} ticks apart at {hz} Hz, entry size {} bytes",
            t[1] - t[0],
            rig.dev.timestamp_entry_size()
        );
        let size = rig.dev.timestamp_entry_size();
        let dst = rig.buffer(&vec![0u8; 8 + 2 * size]);
        rig.set.commit();
        rig.cb.begin(&rig.alloc).unwrap();
        assert!(
            rig.cb
                .resolve_counter_heap(h, 0, 2, &dst, 16, None)
                .is_err(),
            "resolve past the buffer"
        );
        rig.cb.resolve_counter_heap(h, 0, 2, &dst, 8, None).unwrap();
        rig.cb.end().unwrap();
        rig.queue.commit(&[&rig.cb]).unwrap();
        rig.queue.signal_event(&rig.event, 2);
        assert!(rig.event.wait(2, GPU_WAIT), "GPU timeout");
        let mut out = vec![0u8; 2 * size];
        dst.read(8, &mut out).unwrap();
        let gpu: Vec<u64> = out
            .chunks(size)
            .map(|c| u64::from_le_bytes(c[..8].try_into().unwrap()))
            .collect();
        fact += &format!(
            "; GPU-timeline resolve {}",
            if gpu == t {
                "matches the CPU resolve"
            } else {
                "differs from the CPU resolve"
            }
        );
        if gpu != t {
            fact += &format!(" (GPU {gpu:?}, CPU {t:?})");
        }
    }
    println!("{fact}; invalid-commit feedback not probed (no invalid case known to be safe)");
}

/// (k) The d12n list's timestamp sequence in raw Metal: two stamp-and-resolve rounds in one
/// command buffer. d12n-s5 (2026-11-26): the second round's resolve (stamp 2 into query slot 2)
/// left the slot 0 although the CPU resolve held the tick, while probe j's single rounds were
/// ordered. Every variant prints the slots it resolved into and the CPU resolve; asserts only
/// that the CPU resolve holds every stamp.
/// - k1: stamps 0 and 1; compute encoder (queue barrier, fence); resolve 0+2 into q@0; compute
///   encoder (queue barrier) copying q[0..16] elsewhere; stamp 2; compute encoder (queue barrier,
///   fence); resolve 2+1 into q@16 (the list's exact shape).
/// - k2: k1 without the copy encoder.
/// - k3: k1 with the second resolve into another buffer.
/// - k4: k1 without the first resolve and its encoder.
/// - k5: k1 with stamp 2 in a second counter heap (one resolve per heap per command buffer?).
/// - k6: k1 with the second round's encoder and resolve in a second command buffer of the same
///   `commit:count:` (d12n's fix).
///
/// Runs with validation on (must pass) and off, so the FACT lines tell a driver fact from a
/// debug-layer effect (d12n's `ONE_RESOLVE_PER_BUFFER` gate).
#[test]
#[ignore = "records an undocumented fact (module docs)"]
fn k_two_resolves_in_one_command_buffer() {
    vmmate_gpulock::gpu_test_guard!();
    let name = "mtl4probe::k_two_resolves_in_one_command_buffer";
    if !is_child() {
        for validation in [true, false] {
            let (ok, text) = run_child(name, validation);
            let tag = if validation {
                "[validation on]"
            } else {
                "[validation off]"
            };
            for l in text.lines().filter(|l| l.contains("FACT k")) {
                eprintln!("{} {tag}", l.trim());
            }
            assert!(
                ok || !validation,
                "{name} failed under Metal validation:\n{text}"
            );
            if !ok {
                eprintln!("FACT k: the child failed {tag}:\n{text}");
            }
        }
        return;
    }
    let Some(mut rig) = Rig::new("k") else { return };
    let alloc2 = rig.dev.new_mtl4_allocator().unwrap();
    let mut cb2 = rig.dev.new_mtl4_command_buffer().unwrap();
    let size = rig.dev.timestamp_entry_size() as u64;
    let fence = rig.dev.new_fence().expect("fence");
    let all = Stages::ALL;
    let cs = Stages(Stages::DISPATCH.0 | Stages::BLIT.0);
    let mut cpu_ok = true;
    for v in ["k1", "k2", "k3", "k4", "k5", "k6"] {
        let heaps = (rig.dev.new_timestamp_heap(3), rig.dev.new_timestamp_heap(3));
        let (h, h2) = match heaps {
            (Ok(h), Ok(h2)) => (h, h2),
            (Err(e), _) | (_, Err(e)) => {
                println!("FACT k: no timestamp counter heap: {e}");
                return;
            }
        };
        let (late, late_index) = if v == "k5" { (&h2, 0) } else { (&h, 2) };
        let q = rig.buffer(&[0u8; 64]);
        let q2 = rig.buffer(&[0u8; 64]);
        let copy = rig.buffer(&[0u8; 64]);
        rig.cb.begin(&rig.alloc).unwrap();
        rig.cb.write_timestamp(&h, 0).unwrap();
        rig.cb.write_timestamp(&h, 1).unwrap();
        if v != "k4" {
            let e = rig.cb.compute().unwrap();
            e.barrier_after_queue_stages(all, all, Visibility::DEVICE);
            e.update_fence(&fence, cs);
            rig.cb
                .resolve_counter_heap(&h, 0, 2, &q, 0, Some(&fence))
                .unwrap();
        }
        if v != "k2" {
            let e = rig.cb.compute().unwrap();
            e.barrier_after_queue_stages(all, all, Visibility::DEVICE);
            e.copies()
                .copy_buffer(&q, 0, &copy, 0, (2 * size) as usize)
                .unwrap();
            rig.cb.end_encoding();
        }
        rig.cb.write_timestamp(late, late_index).unwrap();
        let second = if v == "k3" { &q2 } else { &q };
        let cb = if v == "k6" {
            rig.cb.end().unwrap();
            cb2.begin(&alloc2).unwrap();
            &mut cb2
        } else {
            &mut rig.cb
        };
        let e = cb.compute().unwrap();
        e.barrier_after_queue_stages(all, all, Visibility::DEVICE);
        e.update_fence(&fence, cs);
        cb.resolve_counter_heap(late, late_index, 1, second, 2 * size, Some(&fence))
            .unwrap();
        cb.end().unwrap();
        if v == "k6" {
            rig.set.commit();
            rig.queue.commit(&[&rig.cb, &cb2]).expect("commit");
            rig.serial += 1;
            rig.queue.signal_event(&rig.event, rig.serial);
            assert!(rig.event.wait(rig.serial, GPU_WAIT), "GPU timeout");
        } else {
            assert!(rig.submit(), "GPU timeout");
        }
        let mut cpu = h.resolve(0, 3).expect("CPU resolve");
        if v == "k5" {
            cpu[2] = h2.resolve(0, 1).expect("CPU resolve")[0];
        }
        let slots = |b: &Buffer| {
            let mut out = vec![0u8; 64];
            b.read(0, &mut out).unwrap();
            out.as_chunks::<8>()
                .0
                .iter()
                .map(|c| u64::from_le_bytes(*c))
                .collect::<Vec<u64>>()
        };
        let got = slots(second);
        println!(
            "FACT {v}: CPU {cpu:?}; slots {:?}{}; stamp 2 {}",
            slots(&q),
            if v == "k3" {
                format!(", second buffer {got:?}")
            } else {
                String::new()
            },
            if got[2] == cpu[2] {
                "resolved"
            } else {
                "NOT resolved"
            }
        );
        cpu_ok &= cpu.iter().all(|&t| t > 0);
    }
    assert!(cpu_ok, "every stamp was written");
}

/// (j) Which same-commit ordering lets a GPU-timeline counter heap resolve see a timestamp
/// written just before it. d12n-s5 (2026-11-26): a command-buffer timestamp resolved at the
/// list end behind a fence read 0 on the GPU, while the CPU resolve held the tick. Variant k
/// writes heap entry k and resolves it into destination entry k on the GPU timeline; the CPU
/// resolve after completion is the reference. One FACT line per variant; asserts only that the
/// CPU resolve holds every entry.
/// - a: command-buffer stamp; a compute encoder with an all-stages queue barrier updates the
///   fence; the resolve waits on it (d12n's list end on 00daa59e9b).
/// - b: as a, with a 1 MiB fill in that compute encoder.
/// - c: the stamp (Precise) in a compute encoder after a 1 MiB fill; that encoder updates the
///   fence.
/// - d: command-buffer stamp in one command buffer, the resolve (no fence) in a second one of the
///   same `commit:count:`.
/// - e: as c, then a second compute encoder with a queue barrier updates the fence (d12n's list
///   end on beb8988f9d).
/// - f: command-buffer stamp, then the resolve with no fence and no encoder.
#[test]
#[ignore = "records an undocumented fact (module docs)"]
fn j_resolve_after_a_timestamp_in_the_same_commit() {
    vmmate_gpulock::gpu_test_guard!();
    if !is_child() {
        return must_pass("mtl4probe::j_resolve_after_a_timestamp_in_the_same_commit");
    }
    let Some(mut rig) = Rig::new("j") else { return };
    let h = match rig.dev.new_timestamp_heap(8) {
        Ok(h) => h,
        Err(e) => {
            println!("FACT j: no timestamp counter heap: {e}");
            return;
        }
    };
    let size = rig.dev.timestamp_entry_size();
    let big = rig.buffer(&vec![0u8; 1 << 20]);
    let dst = rig.buffer(&vec![0u8; 8 * size]);
    let fence = rig.dev.new_fence().expect("fence");
    let alloc2 = rig.dev.new_mtl4_allocator().unwrap();
    let mut cb2 = rig.dev.new_mtl4_command_buffer().unwrap();
    let (all, cs) = (Stages::ALL, Stages(Stages::DISPATCH.0 | Stages::BLIT.0));
    let variants = ["a", "b", "c", "d", "e", "f"];
    for (k, v) in variants.iter().enumerate() {
        let (k, off) = (k as u32, (k * size) as u64);
        rig.cb.begin(&rig.alloc).unwrap();
        match *v {
            "c" | "e" => {
                let e = rig.cb.compute().unwrap();
                e.copies().fill_buffer(&big, 0, 1 << 20, 3).unwrap();
                e.write_timestamp(TimestampGranularity::Precise, &h, k)
                    .unwrap();
                if *v == "c" {
                    e.update_fence(&fence, cs);
                } else {
                    rig.cb.end_encoding();
                    let e = rig.cb.compute().unwrap();
                    e.barrier_after_queue_stages(all, all, Visibility::DEVICE);
                    e.update_fence(&fence, cs);
                }
                rig.cb
                    .resolve_counter_heap(&h, k, 1, &dst, off, Some(&fence))
                    .unwrap();
            }
            "d" => rig.cb.write_timestamp(&h, k).unwrap(),
            _ => {
                rig.cb.write_timestamp(&h, k).unwrap();
                let wait = (*v != "f").then_some(&fence);
                if wait.is_some() {
                    let e = rig.cb.compute().unwrap();
                    e.barrier_after_queue_stages(all, all, Visibility::DEVICE);
                    if *v == "b" {
                        e.copies().fill_buffer(&big, 0, 1 << 20, 3).unwrap();
                    }
                    e.update_fence(&fence, cs);
                }
                rig.cb
                    .resolve_counter_heap(&h, k, 1, &dst, off, wait)
                    .unwrap();
            }
        }
        rig.cb.end().unwrap();
        if *v == "d" {
            cb2.begin(&alloc2).unwrap();
            cb2.resolve_counter_heap(&h, k, 1, &dst, off, None).unwrap();
            cb2.end().unwrap();
            rig.set.commit();
            rig.queue.commit(&[&rig.cb, &cb2]).expect("commit");
            rig.serial += 1;
            rig.queue.signal_event(&rig.event, rig.serial);
            assert!(rig.event.wait(rig.serial, GPU_WAIT), "GPU timeout");
        } else {
            assert!(rig.submit(), "GPU timeout");
        }
    }
    let cpu = h.resolve(0, variants.len() as u32).expect("CPU resolve");
    let mut out = vec![0u8; variants.len() * size];
    dst.read(0, &mut out).unwrap();
    let gpu: Vec<u64> = out
        .chunks(size)
        .map(|c| u64::from_le_bytes(c[..8].try_into().unwrap()))
        .collect();
    for (i, v) in variants.iter().enumerate() {
        println!(
            "FACT j{v}: GPU-timeline resolve {} vs CPU {}: {}",
            gpu[i],
            cpu[i],
            if gpu[i] == cpu[i] {
                "ordered"
            } else {
                "NOT ordered"
            }
        );
    }
    assert!(
        cpu.iter().all(|&t| t > 0),
        "every stamp was written: {cpu:?}"
    );
}

/// (i) A timestamp written inside a compute encoder (Precise, after a blit fill), between two
/// command-buffer timestamps, resolved on the CPU after completion. Diagnostic for d12n-s5:
/// such a timestamp read 0 after a GPU-timeline resolve (2026-11-26), so the list encoder no
/// longer writes one; this records whether the write itself lands.
#[test]
#[ignore = "records an undocumented fact (module docs)"]
fn i_compute_encoder_timestamp() {
    vmmate_gpulock::gpu_test_guard!();
    if !is_child() {
        return must_pass("mtl4probe::i_compute_encoder_timestamp");
    }
    let Some(mut rig) = Rig::new("i") else { return };
    let big = rig.dev.new_buffer(1 << 20).unwrap();
    rig.set.add_buffer(&big);
    rig.set.commit();
    let h = match rig.dev.new_timestamp_heap(3) {
        Ok(h) => h,
        Err(e) => {
            println!("FACT i: no timestamp counter heap: {e}");
            return;
        }
    };
    rig.cb.begin(&rig.alloc).unwrap();
    rig.cb.write_timestamp(&h, 0).unwrap();
    let e = rig.cb.compute().unwrap();
    e.copies().fill_buffer(&big, 0, 1 << 20, 3).unwrap();
    e.write_timestamp(TimestampGranularity::Precise, &h, 1)
        .unwrap();
    rig.cb.write_timestamp(&h, 2).unwrap();
    rig.cb.end().unwrap();
    rig.queue.commit(&[&rig.cb]).unwrap();
    rig.queue.signal_event(&rig.event, 1);
    assert!(rig.event.wait(1, GPU_WAIT), "GPU timeout");
    let t = h.resolve(0, 3).expect("resolve");
    assert!(t[0] > 0 && t[2] >= t[0], "command-buffer timestamps: {t:?}");
    let lands = t[1] >= t[0] && t[1] <= t[2];
    println!(
        "FACT i: command-buffer, compute-encoder (Precise, after a 1 MiB fill) and command-buffer timestamps resolve on the CPU to {t:?}: the compute-encoder one {}",
        if lands {
            "lands in order"
        } else {
            "does not land"
        }
    );
}

/// The MTL4 compute encoder answers every encoder selector [`crate::BlitEncoder`] sends
/// (blit.rs), so `Mtl4ComputeEncoder::copies` never sends one it lacks.
#[test]
fn h_compute_encoder_answers_the_blit_selectors() {
    vmmate_gpulock::gpu_test_guard!();
    if !is_child() {
        return must_pass("mtl4probe::h_compute_encoder_answers_the_blit_selectors");
    }
    let Some(mut rig) = Rig::new("h") else { return };
    let names: Vec<&str> = include_str!("blit.rs")
        .split("sel!(")
        .skip(1)
        .filter_map(|s| s.trim_start().strip_prefix('"')?.split('"').next())
        .filter(|n| !n.starts_with("blitCommandEncoder"))
        .collect();
    assert!(names.len() >= 6, "{names:?}");
    rig.cb.begin(&rig.alloc).unwrap();
    assert!(rig.alloc.reset().is_err(), "reset while recording");
    let raw = rig.cb.compute().unwrap().raw();
    for n in &names {
        assert!(crate::sampler::responds(raw, crate::sel(n)), "{n}");
    }
    rig.cb.end().unwrap();
    rig.alloc.reset().unwrap();
}
