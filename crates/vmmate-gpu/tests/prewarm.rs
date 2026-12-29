//! Pipeline manifests: a run records the pipelines it built, the next
//! run prewarms them from the manifest in the background, draws the same pixels, and a
//! hostile manifest is harmless. Plus an ignored first-frame / stutter benchmark.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::manifest::Manifest;
use vmmate_gpucmd::{Cmd, Ext};

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("vmmate-prewarm-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn read_manifests(dir: &Path) -> Manifest {
    let mut m = Manifest::default();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        if e.path().extension().is_some_and(|x| x == "vpm") {
            m.merge(&Manifest::parse(&std::fs::read(e.path()).unwrap()).unwrap());
        }
    }
    m
}

/// A rig whose executor records into `dir` and/or prewarms from `seed`, with the canned
/// scene's objects created after that.
fn rig_with(dir: Option<&Path>, seed: Option<&Manifest>) -> Rig {
    let mut rig = Rig::new();
    rig.exec.set_pipeline_manifest(dir, seed);
    setup_on(rig)
}

/// [`rig_with`] (no manifest) on main's compile path (`Rig::classic_compile`): the draw compiles
/// everything itself.
fn plain_rig() -> Rig {
    let mut rig = Rig::new();
    rig.exec.set_pipeline_manifest(None, None);
    rig.classic_compile();
    setup_on(rig)
}

