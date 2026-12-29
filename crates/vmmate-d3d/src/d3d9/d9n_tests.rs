//! G06 (FUNDAMENTALS-GRAPHICS F22): a shader's float constants are written once, with its own
//! `def` registers in place, straight into the recorder's buffer ([`put_float_constants`]).
//!
//! D9N W0b (docs/designs/d3d9-wow64-native.md §6): the kill bench of the native D3D9 front. A
//! Heaven-D3D9-shaped stream through [`Core`] and its recorder, each call under the device's core
//! lock as d3d9/com.rs takes it, so the host build (native aarch64) and the i686 build under the
//! engine's JIT time the code that moves. Per draw: three render states, two sampler states, three
//! textures, a stream and an index buffer change, 8 vertex and 2 pixel shader constant registers and
//! an indexed draw; a shader pair every 8th draw. A warm-up round (ring pages, variant compiles and,
//! under the JIT, translation), then 5 timed rounds; the consumer's ring walk (executor work, run in
//! the kick) is timed apart and left out.
//! `cargo test -p vmmate-d3d --release --lib d9n_front_draw_rounds_bench -- --ignored --nocapture`

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use vmmate_gpucmd::{Any, Cmd, Consumer};

use super::*;

/// vs_2_0: dcl_position v0, dcl_texcoord v1, mov oPos v0, mov oT0 v1.
const VS: [u32; 12] = [
    0xfffe_0200,
    0x0200_001f,
    0x8000_0000,
    0x900f_0000,
    0x0200_001f,
    0x8000_0005,
    0x900f_0001,
    0x0200_0001,
    0xc00f_0000,
    0x90e4_0000,
    0x0200_0001,
    0xe00f_0000,
];
const VS_TAIL: [u32; 2] = [0x90e4_0001, 0x0000_ffff];
/// ps_2_0: dcl t0, dcl_2d s0, texld r0 t0 s0, mul r0 r0 c0, mov oC0 r0.
const PS: [u32; 18] = [
    0xffff_0200,
    0x0200_001f,
    0x8000_0000,
    0xb00f_0000,
    0x0200_001f,
    0x9000_0000,
    0xa00f_0800,
    0x0300_0042,
    0x800f_0000,
    0xb0e4_0000,
    0xa0e4_0800,
    0x0300_0005,
    0x800f_0000,
    0x80e4_0000,
    0xa0e4_0000,
    0x0200_0001,
    0x800f_0800,
    0x80e4_0000,
];

fn image(
    r: &mut Recorder,
    g: &Arc<Graveyard>,
    kind: ImageKind,
    usage_: u32,
    size: u32,
) -> Arc<Image> {
    image_of(r, g, kind, usage_, size, d3dfmt::A8R8G8B8).expect("image")
}

fn image_of(
    r: &mut Recorder,
    g: &Arc<Graveyard>,
    kind: ImageKind,
    usage_: u32,
    size: u32,
    fmt: u32,
) -> Option<Arc<Image>> {
    let d = ImageDesc {
        kind,
        d3dfmt: fmt,
        width: size,
        height: size,
        depth: 1,
        levels: 1,
        usage: usage_,
        pool: pool::DEFAULT,
        samples: 1,
        lockable: false,
    };
    create_image(Some(r), g, d).ok().map(Arc::new)
}

/// The app's registers come out as they are, a shader's `def` registers replace theirs, and a
/// `def` outside the used range (or past any range, as a corrupt token could name) writes nothing.
#[test]
fn g06_float_constants_take_the_shaders_defs_in_place() {
    let f: Vec<[f32; 4]> = (0..4).map(|i| [i as f32; 4]).collect();
    let defs = [
        (1, [9.0; 4]),
        (3, [7.0, 6.0, 5.0, 4.0]),
        (4, [1.0; 4]),
        (u32::MAX, [2.0; 4]),
    ];
    let mut out = vec![0xaa; 3];
    out.clear();
    put_float_constants(&mut out, &f, &defs);
    let want = [[0.0; 4], [9.0; 4], [2.0; 4], [7.0, 6.0, 5.0, 4.0]];
    assert_eq!(out, as_bytes(&want));
    let mut none = Vec::new();
    put_float_constants(&mut none, &f, &[]);
    assert_eq!(none, as_bytes(&f));
    let mut empty = Vec::new();
    put_float_constants(&mut empty, &[], &defs);
    assert!(empty.is_empty());
}

