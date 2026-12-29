//! Translated compute shaders dispatched on the GPU with exact results: raw and
//! structured buffers (bounds per D3D), TGSM with barriers, atomics (buffer, TGSM-free
//! typed UAV), typed UAV write/read-back. Shaders: crates/vmmate-dxbc/tests/shaders/cs.rs.
//! Bindings follow Translated::resources (backend contract).
#![cfg(target_os = "macos")]

#[path = "../../vmmate-dxbc/tests/shaders/mod.rs"]
mod shaders;
mod support;

use support::raw::{self, Bindings, fmt, ty};
use support::*;
use vmmate_dxbc::msl::{TextureKind, UAV_SIZES_SLOT};
use vmmate_metal::{Buffer, Device, Pool};

const SENTINEL: u32 = 0xdead_beef;

fn read_words(b: &Buffer, n: usize) -> Vec<u32> {
    let mut out = vec![0u8; n * 4];
    b.read(0, &mut out).unwrap();
    out.chunks(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect()
}

fn kernel(dev: &Device, bytes: &[u8]) -> (vmmate_dxbc::msl::Translated, raw::Obj) {
    let (t, f) = compile(dev, bytes);
    assert_eq!(t.entry, "cs_main");
    let p = raw::compute_pipeline(dev, &f);
    (t, p)
}

fn run(
    dev: &Device,
    p: &raw::Obj,
    b: &Bindings<'_>,
    groups: [usize; 3],
    t: &vmmate_dxbc::msl::Translated,
) {
    let tg = t
        .threads_per_group
        .expect("compute shaders report their group size");
    let q = dev.new_queue().unwrap();
    raw::dispatch(q.raw(), p, b, groups, tg.map(|v| v as usize));
}

#[test]
fn raw_buffers_load_store_and_bounds() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let (t, p) = kernel(&dev, &shaders::cs::raw_copy());
    // resources as reported: t0 raw SRV, u0/u1 raw UAVs + the sizes buffer
    assert_eq!(t.resources.textures[0].kind, TextureKind::RawBuffer);
    assert_eq!(t.resources.uavs.len(), 2);
    assert_eq!(t.resources.uav_sizes_slot, Some(UAV_SIZES_SLOT));
    let src: Vec<u32> = (0..20).collect(); // 80 bytes: threads 5..7 read past the end
    let src_buf = dev.new_buffer_with_bytes(&words(&src)).unwrap();
    let srv = raw::texture_buffer(&src_buf, fmt::R32_UINT, 0, 20, 1);
    let dst = dev.new_buffer_with_bytes(&words(&[SENTINEL; 40])).unwrap();
    let info = dev.new_buffer_with_bytes(&words(&[SENTINEL; 4])).unwrap();
    // u0 is 96 bytes (24 words) as far as the shader knows: threads 6, 7 are dropped
    let sizes = words(&[96, 8, 0, 0, 0, 0, 0, 0]);
    let b = Bindings {
        textures: vec![(0, srv.obj.0)],
        buffers: vec![
            (t.resources.uavs[0].slot as usize, &dst),
            (t.resources.uavs[1].slot as usize, &info),
        ],
        bytes: vec![(UAV_SIZES_SLOT as usize, sizes)],
        ..Default::default()
    };
    run(&dev, &p, &b, [1, 1, 1], &t);
    let got = read_words(&dst, 40);
    for (i, w) in got.iter().enumerate() {
        let want = match i {
            0..20 => i as u32 + 1000,
            20..24 => 1000, // out-of-range load reads 0
            _ => SENTINEL,  // out-of-range store dropped
        };
        assert_eq!(*w, want, "word {i}");
    }
    // bufinfo: byte sizes of t0 and u0
    assert_eq!(read_words(&info, 4), [80, 96, SENTINEL, SENTINEL]);
}

#[test]
fn structured_buffers_index_offset_and_bounds() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let (t, p) = kernel(&dev, &shaders::cs::structured_copy());
    assert_eq!(
        t.resources.textures[0].kind,
        TextureKind::StructuredBuffer { stride: 12 }
    );
    let src: Vec<u32> = (0..4)
        .flat_map(|i| [i * 10, i * 10 + 1, i * 10 + 2])
        .collect();
    let src_buf = dev.new_buffer_with_bytes(&words(&src)).unwrap();
    let srv = raw::texture_buffer(&src_buf, fmt::R32_UINT, 0, 12, 1);
    let dst = dev.new_buffer_with_bytes(&words(&[SENTINEL; 16])).unwrap();
    let b = Bindings {
        textures: vec![(1, srv.obj.0)],
        buffers: vec![(t.resources.uavs[0].slot as usize, &dst)],
        // u1: 5 structures of 8 bytes
        bytes: vec![(UAV_SIZES_SLOT as usize, words(&[0, 40, 0, 0, 0, 0, 0, 0]))],
        ..Default::default()
    };
    run(&dev, &p, &b, [1, 1, 1], &t);
    let got = read_words(&dst, 16);
    let mut want = Vec::new();
    for i in 0..4 {
        want.extend([i * 10 + 1, i * 10 + 2]);
    }
    want.extend([0, 0]); // structure 4 read past the 4-structure SRV
    want.extend([SENTINEL; 6]); // structure 5 is outside u1
    assert_eq!(got, want);
}