fn setup_on(mut rig: Rig) -> Rig {
    let (verts, vs, ps) = (triangle(), vertex_shader(), pixel_shader());
    let vs_cb = floats(&[0.5, 1.0, 1.0, 1.0]);
    rig.exec_cmds(&setup_cmds(&verts, &vs, &ps, &vs_cb, DXGI_R8G8B8A8_UNORM));
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

fn wait_built(rig: &Rig, n: u64) {
    let t = Instant::now();
    while rig.stats().prewarm_built < n && t.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// `VMMATE_SKIP_DRAW=1` (zero-stutter.md): a draw whose pipeline is not built is skipped
/// for that frame while a worker builds it, and drawn from the next frame on with the same
/// pixels (the no-skip classes: `prewarm::DrawClass`, unit-tested).
#[test]
fn skipped_draw_builds_on_a_worker_and_draws_next_frame() {
    vmmate_gpulock::gpu_test_guard!();
    let ps_cb = floats(&[0.1, 0.2, 0.3, 0.0]);
    let mut a = rig_with(None, None);
    a.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(a.take_errors(), vec![]);
    let want = a.frames[0].px(8, 8);
    let s = a.stats();
    assert_eq!(
        (s.compile_waits, s.skipped_draws),
        (1, 0),
        "waits without skipping"
    );

    // a target cleared in one frame only may be a render-once one: never skipped into
    let mut c = rig_with(None, None);
    c.exec.set_skip_draw(true, 0);
    c.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(c.take_errors(), vec![]);
    let s = c.stats();
    assert_eq!(
        (s.compile_waits, s.skipped_draws),
        (1, 0),
        "drawn, not skipped"
    );
    assert_eq!(c.frames[0].px(8, 8), want);

    // into a back buffer (presented before): skipped while it builds
    let mut b = rig_with(None, None);
    b.exec.set_skip_draw(true, 0);
    b.exec_cmds(&[Cmd::Present {
        texture: RT,
        hwnd: HWND,
        sync_interval: 1,
        flags: 0,
    }]);
    let first = b.frames.len();
    b.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(b.take_errors(), vec![]);
    let s = b.stats();
    assert_eq!((s.skipped_draws, s.compile_waits), (1, 0));
    assert_ne!(b.frames[first].px(8, 8), want, "skipped: the clear colour");
    wait_built(&b, 1);
    b.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(b.take_errors(), vec![]);
    let s = b.stats();
    assert_eq!(
        (s.skipped_draws, s.compile_waits, s.prewarm_ready),
        (1, 0, 1)
    );
    assert_eq!(b.frames[first + 1].px(8, 8), want);
}

/// With the xlate pool on, a vertex + pixel pipeline from the manifest is built before its
/// first draw: its prewarm job waits for the translations on its worker, not for the executor's
/// next command.
#[test]
fn a_vertex_pixel_pipeline_prewarms_with_the_xlate_pool() {
    vmmate_gpulock::gpu_test_guard!();
    let ps_cb = floats(&[0.1, 0.2, 0.3, 0.0]);
    let make = || {
        let mut rig = Rig::new();
        let (verts, vs, ps) = (triangle(), vertex_shader(), pixel_shader());
        let vs_cb = floats(&[0.5, 1.0, 1.0, 1.0]);
        rig.exec_cmds(&setup_cmds(&verts, &vs, &ps, &vs_cb, DXGI_R8G8B8A8_UNORM));
        assert_eq!(rig.take_errors(), vec![]);
        rig
    };
    prewarms_at_first_draw_with_the_pool("vsps", &make, &|r| {
        r.exec_cmds(&frame_cmds(&ps_cb));
    });
}

#[test]
fn heavy_shaders_translate() {
    for s in 0..3 {
        vmmate_dxbc::msl::translate(&heavy_pixel_shader(s, 20)).expect("translates");
    }
}

#[test]
fn a_recorded_manifest_prewarms_the_next_run() {
    vmmate_gpulock::gpu_test_guard!();
    let dir = tmp("record");
    let ps_cb = floats(&[0.1, 0.2, 0.3, 0.0]);
    let mut a = rig_with(Some(&dir), None);
    a.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(a.take_errors(), vec![]);
    let want = a.frames[0].px(8, 8);
    a.exec.flush_pipeline_manifest();
    let m = read_manifests(&dir);
    assert_eq!(m.pipelines.len(), 1, "{m:?}");
    // The next run: the pipeline is built in the background once its shaders and layout
    // exist, and the first draw takes it instead of building.
    let mut b = rig_with(None, Some(&m));
    wait_built(&b, 1);
    let s = b.stats();
    assert_eq!((s.prewarm_entries, s.prewarm_built), (1, 1));
    b.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(b.take_errors(), vec![]);
    let s = b.stats();
    assert_eq!((s.prewarm_ready, s.pipelines_built), (1, 0));
    assert_eq!(b.frames[0].px(8, 8), want);
    // An identical second input layout shares the pipeline (layouts are interned).
    b.exec_cmds(&[Cmd::CreateInputLayout {
        id: 90,
        elements: vmmate_gpucmd::List::Slice(&ELEMENTS),
        signature: vmmate_gpucmd::Data::Inline(&vertex_shader()),
    }]);
    let mut st = state();
    st.input_layout = 90;
    let mut cmds = frame_cmds(&ps_cb);
    cmds[1] = Cmd::SetState { state: st };
    b.exec_cmds(&cmds);
    assert_eq!(b.take_errors(), vec![]);
    assert_eq!(b.stats().pipelines_built, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `VMMATE_PREWARM_CREATE=1` (zero-stutter.md block 3): created shaders compile their base
/// functions on the workers with no manifest; the first draw still builds the pipeline, and
/// draws what it would have drawn without them.
#[test]
fn created_shaders_compile_ahead_of_the_first_draw() {
    vmmate_gpulock::gpu_test_guard!();
    let ps_cb = floats(&[0.1, 0.2, 0.3, 0.0]);
    let mut plain = plain_rig();
    plain.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(plain.take_errors(), vec![]);
    let want = plain.frames[0].px(8, 8);
    assert_eq!(plain.stats().prewarm_create_jobs, 0);

    let mut rig = Rig::new();
    // the idle lane's jobs: the library lane (VMMATE_COLD_COMPILE, on by default) takes them
    // instead when it is on
    rig.exec.set_cold_compile(false);
    rig.exec.set_prewarm_create(true);
    let (verts, vs, ps) = (triangle(), vertex_shader(), pixel_shader());
    let vs_cb = floats(&[0.5, 1.0, 1.0, 1.0]);
    rig.exec_cmds(&setup_cmds(&verts, &vs, &ps, &vs_cb, DXGI_R8G8B8A8_UNORM));
    assert_eq!(rig.take_errors(), vec![]);
    let t = Instant::now();
    while rig.stats().prewarm_create_built < 2 && t.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(5));
    }
    let s = rig.stats();
    assert_eq!((s.prewarm_create_jobs, s.prewarm_create_built), (2, 2));
    rig.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.frames[0].px(8, 8), want);
}

/// `VMMATE_COLD_COMPILE=1` (docs/designs/cold-compile.md): created shaders' libraries compile on
/// the library lane before the first draw, which finds them built instead of compiling them
/// itself, and draws what it would have drawn without them.
#[test]
fn cold_compile_builds_created_libraries_before_the_first_draw() {
    vmmate_gpulock::gpu_test_guard!();
    let ps_cb = floats(&[0.1, 0.2, 0.3, 0.0]);
    let mut plain = plain_rig();
    plain.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(plain.take_errors(), vec![]);
    let want = plain.frames[0].px(8, 8);
    let off = plain.exec.cold_compile_totals();
    assert_eq!((off.lib_jobs, off.need_built, off.need_wait), (0, 0, 0));
    assert!(off.need_self >= 2, "the draw compiled both: {off:?}");

    let mut rig = Rig::new();
    rig.exec.set_cold_compile(true);
    let (verts, vs, ps) = (triangle(), vertex_shader(), pixel_shader());
    let vs_cb = floats(&[0.5, 1.0, 1.0, 1.0]);
    rig.exec_cmds(&setup_cmds(&verts, &vs, &ps, &vs_cb, DXGI_R8G8B8A8_UNORM));
    assert_eq!(rig.take_errors(), vec![]);
    let t = Instant::now();
    // a job's outcome is counted just before its pending count drops: wait for both
    let done = |r: &Rig| {
        let c = r.exec.cold_compile_totals();
        c.lib_built + c.lib_skipped >= 2 && c.lib_pending == 0
    };
    while !done(&rig) && t.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(5));
    }
    let c = rig.exec.cold_compile_totals();
    assert_eq!(c.lib_jobs, 2, "{c:?}");
    assert_eq!(c.lib_in_phase, 2, "no present yet: in the cold phase");
    assert_eq!(
        (c.lib_built + c.lib_skipped, c.lib_dropped, c.lib_pending),
        (2, 0, 0)
    );
    // If the setup itself ever compiled a library (an executor-side first need before the
    // draw), that one is the executor's (need_self) and its job skipped it: either way each
    // library is compiled once, and every one the workers built is found built at the draw.
    // These equalities need the lookahead off (Rig::new's default, as here): a lookahead
    // pipeline job could claim a library too, and then only need_self <= lib_skipped holds.
    assert_eq!(c.need_self, c.lib_skipped, "{c:?}");
    assert!(c.lib_built >= 1, "the workers compiled at least one: {c:?}");
    assert_eq!(
        rig.stats().prewarm_create_jobs,
        0,
        "not the idle lane's jobs"
    );
    rig.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(rig.take_errors(), vec![]);
    let d = rig.exec.cold_compile_totals();
    assert_eq!(d.need_built + d.need_wait + d.need_self, 2, "{d:?}");
    assert_eq!(
        (d.need_built, d.need_self),
        (c.lib_built, c.lib_skipped),
        "{d:?}"
    );
    assert_eq!(d.lead.iter().sum::<u64>(), 2);
    assert_eq!(rig.frames[0].px(8, 8), want);
}

