//! GPU clock keep-alive A/B (`warm`): a fill-bound frame (full-screen
//! draws into 2560x1440) that the "app" waits for before it records the next, separated
//! by a CPU gap (game logic, an emulated CPU, a frame limiter), with the keep-alive off
//! and on in A/B/B/A windows. Prints per-gap medians and p90 of the frame's wall time
//! (submit to completion) and its GPU time; with `VMMATE_IOREPORT=<ioreport-power tool>`
//! also GPU power and P-state residency over a 10 s window per arm. Measurement only:
//!   cargo test --release -p vmmate-gpu --test keepalive -- --ignored --nocapture
//! (GPU work: run it under `scripts/with-lock.sh gpu-tests`.)
#![cfg(target_os = "macos")]
mod common;

use common::*;
use std::time::{Duration, Instant};
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Data, List};

const BIG_RT: u32 = 60;
const BIG_RTV: u32 = 61;
const SMALL_RT: u32 = 62;
const FULL_VB: u32 = 63;
const W: u32 = 2560;
const H: u32 = 1440;

static BIG_COLORS: [ColorAttachment; 1] = [ColorAttachment {
    rtv: BIG_RTV,
    load: LoadAction::Clear,
    clear: [0.0, 0.0, 0.0, 1.0],
}];
static BIG_VIEWPORT: [Viewport; 1] = [Viewport {
    x: 0.0,
    y: 0.0,
    width: W as f32,
    height: H as f32,
    min_depth: 0.0,
    max_depth: 1.0,
}];
static FULL_VBS: [VertexBuffer; 1] = [VertexBuffer {
    buffer: FULL_VB,
    stride: 24,
    offset: 0,
}];