#[test]
fn tgsm_with_barrier_exchanges_between_threads() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let (t, p) = kernel(&dev, &shaders::cs::tgsm_barrier());
    assert_eq!(t.threads_per_group, Some([64, 1, 1]));
    let dst = dev.new_buffer_with_bytes(&words(&[SENTINEL; 128])).unwrap();
    let b = Bindings {
        buffers: vec![(0, &dst)],
        bytes: vec![(UAV_SIZES_SLOT as usize, words(&[512, 0, 0, 0, 0, 0, 0, 0]))],
        ..Default::default()
    };
    run(&dev, &p, &b, [2, 1, 1], &t);
    let got = read_words(&dst, 128);
    for (i, w) in got.iter().enumerate() {
        assert_eq!(*w, 64 - (i as u32 % 64), "word {i}");
    }
}

#[test]
fn atomics_on_buffers_and_typed_uavs() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let (t, p) = kernel(&dev, &shaders::cs::atomics());
    let u0 = dev
        .new_buffer_with_bytes(&words(&[0, 0, 0, 5, 0, SENTINEL, SENTINEL, SENTINEL]))
        .unwrap();
    let u1 = dev.new_buffer_with_bytes(&words(&[SENTINEL; 64])).unwrap();
    // R32Uint 4x1, read | write | atomic usage
    let u2 = raw::texture(
        &dev,
        ty::T2D,
        fmt::R32_UINT,
        (4, 1, 1),
        1,
        1,
        0x1 | 0x2 | 0x20,
    );
    u2.upload(0, 0, [0, 0, 0, 4, 1, 1], &words(&[0; 4]));
    let typed = t.resources.uavs.iter().find(|u| u.register == 2).unwrap();
    let b = Bindings {
        textures: vec![(typed.slot as usize, u2.obj.0)],
        buffers: vec![(0, &u0), (1, &u1)],
        bytes: vec![(UAV_SIZES_SLOT as usize, words(&[20, 256, 0, 0, 0, 0, 0, 0]))],
        ..Default::default()
    };
    run(&dev, &p, &b, [1, 1, 1], &t);
    assert_eq!(
        read_words(&u0, 8),
        [
            64,
            63,
            (-63i32) as u32,
            1005,
            64,
            SENTINEL,
            SENTINEL,
            SENTINEL
        ]
    );
    let mut originals = read_words(&u1, 64);
    originals.sort();
    assert_eq!(originals, (0..64).collect::<Vec<u32>>());
    let tex: Vec<u32> = u2
        .read([0, 0, 4, 1])
        .chunks(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    assert_eq!(tex, [16, 16, 16, 16]);
}

/// Append / consume through the hidden counters (D3D11.3 5.3.10): consume returns the
/// count after its decrement, alloc the count before its increment; 16 consumes past
/// zero read element 0xffff_fff0.. (out of range: 0).
#[test]
fn append_consume_counters() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let next = vmmate_dxbc::msl::Options {
        append_consume: true,
        ..Default::default()
    };
    let (t, f) = compile_with(&dev, &shaders::cs::append_consume(), next);
    let p = raw::compute_pipeline(&dev, &f);
    assert_eq!(t.resources.uav_counters, 0b11);
    let src: Vec<u32> = (0..48).collect();
    let u0 = dev.new_buffer_with_bytes(&words(&src)).unwrap();
    let u1 = dev.new_buffer_with_bytes(&words(&[SENTINEL; 64])).unwrap();
    let c0 = dev.new_buffer_with_bytes(&words(&[48])).unwrap();
    let c1 = dev.new_buffer_with_bytes(&words(&[0])).unwrap();
    let base = vmmate_dxbc::msl::UAV_COUNTER_SLOT_BASE as usize;
    let b = Bindings {
        buffers: vec![(0, &u0), (1, &u1), (base, &c0), (base + 1, &c1)],
        bytes: vec![(
            UAV_SIZES_SLOT as usize,
            words(&[192, 256, 0, 0, 0, 0, 0, 0]),
        )],
        ..Default::default()
    };
    run(&dev, &p, &b, [1, 1, 1], &t);
    assert_eq!(read_words(&c0, 1), [48u32.wrapping_sub(64)]);
    assert_eq!(read_words(&c1, 1), [64]);
    let mut got = read_words(&u1, 64);
    got.sort();
    let mut want: Vec<u32> = (1..=48).chain([1; 16]).collect();
    want.sort();
    assert_eq!(got, want);
}