/// A created shader the app destroys before a worker compiled its library: the library-lane job
/// is dropped (review D1). Its translation is slowed on the xlate pool, so the job is still at pop
/// or fetching it when the destroy lands.
#[test]
fn cold_compile_drops_the_job_of_a_shader_the_app_destroyed() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = Rig::new();
    rig.exec.set_cold_compile(true);
    rig.exec.set_xlate_pool(true);
    rig.exec.set_xlate_pool_delay(Duration::from_millis(300));
    let ps = pixel_shader();
    rig.exec_cmds(&[
        Cmd::CreateShader {
            id: PS,
            stage: ShaderStage::Pixel,
            dxbc: vmmate_gpucmd::Data::Inline(&ps),
        },
        Cmd::Destroy { id: PS },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let t = Instant::now();
    let ended = |r: &Rig| {
        let c = r.exec.cold_compile_totals();
        c.lib_dropped + c.lib_built + c.lib_skipped != 0 && c.lib_pending == 0
    };
    while !ended(&rig) && t.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(5));
    }
    let c = rig.exec.cold_compile_totals();
    assert_eq!(c.lib_jobs, 1, "{c:?}");
    assert_eq!(
        (c.lib_dropped, c.lib_built, c.lib_skipped, c.lib_pending),
        (1, 0, 0, 0),
        "{c:?}"
    );
    assert_eq!(c.libs, 0, "no library was compiled: {c:?}");
}