#[test]
#[ignore]
fn d9n_front_draw_rounds_bench() {
    // a P core where the scheduler can give one (an E core runs the stream 2-3x slower)
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn pthread_set_qos_class_self_np(qos: u32, relative: i32) -> i32;
        }
        // SAFETY: sets this thread's QoS class (QOS_CLASS_USER_INTERACTIVE); no memory is passed.
        unsafe { pthread_set_qos_class_self_np(0x21, 0) };
    }
    let mut rec = Recorder::new_host().expect("recorder");
    let (base, len) = rec.ring_memory();
    // SAFETY: the ring outlives the kick hook (owned by the same recorder).
    let mut c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    let drain_ns = Arc::new(AtomicU64::new(0));
    let drained = drain_ns.clone();
    rec.set_kick(Box::new(move || {
        let t = std::time::Instant::now();
        while let Some(x) = c.next_any() {
            if let Ok(Any::Core(Cmd::Fence { value })) = x {
                c.signal_fence(value);
            }
        }
        drained.fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }));
    let g = Arc::new(Graveyard::default());
    let rt = image(
        &mut rec,
        &g,
        ImageKind::RenderTarget,
        usage::RENDERTARGET,
        64,
    );
    let textures: Vec<Arc<Image>> = (0..68)
        .map(|_| image(&mut rec, &g, ImageKind::Texture, 0, 16))
        .collect();
    let vbs: Vec<Arc<Buffer9>> = (0..4)
        .map(|_| {
            Arc::new(
                create_buffer(Some(&mut rec), &g, 20 * 24, 0, pool::DEFAULT, 0x102, 0).expect("vb"),
            )
        })
        .collect();
    let ibs: Vec<Arc<Buffer9>> = (0..4)
        .map(|_| {
            Arc::new(
                create_buffer(
                    Some(&mut rec),
                    &g,
                    2 * 36,
                    0,
                    pool::DEFAULT,
                    0,
                    d3dfmt::INDEX16,
                )
                .expect("ib"),
            )
        })
        .collect();
    let vs_code = [&VS[..], &VS_TAIL[..]].concat();
    let ps_code = [&PS[..], &[0x0000_ffff][..]].concat();
    let vss: Vec<Arc<Shader9>> = (0..5)
        .map(|_| Arc::new(Shader9::new(vs_code.clone(), &g).expect("vs")))
        .collect();
    let pss: Vec<Arc<Shader9>> = (0..7)
        .map(|_| Arc::new(Shader9::new(ps_code.clone(), &g).expect("ps")))
        .collect();
    let core = Mutex::new(Core::new(g, 64, 64, false));
    {
        let mut k = core.lock().unwrap();
        k.set_fvf(0x102);
        k.set_render_target(0, Some((rt, 0)));
    }
    let n = 100_000u32;
    let consts = [[0.5f32; 4]; 8];
    // mode 0: the stream; 1: its setters only; 2: its draws only (state set once)
    let round = |rec: &mut Recorder, mode: u8| {
        let d0 = drain_ns.load(Ordering::Relaxed);
        let start = std::time::Instant::now();
        for i in 0..n {
            let k = i % 64;
            if mode == 2 && i > 0 {
                core.lock()
                    .unwrap()
                    .draw_indexed(rec, 4, 0, 0, 12)
                    .expect("draw");
                continue;
            }
            if i % 8 == 0 {
                core.lock()
                    .unwrap()
                    .set_vertex_shader(Some(vss[(k % 5) as usize].clone()));
                core.lock()
                    .unwrap()
                    .set_pixel_shader(Some(pss[(k % 7) as usize].clone()));
            }
            core.lock()
                .unwrap()
                .set_render_state(d3drs::CULLMODE as u32, 2 + (i & 1));
            core.lock()
                .unwrap()
                .set_render_state(d3drs::ALPHABLENDENABLE as u32, (k % 4 == 0) as u32);
            core.lock()
                .unwrap()
                .set_render_state(d3drs::ZWRITEENABLE as u32, 1);
            core.lock()
                .unwrap()
                .set_sampler_state(0, d3dsamp::ADDRESSU as u32, 1);
            core.lock()
                .unwrap()
                .set_sampler_state(0, d3dsamp::MAGFILTER as u32, 2);
            core.lock()
                .unwrap()
                .set_texture(0, Some(textures[k as usize].clone()));
            core.lock()
                .unwrap()
                .set_texture(1, Some(textures[64 + (k % 3) as usize].clone()));
            core.lock()
                .unwrap()
                .set_texture(2, Some(textures[67].clone()));
            core.lock().unwrap().streams[0] = Stream {
                buffer: Some(vbs[(k % 4) as usize].clone()),
                offset: 0,
                stride: 20,
            };
            core.lock().unwrap().indices = Some(ibs[(k % 4) as usize].clone());
            core.lock()
                .unwrap()
                .set_vs_f(0, &consts)
                .expect("vs constants");
            core.lock()
                .unwrap()
                .set_ps_f(0, &consts[..2])
                .expect("ps constants");
            if mode != 1 {
                core.lock()
                    .unwrap()
                    .draw_indexed(rec, 4, 0, 0, 12)
                    .expect("draw");
            }
        }
        rec.flush();
        let total = start.elapsed().as_nanos() as f64;
        let drain = (drain_ns.load(Ordering::Relaxed) - d0) as f64;
        (total - drain) / f64::from(n)
    };
    // D9N_PROFILE_SECS=n: unchanged draws with the memo on for n seconds (for `sample`), then stop
    if let Some(secs) = std::env::var("D9N_PROFILE_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
    {
        DRAW_MEMO_TEST.with(|c| c.set(Some(true)));
        round(&mut rec, 0);
        let t = std::time::Instant::now();
        let mode = std::env::var("D9N_PROFILE_MODE")
            .ok()
            .and_then(|s| s.parse::<u8>().ok())
            .unwrap_or(2);
        while t.elapsed().as_secs() < secs {
            println!("profile round {:.0} ns per draw", round(&mut rec, mode));
        }
        DRAW_MEMO_TEST.with(|c| c.set(None));
        return;
    }
    // W0d: the arms alternate (A B A B) in one process, VMMATE_D3D9_DRAW_MEMO off and on
    for memo in [false, true, false, true] {
        DRAW_MEMO_TEST.with(|c| c.set(Some(memo)));
        core.lock().unwrap().invalidate();
        let arm = if memo { "memo on" } else { "memo off" };
        let warm = round(&mut rec, 0);
        let mut ns: Vec<f64> = (0..5).map(|_| round(&mut rec, 0)).collect();
        ns.sort_by(f64::total_cmp);
        println!(
            "d9n front draw rounds bench [{arm}] (core + recorder, ring walk excluded): warm-up {warm:.0} ns, rounds {:.0}/{:.0}/{:.0}/{:.0}/{:.0} ns per draw (min/median {:.0}/{:.0})",
            ns[0], ns[1], ns[2], ns[3], ns[4], ns[0], ns[2]
        );
        for (mode, what) in [(1, "setters only"), (2, "draws only, state unchanged")] {
            let mut ns: Vec<f64> = (0..3).map(|_| round(&mut rec, mode)).collect();
            ns.sort_by(f64::total_cmp);
            println!(
                "d9n front draw rounds bench [{arm}], {what}: min/median {:.0}/{:.0} ns per draw",
                ns[0], ns[1]
            );
        }
    }
    DRAW_MEMO_TEST.with(|c| c.set(None));
}