fn rig() -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    // One triangle covering the whole target, clockwise (D3D's front face).
    #[rustfmt::skip]
    let full = floats(&[
        -1.0, -1.0, 0.3, 0.2, 0.1, 1.0,
        -1.0,  3.0, 0.3, 0.2, 0.1, 1.0,
         3.0, -1.0, 0.3, 0.2, 0.1, 1.0,
    ]);
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: BIG_RT,
            desc: tex_desc(DXGI_B8G8R8A8_UNORM, W, H),
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateView {
            id: BIG_RTV,
            kind: ViewKind::RenderTarget,
            desc: rtv_desc(BIG_RT),
        },
        Cmd::CreateTexture2D {
            id: SMALL_RT,
            desc: tex_desc(DXGI_B8G8R8A8_UNORM, 16, 16),
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateBuffer {
            id: FULL_VB,
            desc: BufferDesc {
                size: full.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&full),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

/// One frame of `draws` full-screen draws, then a Present the executor reads back (it
/// waits for the GPU: the app waits for each frame). Returns (wall ms, GPU ms).
fn frame(rig: &mut Rig, draws: u32) -> (f64, f64) {
    let gpu0 = rig.stats().gpu_us;
    let t = Instant::now();
    let head = [
        Cmd::BeginPass {
            colors: List::Slice(&BIG_COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState { state: state() },
        Cmd::SetViewports {
            viewports: List::Slice(&BIG_VIEWPORT),
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&FULL_VBS),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Vertex,
            slot: 0,
            buffer: VS_CB,
            offset: 0,
            size: 0,
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &[0u8; 16],
        },
    ];
    for c in &head {
        rig.p.try_push(c).unwrap();
    }
    for _ in 0..draws {
        rig.p
            .try_push(&Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            })
            .unwrap();
    }
    rig.p.try_push(&Cmd::EndPass).unwrap();
    rig.p
        .try_push(&Cmd::Present {
            texture: SMALL_RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        })
        .unwrap();
    rig.run();
    let wall = t.elapsed().as_secs_f64() * 1e3;
    (wall, (rig.stats().gpu_us - gpu0) as f64 / 1e3)
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(|a, b| a.total_cmp(b));
    v[((v.len() - 1) as f64 * p).round() as usize]
}

/// Sleeps `d` precisely (sleep most of it, spin the rest).
fn gap(d: Duration) {
    let end = Instant::now() + d;
    if d > Duration::from_millis(2) {
        std::thread::sleep(d - Duration::from_millis(1));
    }
    while Instant::now() < end {
        std::hint::spin_loop();
    }
}

fn power(tool: &str, secs: u32) -> std::process::Child {
    std::process::Command::new(tool)
        .arg((secs * 1000).to_string())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("ioreport tool")
}

fn cpu_s() -> f64 {
    // SAFETY: getrusage fills the struct.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `ru` is a live, writable rusage for getrusage to fill.
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

#[test]
#[ignore]
fn keepalive_ab() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let target_ms: f64 = std::env::var("KA_TARGET_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(6.0);
    // Calibrate the draw count so that back-to-back frames take ~target_ms on the GPU.
    let mut draws = 32u32;
    for _ in 0..12 {
        let mut v: Vec<f64> = (0..8).map(|_| frame(&mut rig, draws).1).collect();
        let g = pct(&mut v, 0.5);
        let next = ((f64::from(draws) * target_ms / g.max(0.05)) as u32).clamp(1, 20000);
        if (next as f64 - draws as f64).abs() / draws as f64 <= 0.05 {
            break;
        }
        draws = next;
    }
    assert_eq!(rig.take_errors(), vec![]);
    eprintln!("calibrated: {draws} full-screen draws/frame ~ {target_ms} ms GPU back to back");
    let frames = 40usize;
    let gaps: Vec<u64> = std::env::var("KA_GAPS_MS")
        .ok()
        .map(|v| v.split(',').filter_map(|g| g.parse().ok()).collect())
        .unwrap_or_else(|| vec![0, 2, 5, 10, 20]);
    eprintln!(
        "gap_ms arm  wall_p50 wall_p90 gpu_p50 gpu_p90 (ms; {frames} frames x 2 windows, A/B/B/A) spins"
    );
    for &g in &gaps {
        // arms: 0 off, 1 on, 2 auto (the CPU-gap gate), in the order A B C C B A
        let mut res: [(Vec<f64>, Vec<f64>); 3] = Default::default();
        let mut spins = [0u64; 3];
        let mut gap_us = 0;
        for arm in [0usize, 1, 2, 2, 1, 0] {
            rig.exec
                .set_keepalive_mode(match arm {
                    0 => None,
                    a => Some(vmmate_gpu::warm::WarmMode {
                        spin_us: 1000,
                        auto: a == 2,
                    }),
                })
                .unwrap();
            let s0 = rig.stats().keepalive_spins;
            for i in 0..frames + 5 {
                let (w, gp) = frame(&mut rig, draws);
                if i >= 5 {
                    res[arm].0.push(w);
                    res[arm].1.push(gp);
                }
                gap(Duration::from_millis(g));
            }
            let st = rig.stats();
            spins[arm] += st.keepalive_spins - s0;
            if arm == 2 {
                gap_us = st.keepalive_gap_us;
            }
        }
        for (arm, (w, gp)) in res.iter_mut().enumerate() {
            eprintln!(
                "{g:>6} {:<4} {:>8.2} {:>8.2} {:>7.2} {:>7.2} {}{}",
                ["off", "on", "auto"][arm],
                pct(w, 0.5),
                pct(w, 0.9),
                pct(gp, 0.5),
                pct(gp, 0.9),
                if arm == 0 {
                    "-".to_string()
                } else {
                    spins[arm].to_string()
                },
                if arm == 2 {
                    format!(" (measured gap {gap_us} us)")
                } else {
                    String::new()
                },
            );
        }
    }
    assert_eq!(rig.take_errors(), vec![]);
    // Power: a 10 s window per arm at one gap (A/B), with the IOReport sampler.
    if let Ok(tool) = std::env::var("VMMATE_IOREPORT") {
        let g = std::env::var("KA_POWER_GAP_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10u64);
        for arm in [0usize, 1, 1, 0] {
            rig.exec.set_keepalive((arm == 1).then_some(1000)).unwrap();
            let (c0, t0) = (cpu_s(), Instant::now());
            let child = power(&tool, 10);
            let mut walls = Vec::new();
            while t0.elapsed() < Duration::from_secs(10) {
                walls.push(frame(&mut rig, draws).0);
                gap(Duration::from_millis(g));
            }
            let out = child.wait_with_output().unwrap();
            let cpu = (cpu_s() - c0) / t0.elapsed().as_secs_f64() * 100.0;
            eprintln!(
                "power gap {g} ms keepalive {}: frames {} wall_p50 {:.2} ms process CPU {cpu:.1} % {}",
                if arm == 1 { "on" } else { "off" },
                walls.len(),
                pct(&mut walls, 0.5),
                String::from_utf8_lossy(&out.stdout).trim(),
            );
        }
        // Idle: no frames at all, the keep-alive on: it must park (no spins, no GPU).
        rig.exec.set_keepalive(Some(1000)).unwrap();
        frame(&mut rig, draws);
        std::thread::sleep(Duration::from_millis(300));
        let s0 = rig.stats().keepalive_spins;
        let out = power(&tool, 3).wait_with_output().unwrap();
        eprintln!(
            "idle (keepalive on, no presents) 3 s: spins {} {}",
            rig.stats().keepalive_spins - s0,
            String::from_utf8_lossy(&out.stdout).trim()
        );
    }
    rig.exec.set_keepalive(None).unwrap();
}

/// The keep-alive parks when frames stop: no spins once presents have stopped for
/// longer than its idle limit, and none while the app's own work is in flight.
#[test]
fn keepalive_parks_when_presents_stop() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    rig.exec.set_keepalive(Some(200)).unwrap();
    // (the kernel compiles on the keep-alive thread first: present until it spins)
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(3)
        && rig.stats().keepalive_spins == 0
        && rig.stats().keepalive_locked_pauses == 0
    {
        frame(&mut rig, 1);
        std::thread::sleep(Duration::from_millis(20));
    }
    let st = rig.stats();
    // (a locked screen or a sleeping display pauses it: nothing to assert then)
    if st.keepalive_locked_pauses == 0 {
        assert!(st.keepalive_spins > 0, "no spins while presenting");
    }
    std::thread::sleep(vmmate_gpu::warm::IDLE + Duration::from_millis(150));
    let parked = rig.stats().keepalive_spins;
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(rig.stats().keepalive_spins, parked, "spins while idle");
    rig.exec.set_keepalive(None).unwrap();
    assert_eq!(rig.take_errors(), vec![]);
}