/// D3D12 pipeline state objects (protocol 1.10 PrewarmPipeline): the hint builds the
/// pipeline on a worker before the first draw, which takes it instead of building; a hint
/// whose formats differ from the pass's only costs the worker's build (the draw builds its
/// own); hints naming nothing that exists are ignored without errors.
#[test]
fn pipeline_hints_build_ahead_of_the_first_draw() {
    vmmate_gpulock::gpu_test_guard!();
    let dynamic = vmmate_metal::Device::system_default()
        .expect("Metal device")
        .supports_dynamic_strides();
    let ps_cb = floats(&[0.1, 0.2, 0.3, 0.0]);
    let mut a = rig_with(None, None);
    a.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(a.take_errors(), vec![]);
    let want = a.frames[0].px(8, 8);
    let hint = |rt: u32| {
        let mut st = state();
        st.rt_formats[0] = rt;
        st.sample_count = 1;
        Ext::PrewarmPipeline { state: st }
    };
    let mut b = rig_with(None, None);
    b.exec_cmds(&[hint(DXGI_R8G8B8A8_UNORM), hint(DXGI_R8G8B8A8_UNORM)]);
    // unknown ids, an unknown format, a bad sample count, a compute hint for a vertex shader
    let mut bad = state();
    bad.vs = 777;
    let mut odd = state();
    odd.sample_count = 3;
    b.exec_cmds(&[
        Ext::PrewarmPipeline { state: bad },
        hint(9999),
        Ext::PrewarmPipeline { state: odd },
        Ext::PrewarmCompute { shader: 777 },
        Ext::PrewarmCompute { shader: VS },
    ]);
    assert_eq!(b.take_errors(), vec![]);
    if !dynamic {
        assert_eq!(b.stats().prewarm_hints, 0, "hints need dynamic strides");
        return;
    }
    wait_built(&b, 1);
    let s = b.stats();
    assert_eq!((s.prewarm_hints, s.prewarm_built), (1, 1));
    b.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(b.take_errors(), vec![]);
    let s = b.stats();
    assert_eq!((s.prewarm_ready, s.pipelines_built), (1, 0));
    assert_eq!(b.frames[0].px(8, 8), want);
    // A hint for another target format: built, unused; the draw builds its own.
    let mut c = rig_with(None, None);
    c.exec_cmds(&[hint(DXGI_B8G8R8A8_UNORM)]);
    wait_built(&c, 1);
    c.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(c.take_errors(), vec![]);
    let s = c.stats();
    assert_eq!(
        (s.prewarm_built, s.prewarm_ready, s.pipelines_built),
        (1, 0, 1)
    );
    assert_eq!(c.frames[0].px(8, 8), want);
}

/// Hints are capped per executor (the manifest's MAX_PIPELINES / MAX_COMPUTES; lowered
/// here): 10,000 distinct hints queue at most the cap's jobs, the rest are counted as
/// dropped, and the scene still draws without errors.
#[test]
fn hints_past_the_cap_are_dropped() {
    vmmate_gpulock::gpu_test_guard!();
    if !vmmate_metal::Device::system_default()
        .expect("Metal device")
        .supports_dynamic_strides()
    {
        return;
    }
    const CAP: usize = 256;
    const N: usize = 10_000;
    // (DXGI formats with distinct Metal attachment formats: distinct keys)
    let formats = [
        28u32, 29, 87, 91, 10, 2, 16, 24, 26, 34, 41, 49, 54, 56, 57, 61, 65, 42, 43, 11,
    ];
    let mut hints = Vec::with_capacity(N);
    'all: for depth in [0u32, 40, 45, 55] {
        for &a in &formats {
            for &b in &formats {
                for mask in 0..16u32 {
                    let mut st = state();
                    st.rt_formats[0] = a;
                    st.rt_formats[1] = b;
                    st.depth_format = depth;
                    st.sample_count = 4;
                    st.sample_mask = mask;
                    hints.push(Ext::PrewarmPipeline { state: st });
                    if hints.len() == N {
                        break 'all;
                    }
                }
            }
        }
    }
    assert_eq!(hints.len(), N);
    let mut r = rig_with(None, None);
    r.exec.set_prewarm_hint_caps(CAP, 8);
    for chunk in hints.chunks(500) {
        r.exec_cmds(chunk);
    }
    // repeats of hinted keys are no new jobs
    r.exec_cmds(&hints[..10]);
    assert_eq!(r.take_errors(), vec![]);
    let s = r.stats();
    assert_eq!(s.prewarm_hints, CAP as u64);
    assert_eq!(s.prewarm_hints_dropped, (N - CAP) as u64);
    assert!(s.prewarm_built <= CAP as u64);
    let ps_cb = floats(&[0.1, 0.2, 0.3, 0.0]);
    r.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(r.take_errors(), vec![]);
    // (dropping the rig drops the jobs still queued)
}