/// One arm of [`w0d_draw_memo_records_what_lookups_record`]: a host recorder whose commands are
/// collected as text, and its device's resources.
struct MemoArm {
    rec: Recorder,
    out: Arc<Mutex<Vec<String>>>,
    core: Core,
    textures: Vec<Arc<Image>>,
    vbs: Vec<Arc<Buffer9>>,
    ib: Arc<Buffer9>,
    vss: Vec<Arc<Shader9>>,
    pss: Vec<Arc<Shader9>>,
}

fn memo_arm() -> MemoArm {
    let mut rec = Recorder::new_host().expect("recorder");
    let (base, len) = rec.ring_memory();
    // SAFETY: the ring outlives the kick hook (owned by the same recorder).
    let mut c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    let out = Arc::new(Mutex::new(Vec::new()));
    let seen = out.clone();
    rec.set_kick(Box::new(move || {
        while let Some(x) = c.next_any() {
            seen.lock().unwrap().push(format!("{x:?}"));
            let fence = match x {
                Ok(Any::Core(Cmd::Fence { value })) => Some(value),
                _ => None,
            };
            if let Some(value) = fence {
                c.signal_fence(value);
            }
        }
    }));
    let g = Arc::new(Graveyard::default());
    let rt = image(
        &mut rec,
        &g,
        ImageKind::RenderTarget,
        usage::RENDERTARGET,
        64,
    );
    let mut textures: Vec<Arc<Image>> = (0..4)
        .map(|_| image(&mut rec, &g, ImageKind::Texture, 0, 16))
        .collect();
    textures.push(image(&mut rec, &g, ImageKind::Cube, 0, 16));
    // the pixel key's shadow and replicate classes (dirty.ps_key)
    for f in [d3dfmt::D24S8, d3dfmt::INTZ] {
        if let Some(t) = image_of(&mut rec, &g, ImageKind::Texture, usage::DEPTHSTENCIL, 16, f) {
            textures.push(t);
        }
    }
    let vbs = (0..3)
        .map(|_| {
            Arc::new(
                create_buffer(Some(&mut rec), &g, 64 * 32, 0, pool::DEFAULT, 0, 0).expect("vb"),
            )
        })
        .collect();
    let ib = Arc::new(
        create_buffer(
            Some(&mut rec),
            &g,
            2 * 64,
            0,
            pool::DEFAULT,
            0,
            d3dfmt::INDEX16,
        )
        .expect("ib"),
    );
    let vs_code = [&VS[..], &VS_TAIL[..]].concat();
    let ps_code = [&PS[..], &[0x0000_ffff][..]].concat();
    let vss = (0..2)
        .map(|_| Arc::new(Shader9::new(vs_code.clone(), &g).expect("vs")))
        .collect();
    let pss = (0..2)
        .map(|_| Arc::new(Shader9::new(ps_code.clone(), &g).expect("ps")))
        .collect();
    let mut core = Core::new(g, 64, 64, false);
    core.set_render_target(0, Some((rt, 0)));
    MemoArm {
        rec,
        out,
        core,
        textures,
        vbs,
        ib,
        vss,
        pss,
    }
}