#[test]
fn typed_uav_write_then_read_back_in_the_same_thread() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let (t, p) = kernel(&dev, &shaders::cs::typed_uav());
    let u0 = raw::texture(&dev, ty::T2D, fmt::R32_FLOAT, (4, 4, 1), 1, 1, 0x1 | 0x2);
    u0.upload(0, 0, [0, 0, 0, 4, 4, 1], &floats(&[-1.0; 16]));
    let u1 = dev.new_buffer_with_bytes(&words(&[SENTINEL; 25])).unwrap();
    let typed = t.resources.uavs.iter().find(|u| u.register == 0).unwrap();
    assert_eq!(typed.kind, TextureKind::Texture2D);
    let b = Bindings {
        textures: vec![(typed.slot as usize, u0.obj.0)],
        buffers: vec![(1, &u1)],
        bytes: vec![(UAV_SIZES_SLOT as usize, words(&[0, 100, 0, 0, 0, 0, 0, 0]))],
        ..Default::default()
    };
    run(&dev, &p, &b, [1, 1, 1], &t);
    let tex: Vec<f32> = u0
        .read([0, 0, 4, 4])
        .chunks(4)
        .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    for y in 0..4 {
        for x in 0..4 {
            assert_eq!(tex[y * 4 + x], (x + 10 * y) as f32, "texel {x},{y}");
        }
    }
    let got = read_words(&u1, 25);
    for y in 0..5 {
        for x in 0..5 {
            let v = if x < 4 && y < 4 {
                (x + 10 * y) as f32
            } else {
                0.0
            };
            assert_eq!(f32::from_bits(got[y * 5 + x]), v + 0.5, "thread {x},{y}");
        }
    }
}

/// Block CG1 (docs/designs/msl-codegen.md): each `MslOpt` alone and all together give the
/// same words as the switches off, with buffer ends that cut a 4-word access (88-byte u0,
/// 72-byte t0), so the wide accesses fall back to their per-word code there.
fn msl_kernel(dev: &Device, bytes: &[u8], bits: u8) -> (vmmate_dxbc::msl::Translated, raw::Obj) {
    let opts = vmmate_dxbc::msl::Options {
        msl: vmmate_dxbc::msl::MslOpt(bits),
        ..Default::default()
    };
    let (t, f) = compile_with(dev, bytes, opts);
    let p = raw::compute_pipeline(dev, &f);
    (t, p)
}

const MSL_OPTS: [u8; 7] = [
    0,
    vmmate_dxbc::msl::MslOpt::CB,
    vmmate_dxbc::msl::MslOpt::SRVBUF,
    vmmate_dxbc::msl::MslOpt::WIDE,
    vmmate_dxbc::msl::MslOpt::SPECLOAD,
    vmmate_dxbc::msl::MslOpt::SRVBUF | vmmate_dxbc::msl::MslOpt::SPECLOAD,
    vmmate_dxbc::msl::MslOpt::ALL.0,
];

/// The sizes array with `uavs` (bytes per UAV slot) and each SRV buffer's `srv_bytes` at its slot.
fn sizes_with(t: &vmmate_dxbc::msl::Translated, uavs: &[u32], srv_bytes: u32) -> Vec<u8> {
    let mut s = [0u32; 16];
    s[..uavs.len()].copy_from_slice(uavs);
    for b in &t.resources.srv_buffers {
        s[b.slot as usize] = srv_bytes;
    }
    words(&s)
}