/// Seeds whose entries were tampered with (unknown formats, odd blend states, sample
/// counts, strides, topologies, shaders that do not exist) build nothing wrong: the
/// app's own draw still produces the right pixels, without errors.
#[test]
fn hostile_seed_entries_are_dropped_or_harmless() {
    vmmate_gpulock::gpu_test_guard!();
    let dir = tmp("hostile");
    let ps_cb = floats(&[0.1, 0.2, 0.3, 0.0]);
    let mut a = rig_with(Some(&dir), None);
    a.exec_cmds(&frame_cmds(&ps_cb));
    let want = a.frames[0].px(8, 8);
    a.exec.flush_pipeline_manifest();
    let good = read_manifests(&dir);
    let base = good.pipelines.iter().next().unwrap().clone();
    let mut m = Manifest::default();
    let mut n = 0u32;
    let mut add = |f: &dyn Fn(&mut vmmate_gpucmd::manifest::Pipeline)| {
        let mut p = base.clone();
        f(&mut p);
        n += 1;
        m.pipelines.insert(p);
    };
    add(&|p| p.colors[0] = 9999);
    add(&|p| p.colors[3] = 80);
    add(&|p| p.colors[0] = 130); // BC1: not renderable
    add(&|p| p.depth = 80); // a colour format as depth
    add(&|p| p.colors[1] = 252); // a depth format as colour
    add(&|p| p.depth = 1);
    add(&|p| p.samples = 8);
    add(&|p| p.samples = 2);
    add(&|p| p.strides = [2048; 16]);
    add(&|p| p.gs_topology = 63);
    add(&|p| p.layer_class = 3);
    add(&|p| p.points = true);
    add(&|p| p.zbias = true);
    add(&|p| p.sample_mask = 0);
    add(&|p| {
        p.blend[0].on = true;
        p.blend[0].factors = [15, 16, 4, 17, 18, 3];
    });
    add(&|p| p.ps = None);
    add(&|p| p.gs = Some(p.vs));
    add(&|p| p.ps = Some(p.vs));
    add(&|p| p.vs.hash ^= 1);
    add(&|p| {
        if let Some(l) = p.layout.as_mut().map(std::sync::Arc::make_mut) {
            l[0].format = 255;
        }
    });
    add(&|p| {
        if let Some(l) = p.layout.as_mut().map(std::sync::Arc::make_mut) {
            l[1].offset = 4096;
            l[0].step = u32::MAX;
        }
    });
    add(&|p| p.layout = None);
    m.computes.insert(base.vs);
    let m = Manifest::parse(&m.encode()).unwrap();
    let mut b = rig_with(None, Some(&m));
    wait_built(&b, 8);
    std::thread::sleep(Duration::from_millis(500));
    b.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(b.take_errors(), vec![]);
    assert_eq!(b.frames[0].px(8, 8), want);
    eprintln!("hostile seed: {n} entries, stats {:?}", b.stats());
    let _ = std::fs::remove_dir_all(&dir);
}