/// W0d: with VMMATE_D3D9_DRAW_MEMO on, a random stream of state changes and draws records exactly
/// the commands it records with every draw looking its picks up again (memo off): shader variants
/// across shader, declaration, texture class, fog, alpha test, point and transform changes, input
/// layouts across stream frequencies, samplers across sampler states.
#[test]
fn w0d_draw_memo_records_what_lookups_record() {
    let mut arms = [memo_arm(), memo_arm()];
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = |n: u32| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((seed >> 33) as u32) % n
    };
    let fvfs = [0x102u32, 0x142, 0x104, 0x112];
    let states = [
        d3drs::FOGENABLE,
        d3drs::FOGTABLEMODE,
        d3drs::ALPHATESTENABLE,
        d3drs::ALPHAREF,
        d3drs::SHADEMODE,
        d3drs::CULLMODE,
        d3drs::CLIPPLANEENABLE,
        d3drs::POINTSPRITEENABLE,
        d3drs::ZWRITEENABLE,
        d3drs::ALPHABLENDENABLE,
    ];
    for step in 0..6000u32 {
        let op = next(16);
        let a = next(64);
        let b = next(8);
        for (i, arm) in arms.iter_mut().enumerate() {
            DRAW_MEMO_TEST.with(|c| c.set(Some(i == 1)));
            let k = &mut arm.core;
            let r = &mut arm.rec;
            match op {
                0 => k.set_vertex_shader((a % 3 != 2).then(|| arm.vss[(a % 2) as usize].clone())),
                1 => k.set_pixel_shader((a % 3 != 2).then(|| arm.pss[(a % 2) as usize].clone())),
                2 => k.set_fvf(fvfs[(a % 4) as usize]),
                3 | 4 => {
                    let t = arm
                        .textures
                        .get((a as usize) % (arm.textures.len() + 1))
                        .cloned();
                    k.set_texture(b % 3, t);
                }
                5 => k.set_render_state(states[(a % 10) as usize] as u32, b % 4),
                6 => k.set_sampler_state(b % 3, d3dsamp::MAGFILTER as u32, a % 3),
                7 => k.set_stage_state(
                    b % 3,
                    d3dtss::TEXTURETRANSFORMFLAGS as u32,
                    [0, 0x102, 2][(a % 3) as usize],
                ),
                8 => {
                    let mut m = IDENTITY;
                    m[2][3] = (a % 2) as f32;
                    m[3][3] = 1.0 - (a % 2) as f32;
                    k.set_transform(ts::PROJECTION, m);
                }
                9 => {
                    k.streams[(b % 2) as usize] = Stream {
                        buffer: (a % 4 != 3).then(|| arm.vbs[(a % 3) as usize].clone()),
                        offset: 32 * (a / 4 % 2),
                        stride: 32,
                    };
                    k.indices = Some(arm.ib.clone());
                }
                10 => {
                    k.stream_freq[(b % 2) as usize] =
                        [1, 0x4000_0002, 0x8000_0001][(a % 3) as usize]
                }
                11 => k.set_vs_f(a % 8, &[[a as f32; 4]]).expect("vs constants"),
                12 if a % 16 == 0 => k.invalidate(),
                _ => {
                    k.indices = Some(arm.ib.clone());
                    let pt = [4u32, 4, 5, 1][(b % 4) as usize];
                    // the same draw again (a replayed setup) every other time
                    for _ in 0..1 + (b & 1) {
                        let _ = if a % 2 == 0 {
                            k.draw_indexed(r, pt, 0, 0, 1 + a % 8)
                        } else {
                            k.draw(r, pt, 0, 1 + a % 8)
                        };
                    }
                }
            }
            if step % 500 == 499 {
                r.flush();
            }
        }
    }
    DRAW_MEMO_TEST.with(|c| c.set(None));
    for arm in &mut arms {
        arm.rec.flush();
    }
    let [off, on] = &arms;
    let (off, on) = (off.out.lock().unwrap(), on.out.lock().unwrap());
    let s = arms[0].core.stats;
    assert!(
        s.draws > 1000 && s.ff_vs_shaders > 2,
        "{} commands, {s:?}",
        off.len()
    );
    let at = off.iter().zip(on.iter()).position(|(x, y)| x != y);
    assert_eq!(
        at.map(|i| (i, &off[i], &on[i])),
        None,
        "first difference (memo off, memo on)"
    );
    assert_eq!(off.len(), on.len());
    assert_eq!(arms[0].core.stats, arms[1].core.stats);
}

/// W0d: a texture of another shadow or replicate class marks the pixel variant key, one of the same
/// class does not.
#[test]
fn w0d_texture_class_marks_the_pixel_key() {
    let arm = memo_arm();
    let mut k = arm.core;
    let (t0, t1) = (arm.textures[0].clone(), arm.textures[1].clone());
    k.set_texture(0, Some(t0));
    let _ = k.take_dirty();
    k.set_texture(0, Some(t1.clone()));
    assert!(!k.dirty.ps_key && !k.dirty.ff_ps, "same class");
    assert!(k.dirty.textures, "another texture");
    for f in [d3dfmt::D24S8, d3dfmt::INTZ] {
        let Some(d) = arm.textures.iter().find(|t| t.d3dfmt == f) else {
            continue;
        };
        k.set_texture(0, Some(d.clone()));
        assert!(k.dirty.ps_key, "class of {f:#x}");
        k.set_texture(0, Some(t1.clone()));
        let _ = k.take_dirty();
    }
}