#[test]
fn raw_buffer_edges_match_with_msl_opt() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    for bits in MSL_OPTS {
        let (t, p) = msl_kernel(&dev, &shaders::cs::raw_copy(), bits);
        let src: Vec<u32> = (0..18).collect(); // 72 bytes: thread 4 reads 2 of its 4 words
        let src_buf = dev.new_buffer_with_bytes(&words(&src)).unwrap();
        let srv = raw::texture_buffer(&src_buf, fmt::R32_UINT, 0, 18, 1);
        let dst = dev.new_buffer_with_bytes(&words(&[SENTINEL; 40])).unwrap();
        let info = dev.new_buffer_with_bytes(&words(&[SENTINEL; 4])).unwrap();
        let mut buffers = vec![
            (t.resources.uavs[0].slot as usize, &dst),
            (t.resources.uavs[1].slot as usize, &info),
        ];
        buffers.extend(
            t.resources
                .srv_buffers
                .iter()
                .map(|b| (b.slot as usize, &src_buf)),
        );
        let b = Bindings {
            textures: if t.resources.srv_buffers.is_empty() {
                vec![(0, srv.obj.0)]
            } else {
                vec![]
            },
            buffers,
            // u0 is 88 bytes (22 words): thread 5 writes 2 of its 4 words
            bytes: vec![(UAV_SIZES_SLOT as usize, sizes_with(&t, &[88, 8], 72))],
            ..Default::default()
        };
        run(&dev, &p, &b, [1, 1, 1], &t);
        let got = read_words(&dst, 40);
        for (i, w) in got.iter().enumerate() {
            let want = match i {
                0..18 => i as u32 + 1000,
                18..22 => 1000,
                _ => SENTINEL,
            };
            assert_eq!(*w, want, "MslOpt({bits}): word {i}");
        }
        assert_eq!(
            read_words(&info, 4),
            [72, 88, SENTINEL, SENTINEL],
            "MslOpt({bits})"
        );
    }
}

#[test]
fn structured_and_tgsm_match_with_msl_opt() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    for bits in MSL_OPTS {
        let (t, p) = msl_kernel(&dev, &shaders::cs::structured_copy(), bits);
        let src: Vec<u32> = (0..4)
            .flat_map(|i| [i * 10, i * 10 + 1, i * 10 + 2])
            .collect();
        let src_buf = dev.new_buffer_with_bytes(&words(&src)).unwrap();
        let srv = raw::texture_buffer(&src_buf, fmt::R32_UINT, 0, 12, 1);
        let dst = dev.new_buffer_with_bytes(&words(&[SENTINEL; 16])).unwrap();
        let mut buffers = vec![(t.resources.uavs[0].slot as usize, &dst)];
        buffers.extend(
            t.resources
                .srv_buffers
                .iter()
                .map(|b| (b.slot as usize, &src_buf)),
        );
        let b = Bindings {
            textures: if t.resources.srv_buffers.is_empty() {
                vec![(1, srv.obj.0)]
            } else {
                vec![]
            },
            buffers,
            bytes: vec![(UAV_SIZES_SLOT as usize, sizes_with(&t, &[0, 40], 48))],
            ..Default::default()
        };
        run(&dev, &p, &b, [1, 1, 1], &t);
        let mut want = Vec::new();
        for i in 0..4 {
            want.extend([i * 10 + 1, i * 10 + 2]);
        }
        want.extend([0, 0]);
        want.extend([SENTINEL; 6]);
        assert_eq!(read_words(&dst, 16), want, "MslOpt({bits})");

        let (t, p) = msl_kernel(&dev, &shaders::cs::tgsm_barrier(), bits);
        let dst = dev.new_buffer_with_bytes(&words(&[SENTINEL; 128])).unwrap();
        let b = Bindings {
            buffers: vec![(0, &dst)],
            bytes: vec![(UAV_SIZES_SLOT as usize, words(&[512, 0, 0, 0, 0, 0, 0, 0]))],
            ..Default::default()
        };
        run(&dev, &p, &b, [2, 1, 1], &t);
        let got = read_words(&dst, 128);
        for (i, w) in got.iter().enumerate() {
            assert_eq!(*w, 64 - (i as u32 % 64), "MslOpt({bits}): word {i}");
        }
    }
}

/// A wide store, a word load and an atomic on the same words in one
/// thread give the same words under every `MslOpt` (packed and scalar accesses alias).
#[test]
fn wide_store_word_load_and_atomic_alias_with_msl_opt() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    for bits in MSL_OPTS {
        let (t, p) = msl_kernel(&dev, &shaders::cs::wide_alias(), bits);
        let u0 = dev.new_buffer_with_bytes(&words(&[SENTINEL; 16])).unwrap();
        let u1 = dev.new_buffer_with_bytes(&words(&[SENTINEL; 8])).unwrap();
        let b = Bindings {
            buffers: vec![
                (t.resources.uavs[0].slot as usize, &u0),
                (t.resources.uavs[1].slot as usize, &u1),
            ],
            bytes: vec![(UAV_SIZES_SLOT as usize, sizes_with(&t, &[64, 32], 0))],
            ..Default::default()
        };
        run(&dev, &p, &b, [1, 1, 1], &t);
        let want0: Vec<u32> = (0..4).flat_map(|i| [i, i + 1, 2 * i + 3, i + 3]).collect();
        let want1: Vec<u32> = (0..4).flat_map(|i| [i + 1, i + 2]).collect();
        assert_eq!(read_words(&u0, 16), want0, "MslOpt({bits})");
        assert_eq!(read_words(&u1, 8), want1, "MslOpt({bits})");
    }
}