/// First frame and stutter with and without prewarm. One role per
/// process, so each can have its own Metal compiler cache (run it with
/// `DIRHELPER_USER_DIR_SUFFIX=<fresh name>` for a cold cache); `scripts/` drives the
/// A/B. Environment: `PW_SEED` (shader set), `PW_SHADERS` (count), `PW_OPS` (MADs per
/// shader), `PW_LOAD_MS` (load-screen time between creating the shaders and the first
/// frame), `PW_RECORD=<dir>` (record), `PW_MANIFEST=<file>` (prewarm from it),
/// `PW_SECONDS` (measured seconds, frames paced to 60 Hz, `PW_PER_FRAME` new shaders per
/// frame from the first).
#[test]
#[ignore]
fn prewarm_first_frame() {
    vmmate_gpulock::gpu_test_guard!();
    let env = |k: &str, d: u64| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d)
    };
    let (seed, count, ops) = (
        env("PW_SEED", 1) as u32,
        env("PW_SHADERS", 120) as u32,
        env("PW_OPS", 400) as usize,
    );
    let (load_ms, secs, per_frame) = (
        env("PW_LOAD_MS", 1000),
        env("PW_SECONDS", 30),
        env("PW_PER_FRAME", 4) as u32,
    );
    let record = std::env::var_os("PW_RECORD").map(PathBuf::from);
    let manifest = std::env::var_os("PW_MANIFEST")
        .map(|p| Manifest::parse(&std::fs::read(p).unwrap()).unwrap());
    let t_start = Instant::now();
    let mut rig = rig_with(record.as_deref(), manifest.as_ref());
    // Load: the app creates every shader (CreatePixelShader at level load).
    let shaders: Vec<Vec<u8>> = (0..count)
        .map(|i| heavy_pixel_shader(seed.wrapping_mul(1000).wrapping_add(i), ops))
        .collect();
    let create: Vec<Cmd> = shaders
        .iter()
        .enumerate()
        .map(|(i, b)| Cmd::CreateShader {
            id: 1000 + i as u32,
            stage: ShaderStage::Pixel,
            dxbc: vmmate_gpucmd::Data::Inline(b),
        })
        .collect();
    for c in create.chunks(8) {
        rig.exec_cmds(c); // (the ring holds a few shaders at a time)
    }
    assert_eq!(rig.take_errors(), vec![]);
    std::thread::sleep(Duration::from_millis(load_ms));
    let ps_cb = floats(&[0.1, 0.2, 0.3, 0.0]);
    // Frames: each draws with the shaders used so far plus `per_frame` new ones (the
    // first frame: `per_frame` of them too), paced to 60 Hz.
    let mut times = Vec::new();
    let mut used = 0u32;
    let period = Duration::from_micros(16_667);
    let t0 = Instant::now();
    let mut next = t0;
    while t0.elapsed() < Duration::from_secs(secs) {
        used = (used + per_frame).min(count);
        let mut cmds = frame_cmds(&ps_cb);
        let draw = cmds[6];
        cmds.truncate(6); // up to the first draw
        for i in 0..used {
            let mut st = state();
            st.ps = 1000 + i;
            cmds.push(Cmd::SetState { state: st });
            cmds.push(draw);
        }
        cmds.push(Cmd::EndPass);
        cmds.push(Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        });
        let t = Instant::now();
        rig.exec_cmds(&cmds);
        times.push(t.elapsed().as_secs_f64() * 1e3);
        next += period;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now;
        }
    }
    assert_eq!(rig.take_errors(), vec![]);
    rig.exec.flush_pipeline_manifest();
    let first = times[0];
    let mut s = times.clone();
    s.sort_by(|a, b| a.total_cmp(b));
    let p = |q: f64| s[((s.len() - 1) as f64 * q).round() as usize];
    let over = |ms: f64| times.iter().filter(|&&t| t > ms).count();
    let st = rig.stats();
    println!(
        "PW_RESULT {{\"seed\":{seed},\"shaders\":{count},\"ops\":{ops},\"load_ms\":{load_ms},\"prewarm\":{},\"frames\":{},\"first_ms\":{first:.2},\"p50_ms\":{:.2},\"p99_ms\":{:.2},\"max_ms\":{:.2},\"over_16ms\":{},\"over_33ms\":{},\"to_first_frame_ms\":{:.0},\"pipelines_built\":{},\"pipeline_build_ms\":{:.1},\"prewarm_entries\":{},\"prewarm_built\":{},\"prewarm_ready\":{},\"prewarm_waited\":{},\"prewarm_build_ms\":{:.1},\"prewarm_workers\":{},\"compile_ms\":{:.1}}}",
        manifest.is_some(),
        times.len(),
        p(0.5),
        p(0.99),
        p(1.0),
        over(16.7),
        over(33.3),
        (t0.duration_since(t_start).as_secs_f64() * 1e3 + first),
        st.pipelines_built,
        st.pipeline_build_us as f64 / 1e3,
        st.prewarm_entries,
        st.prewarm_built,
        st.prewarm_ready,
        st.prewarm_waited,
        st.prewarm_build_us as f64 / 1e3,
        st.prewarm_workers,
        st.shader_compile_us as f64 / 1e3,
    );
}
