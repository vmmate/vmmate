//! DXIL compute shaders (crates/vmmate-dxil/tests/hlsl/*.hlsl, compiled by DXC into
//! tests/corpus/feature) translated by vmmate-dxil and run on the GPU, results compared with a
//! CPU model of the HLSL. Bindings follow vmmate-dxil's slot model (docs/designs/dxil.md §5.1).
#![cfg(target_os = "macos")]

#[path = "support/raw.rs"]
mod raw;

use raw::{Bindings, fmt};
use vmmate_metal::{Buffer, Device, Pool};

const UAV_SIZES_SLOT: usize = 30;

fn cso(name: &str) -> Option<Vec<u8>> {
    let p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../vmmate-dxil/tests/corpus/feature")
        .join(format!("{name}.cso"));
    std::fs::read(p).ok()
}

struct Kernel {
    t: vmmate_dxil::Translated,
    p: raw::Obj,
}

fn kernel(dev: &Device, name: &str) -> Option<Kernel> {
    kernel_with(dev, name, &vmmate_dxil::Options::default())
}

fn kernel_with(dev: &Device, name: &str, opts: &vmmate_dxil::Options) -> Option<Kernel> {
    let bytes = cso(name)?;
    let t = vmmate_dxil::translate(&bytes, opts).unwrap_or_else(|e| panic!("{name}: {e}"));
    let f = dev
        .compile(&t.source)
        .and_then(|l| l.function(&t.entry))
        .unwrap_or_else(|e| panic!("{name}: {e}\n--- msl ---\n{}", t.source));
    let p = raw::compute_pipeline(dev, &f);
    Some(Kernel { t, p })
}

fn words(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn read_words(b: &Buffer, n: usize) -> Vec<u32> {
    let mut out = vec![0u8; n * 4];
    b.read(0, &mut out).unwrap();
    out.chunks(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect()
}

fn run(dev: &Device, k: &Kernel, b: &Bindings<'_>, groups: usize) {
    let q = dev.new_queue().unwrap();
    let tg = k.t.threads_per_group.map(|v| v as usize);
    raw::dispatch(q.raw(), &k.p, b, [groups, 1, 1], tg);
}

/// 64 interesting input words.
fn inputs() -> Vec<u32> {
    let mut v = vec![
        0,
        1,
        2,
        3,
        0x8000_0000,
        0xffff_ffff,
        0x7fff_ffff,
        0x1234_5678,
        0xffff,
        0x10000,
    ];
    let mut x = 0x9e37_79b9u32;
    while v.len() < 64 {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        v.push(if v.len() % 3 == 0 { x & 0xfff } else { x });
    }
    v
}

/// The common binding set: In (t0, raw SRV), Out (u0, raw UAV, `out_words`).
fn io(dev: &Device, input: &[u32], out_words: usize, init: u32) -> (raw::Tex, Buffer, Buffer) {
    let inb = dev.new_buffer_with_bytes(&words(input)).unwrap();
    let srv = raw::texture_buffer(&inb, fmt::R32_UINT, 0, input.len(), 1);
    let out = dev
        .new_buffer_with_bytes(&words(&vec![init; out_words]))
        .unwrap();
    (srv, inb, out)
}

fn bindings<'a>(srv: &raw::Tex, out: &'a Buffer, out_bytes: usize) -> Bindings<'a> {
    let mut sizes = vec![0u32; 8];
    sizes[0] = out_bytes as u32;
    Bindings {
        textures: vec![(0, srv.obj.0)],
        buffers: vec![(0, out)],
        bytes: vec![(UAV_SIZES_SLOT, words(&sizes))],
        ..Default::default()
    }
}

#[test]
fn basic_raw_buffers() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = Device::system_default().unwrap();
    let Some(k) = kernel(&dev, "cs_features-basic") else {
        return;
    };
    let input = inputs();
    let (srv, _inb, out) = io(&dev, &input, 64, 0);
    run(&dev, &k, &bindings(&srv, &out, 256), 1);
    let got = read_words(&out, 64);
    for i in 0..64 {
        assert_eq!(
            got[i],
            (i as u32 * 3 + 1).wrapping_add(input[i]),
            "thread {i}"
        );
    }
}

fn collatz(mut n: u32) -> u32 {
    let mut steps = 0;
    while n != 1 && steps < 1000 {
        n = if n & 1 != 0 {
            n.wrapping_mul(3).wrapping_add(1)
        } else {
            n >> 1
        };
        steps += 1;
    }
    steps
}

fn control_model(i: u32) -> u32 {
    if i == 63 {
        return 0xabcd;
    }
    let mut acc = 0u32;
    for a in 0..8u32 {
        if a == i % 5 {
            continue;
        }
        for b in 0..8u32 {
            if b > a {
                break;
            }
            acc += a * b;
        }
        if acc > 200 {
            break;
        }
    }
    match i % 4 {
        0 => acc += 1000,
        1 => acc += 2000,
        2 => {
            acc ^= 0x55;
            acc += 7;
        }
        _ => acc += 7,
    }
    acc + (collatz(i + 1) << 16)
}

#[test]
fn structured_control_flow() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = Device::system_default().unwrap();
    let Some(k) = kernel(&dev, "cs_features-control") else {
        return;
    };
    let (srv, _inb, out) = io(&dev, &inputs(), 64, 0);
    run(&dev, &k, &bindings(&srv, &out, 256), 1);
    let got = read_words(&out, 64);
    for i in 0..64u32 {
        assert_eq!(
            got[i as usize],
            control_model(i),
            "thread {i}\n{}",
            k.t.source
        );
    }
}

#[test]
fn groupshared_reduction_and_atomics() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = Device::system_default().unwrap();
    let Some(k) = kernel(&dev, "cs_features-shared_reduce") else {
        return;
    };
    let (srv, _inb, out) = io(&dev, &inputs(), 8, 0);
    run(&dev, &k, &bindings(&srv, &out, 32), 3);
    let got = read_words(&out, 8);
    let squares: u32 = (0..64u32).map(|i| i * i).sum();
    for g in 0..3u32 {
        assert_eq!(got[g as usize * 2], squares + 64 * g, "group {g} sum");
        assert_eq!(got[g as usize * 2 + 1], 2016, "group {g} total");
    }
}

#[test]
fn buffer_atomics() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = Device::system_default().unwrap();
    let Some(k) = kernel(&dev, "cs_features-atomics") else {
        return;
    };
    let (srv, _inb, out) = io(&dev, &inputs(), 8, 0);
    out.write(8, &0xffff_ffffu32.to_le_bytes()).unwrap();
    run(&dev, &k, &bindings(&srv, &out, 32), 1);
    let got = read_words(&out, 5);
    assert_eq!(got[0], 2016);
    assert_eq!(got[1], (0..64u32).map(|i| i * 7 % 61).max().unwrap());
    assert_eq!(got[2], 5);
    assert_eq!(got[3], 0xffff_ffff);
    assert!(
        (1..=64).contains(&got[4]),
        "cmpxchg chain ended at {}",
        got[4]
    );
}

/// f32 -> f16 bits, round to nearest even (f32tof16).
fn f16_bits(f: f32) -> u32 {
    let b = f.to_bits();
    let sign = (b >> 16) & 0x8000;
    let exp = ((b >> 23) & 0xff) as i32;
    let man = b & 0x7f_ffff;
    if exp == 0xff {
        return sign | 0x7c00 | if man != 0 { 0x200 } else { 0 };
    }
    let e = exp - 127 + 15;
    if e >= 31 {
        return sign | 0x7c00;
    }
    if e <= 0 {
        if e < -10 {
            return sign;
        }
        let m = man | 0x80_0000;
        let shift = (14 - e) as u32;
        let half = 1u32 << (shift - 1);
        let mut r = m >> shift;
        let rem = m & ((1 << shift) - 1);
        if rem > half || (rem == half && r & 1 != 0) {
            r += 1;
        }
        return sign | r;
    }
    let mut r = ((e as u32) << 10) | (man >> 13);
    let rem = man & 0x1fff;
    if rem > 0x1000 || (rem == 0x1000 && r & 1 != 0) {
        r += 1;
    }
    sign | r
}

fn intops_model(x: u32) -> u32 {
    let s = x as i32;
    let fbh = if x == 0 {
        u32::MAX
    } else {
        31 - x.leading_zeros()
    };
    let fbl = if x == 0 { u32::MAX } else { x.trailing_zeros() };
    let mut r = fbh ^ (fbl << 5) ^ (x.count_ones() << 10);
    r = r.wrapping_add(x.reverse_bits() >> 16);
    r ^= (s >> 3) as u32;
    r = r.wrapping_add((x % 7).wrapping_mul(x / 5));
    r = r.wrapping_add(s.wrapping_div(-3) as u32);
    r = r.wrapping_add(f16_bits((x & 0xffff) as f32 / 3.0));
    r = r.wrapping_add((s.max(-100) as u32).wrapping_add(x.min(77)));
    r
}

#[test]
fn integer_and_bit_operations() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = Device::system_default().unwrap();
    let Some(k) = kernel(&dev, "cs_features-intops") else {
        return;
    };
    let input = inputs();
    let (srv, _inb, out) = io(&dev, &input, 64, 0);
    run(&dev, &k, &bindings(&srv, &out, 256), 1);
    let got = read_words(&out, 64);
    for i in 0..64 {
        assert_eq!(got[i], intops_model(input[i]), "x = {:#x}", input[i]);
    }
}

#[test]
fn constant_buffer_arrays() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = Device::system_default().unwrap();
    let Some(k) = kernel(&dev, "cs_features-cbuf") else {
        return;
    };
    let (srv, _inb, out) = io(&dev, &inputs(), 32, 0);
    let mut cb: Vec<u32> = (0..32u32).map(|i| i * 3 + 1).collect();
    cb.push(1000); // Count
    cb.push(2.5f32.to_bits()); // Scale
    cb.extend([0, 0]);
    let mut b = bindings(&srv, &out, 128);
    let slot = k.t.constant_buffers[0].slot as usize;
    assert!(
        k.t.constant_buffers[0].bytes as usize <= cb.len() * 4
            || k.t.constant_buffers[0].bytes == 65536
    );
    let mut padded = words(&cb);
    padded.resize(k.t.constant_buffers[0].bytes as usize, 0);
    // a buffer, not setBytes (limited to 4 KiB): a dynamically indexed cbuffer is 64 KiB
    let cbb = dev.new_buffer_with_bytes(&padded).unwrap();
    b.buffers.push((slot, &cbb));
    run(&dev, &k, &b, 1);
    let got = read_words(&out, 32);
    for i in 0..32usize {
        let row = &cb[(i % 8) * 4..(i % 8) * 4 + 4];
        let want = row[0] + row[1] * 2 + row[2] * 3 + row[3] * 4 + 1000 + 25;
        assert_eq!(got[i], want, "thread {i}");
    }
}

#[test]
fn simd_group_wave_operations() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = Device::system_default().unwrap();
    let Some(k) = kernel(&dev, "cs_features-waves") else {
        return;
    };
    let (srv, _inb, out) = io(&dev, &inputs(), 64 * 8, 0);
    run(&dev, &k, &bindings(&srv, &out, 64 * 32), 1);
    let got = read_words(&out, 64 * 8);
    let w = got[6] as usize; // lane count as the GPU reports it
    assert_eq!(w, 32, "Apple SIMD-groups are 32 wide");
    for t in 0..64usize {
        let base = t / w * w;
        let lanes: Vec<u32> = (base..base + w).map(|x| x as u32).collect();
        let r = &got[t * 8..t * 8 + 8];
        assert_eq!(r[0], (t % w) as u32, "lane of {t}");
        assert_eq!(r[1], lanes.iter().sum::<u32>(), "sum at {t}");
        assert_eq!(r[2], lanes[..t - base].iter().sum::<u32>(), "prefix at {t}");
        assert_eq!(r[3], base as u32 * 10, "first at {t}");
        assert_eq!(
            r[4],
            lanes.iter().map(|x| x ^ 5).max().unwrap(),
            "max at {t}"
        );
        assert_eq!(
            r[5],
            lanes.iter().filter(|x| *x & 3 == 1).count() as u32,
            "ballot at {t}"
        );
        assert_eq!(r[7], u32::from(t == base), "first lane at {t}");
    }
}

/// SM 6.5/6.6 operations behind the D3D12 caps contract's SM 6.6 and WaveOps rows
/// (crates/vmmate-d3d12/src/caps.rs): pack / unpack (trunc, clamp u8, clamp s8, sign / zero
/// extension) and partitioned waves (WaveMatch, WaveMultiPrefixSum, WaveMultiPrefixCountBits).
/// sm66_ops.hlsl CSMain; also covers the all-zero ResBind (`t0`) of an SM 6.6 binding.
#[test]
fn sm66_pack_unpack_and_wave_match() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = Device::system_default().unwrap();
    let Some(k) = kernel(&dev, "sm66_ops-CSMain") else {
        return;
    };
    let input = inputs();
    let (srv, _inb, out) = io(&dev, &input, 64 * 8, 0);
    run(&dev, &k, &bindings(&srv, &out, 64 * 32), 1);
    let got = read_words(&out, 64 * 8);
    let pack = |f: &dyn Fn(i32) -> u32, s: [i32; 4]| {
        (0..4).fold(0u32, |a, i| a | ((f(s[i]) & 0xFF) << (8 * i)))
    };
    for t in 0..64usize {
        let v = input[t];
        let s = [
            (v & 0xFF) as i32 - 128,
            ((v >> 8) & 0x3FF) as i32 - 512,
            (v >> 20) as i32 - 2048,
            t as i32 - 32,
        ];
        let r = &got[t * 8..t * 8 + 8];
        assert_eq!(r[0], pack(&|x| x as u32, s), "pack_u8 at {t} {s:?}");
        assert_eq!(
            r[1],
            pack(&|x| x.clamp(0, 255) as u32, s),
            "pack_clamp_u8 at {t} {s:?}"
        );
        assert_eq!(
            r[2],
            pack(&|x| x.clamp(-128, 127) as u32, s),
            "pack_clamp_s8 at {t} {s:?}"
        );
        let us: i32 = (0..4).map(|i| i32::from((v >> (8 * i)) as u8 as i8)).sum();
        assert_eq!(r[3], us as u32, "unpack_s8s32 at {t} {v:#x}");
        assert_eq!(r[4], (v >> 24) * 1000 + (v & 0xFF), "unpack_u8u32 at {t}");
        let (base, lane) = (t / 32 * 32, t % 32);
        let same = |l: usize| (base + l) % 3 == t % 3;
        let m = (0..32).filter(|&l| same(l)).fold(0u32, |a, l| a | (1 << l));
        assert_eq!(r[5], m, "WaveMatch at {t}");
        let pre: usize = (0..lane).filter(|&l| same(l)).map(|l| base + l).sum();
        assert_eq!(r[6], pre as u32, "WaveMultiPrefixSum at {t}");
        let cnt = (0..lane)
            .filter(|&l| same(l) && (base + l) & 1 == 0)
            .count();
        assert_eq!(r[7], cnt as u32, "WaveMultiPrefixCountBits at {t}");
    }
}

/// SM 6.6 64-bit atomics (docs/designs/b3-dx12-ue5.md §11): ulong max / min on a
/// `RWTexture2D<uint64_t>` (RG32Uint with ShaderAtomic usage), a structured and a raw buffer,
/// plus a 64-bit texel store and load through the DXIL (lo, hi) pair. atomic64.hlsl CSMain.
/// Needs Apple9, or Apple8 + Mac2 (M1 has no ulong atomics: skipped there).
#[test]
fn atomic64_min_max() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = Device::system_default().unwrap();
    let c = dev.gpu_caps();
    if !(c.apple_family >= 9 || (c.apple_family >= 8 && dev.supports_family(2002))) {
        eprintln!("skipped: no ulong atomics on this GPU");
        return;
    }
    let Some(k) = kernel(&dev, "atomic64-CSMain") else {
        return;
    };
    let vis = raw::texture(&dev, raw::ty::T2D, fmt::RG32_UINT, (4, 1, 1), 1, 1, 0x23);
    let mut init = Vec::new();
    for v in [u64::MAX, 0, 0, 0] {
        init.extend_from_slice(&v.to_le_bytes());
    }
    vis.upload(0, 0, [0, 0, 0, 4, 1, 1], &init);
    let pair = |a: u64, b: u64| [a.to_le_bytes(), b.to_le_bytes()].concat();
    let st = dev.new_buffer_with_bytes(&pair(0, u64::MAX)).unwrap();
    let rawb = dev.new_buffer_with_bytes(&pair(0, u64::MAX)).unwrap();
    let out = dev.new_buffer_with_bytes(&[0u8; 16]).unwrap();
    let mut sizes = vec![0u32; 8];
    sizes[1] = 16;
    sizes[2] = 16;
    sizes[3] = 16;
    let b = Bindings {
        textures: vec![(112, vis.obj.0)],
        buffers: vec![(1, &st), (2, &rawb), (3, &out)],
        bytes: vec![(UAV_SIZES_SLOT, words(&sizes))],
        ..Default::default()
    };
    run(&dev, &k, &b, 1);
    let v = |t: u64| (t << 40) | 0x1_2345_6789;
    let tex: Vec<u64> = vis
        .read([0, 0, 4, 1])
        .chunks(8)
        .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
        .collect();
    assert_eq!(tex[1], v(63), "texture InterlockedMax");
    assert_eq!(tex[0], v(0), "texture InterlockedMin");
    assert_eq!(tex[2], v(5) + 1, "64-bit texel store");
    let r64 = |b: &Buffer| {
        let w = read_words(b, 4);
        [
            u64::from(w[0]) | (u64::from(w[1]) << 32),
            u64::from(w[2]) | (u64::from(w[3]) << 32),
        ]
    };
    assert_eq!(r64(&st), [v(63), v(0)], "structured InterlockedMax / Min");
    assert_eq!(r64(&rawb), [v(63), v(0)], "raw InterlockedMax64 / Min64");
    let o = read_words(&out, 2);
    assert_eq!(
        u64::from(o[0]) | (u64::from(o[1]) << 32),
        v(5) + 1,
        "64-bit texel load (lo, hi)"
    );
}

#[test]
fn sixty_four_bit_integers() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = Device::system_default().unwrap();
    let Some(k) = kernel(&dev, "cs_types-types64") else {
        return;
    };
    let input: Vec<u32> = inputs()
        .iter()
        .chain(inputs().iter().rev())
        .copied()
        .collect();
    let (srv, _inb, out) = io(&dev, &input, 128, 0);
    run(&dev, &k, &bindings(&srv, &out, 512), 1);
    let got = read_words(&out, 128);
    for i in 0..64usize {
        let a = u64::from(input[2 * i]) | (u64::from(input[2 * i + 1]) << 32);
        let s = a as i64;
        let mut r = a.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        r ^= r >> 29;
        r = r.wrapping_add((s >> 7) as u64);
        r = r.wrapping_add(a / 3);
        let g = u64::from(got[2 * i]) | (u64::from(got[2 * i + 1]) << 32);
        assert_eq!(g, r, "thread {i} a = {a:#x}");
    }
}

/// Addresses past 4 GiB (32-bit wrap) must stay out of range: loads read 0, stores and atomics
/// are dropped, atomics return 0 (security review of 765d4e5a, finding 1).
#[test]
fn hostile_addresses_stay_out_of_range() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = Device::system_default().unwrap();
    let Some(k) = kernel(&dev, "cs_features-hostile") else {
        return;
    };
    const S: u32 = 0x5e5e_5e5e;
    let input = [0xFFFF_FFFDu32, 0xFFFF_FFFC, 0x1000_0000, 0];
    let inb = dev.new_buffer_with_bytes(&words(&input)).unwrap();
    let srv = raw::texture_buffer(&inb, fmt::R32_UINT, 0, input.len(), 1);
    let sin_words: Vec<u32> = (0..16).map(|x| 0x100 + x).collect();
    let sinb = dev.new_buffer_with_bytes(&words(&sin_words)).unwrap();
    let sin = raw::texture_buffer(&sinb, fmt::R32_UINT, 0, 16, 1);
    let out = dev.new_buffer_with_bytes(&words(&[S; 8])).unwrap();
    let sout = dev.new_buffer_with_bytes(&words(&[S; 16])).unwrap();
    let mut sizes = vec![0u32; 8];
    sizes[0] = 32;
    sizes[1] = 64;
    let b = Bindings {
        textures: vec![(0, srv.obj.0), (1, sin.obj.0)],
        buffers: vec![(0, &out), (1, &sout)],
        bytes: vec![(UAV_SIZES_SLOT, words(&sizes))],
        ..Default::default()
    };
    run(&dev, &k, &b, 1);
    let got = read_words(&out, 8);
    assert_eq!(got, vec![S, S, 0, 0, 0, S, S, S], "{}", k.t.source);
    assert_eq!(
        read_words(&sout, 16),
        vec![S; 16],
        "a structured store wrapped into range"
    );
}

/// Device-scope fences with a sequentially consistent order (the translators' device memory
/// barriers) compile: `compile` asks for MSL 3.2 for them (the default language version of
/// Wine's modules is older and lacks `memory_order_seq_cst`; Godot, 2026-10-29).
#[test]
fn seq_cst_device_fences_compile() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = Device::system_default().unwrap();
    let src = "#include <metal_stdlib>\nusing namespace metal;\n\
        kernel void k(device uint *o [[buffer(0)]], uint i [[thread_position_in_grid]]) {\n\
        o[i] = i;\n\
        atomic_thread_fence(mem_flags::mem_device | mem_flags::mem_texture, memory_order_seq_cst, thread_scope_device);\n\
        o[i] += 1;\n}\n";
    dev.compile(src).expect("seq_cst fence");
}

/// The buffer slot vmmate-dxil gave SRV t`reg` (`Options::srv_buffers`).
fn srv_buffer_slot(t: &vmmate_dxil::Translated, reg: u32) -> usize {
    t.resources
        .iter()
        .find(|r| r.class == vmmate_dxil::meta::ResClass::Srv && r.register == reg && r.buffer)
        .unwrap_or_else(|| panic!("t{reg} is not a buffer:\n{}", t.source))
        .slot as usize
}

fn srv_buffers() -> vmmate_dxil::Options {
    vmmate_dxil::Options {
        srv_buffers: true,
        ..Default::default()
    }
}

/// srv_buffers with and without MslOpt::SPECLOAD (branch-free reads give the same results).
fn srv_buffer_options() -> [vmmate_dxil::Options; 2] {
    [
        srv_buffers(),
        vmmate_dxil::Options {
            msl: vmmate_dxil::msl::MslOpt(vmmate_dxil::msl::MslOpt::SPECLOAD),
            ..srv_buffers()
        },
    ]
}

/// Raw SRVs read through buffers (d3d12-perf3): reads past the bound size (the sizes table
/// entry, not the Metal buffer's length) return 0, and an SRV with nothing bound (size 0)
/// reads 0, as D3D defines.
#[test]
fn srv_buffer_reads_past_the_view_return_zero() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = Device::system_default().unwrap();
    for opts in srv_buffer_options() {
        let Some(k) = kernel_with(&dev, "cs_features-basic", &opts) else {
            return;
        };
        assert!(k.t.source.contains("device const uint *"), "{}", k.t.source);
        let slot = srv_buffer_slot(&k.t, 0);
        assert!(slot < 16 && slot != 0, "t0 at buffer({slot}) beside u0");
        let input = inputs();
        // the Metal buffer holds 56 words; the view (its size) only the first 16 of them
        let inb = dev.new_buffer_with_bytes(&words(&input[8..])).unwrap();
        for bytes in [64u32, 0] {
            let out = dev.new_buffer_with_bytes(&words(&[0; 64])).unwrap();
            let mut sizes = vec![0u32; 16];
            sizes[0] = 256;
            sizes[slot] = bytes;
            let b = Bindings {
                buffers: vec![(0, &out), (slot, &inb)],
                bytes: vec![(UAV_SIZES_SLOT, words(&sizes))],
                ..Default::default()
            };
            run(&dev, &k, &b, 1);
            let got = read_words(&out, 64);
            for i in 0..64usize {
                let v = if (i as u32) < bytes / 4 {
                    input[8 + i]
                } else {
                    0
                };
                assert_eq!(
                    got[i],
                    (i as u32 * 3 + 1).wrapping_add(v),
                    "size {bytes}, thread {i}"
                );
            }
        }
    }
}

/// The hostile shader with its SRVs as buffers: a structured index whose byte address wraps
/// to 0 in 32 bits still reads 0 (64-bit address check against the view size).
#[test]
fn srv_buffer_hostile_structured_index_reads_zero() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = Device::system_default().unwrap();
    for opts in srv_buffer_options() {
        let Some(k) = kernel_with(&dev, "cs_features-hostile", &opts) else {
            return;
        };
        let (t0, t1) = (srv_buffer_slot(&k.t, 0), srv_buffer_slot(&k.t, 1));
        const S: u32 = 0x5e5e_5e5e;
        let input = [0xFFFF_FFFDu32, 0xFFFF_FFFC, 0x1000_0000, 0];
        let inb = dev.new_buffer_with_bytes(&words(&input)).unwrap();
        let sin_words: Vec<u32> = (0..16).map(|x| 0x100 + x).collect();
        let sinb = dev.new_buffer_with_bytes(&words(&sin_words)).unwrap();
        let out = dev.new_buffer_with_bytes(&words(&[S; 8])).unwrap();
        let sout = dev.new_buffer_with_bytes(&words(&[S; 16])).unwrap();
        let mut sizes = vec![0u32; 16];
        sizes[0] = 32;
        sizes[1] = 64;
        sizes[t0] = 16;
        sizes[t1] = 64;
        let b = Bindings {
            buffers: vec![(0, &out), (1, &sout), (t0, &inb), (t1, &sinb)],
            bytes: vec![(UAV_SIZES_SLOT, words(&sizes))],
            ..Default::default()
        };
        run(&dev, &k, &b, 1);
        let got = read_words(&out, 8);
        assert_eq!(got, vec![S, S, 0, 0, 0, S, S, S], "{}", k.t.source);
    }
}

/// A float4 structured SRV read through a buffer (one check for the whole element, then
/// per-word checks only at the view's end): elements inside the view read exactly, elements
/// past it read 0.
#[test]
fn srv_buffer_structured_float4_reads() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = Device::system_default().unwrap();
    for opts in srv_buffer_options() {
        let Some(k) = kernel_with(&dev, "cs_features-structured", &opts) else {
            return;
        };
        let t1 = srv_buffer_slot(&k.t, 1);
        let sin: Vec<f32> = (0..32 * 4).map(|i| i as f32 * 0.5 - 7.0).collect();
        let sinb = dev
            .new_buffer_with_bytes(&words(&sin.iter().map(|f| f.to_bits()).collect::<Vec<_>>()))
            .unwrap();
        let sout = dev.new_buffer_with_bytes(&words(&[0; 32 * 4])).unwrap();
        let mut cb = vec![0u32; 32];
        cb.push(0); // Count
        cb.push(2.0f32.to_bits()); // Scale
        let cbk = &k.t.constant_buffers[0];
        let mut padded = words(&cb);
        padded.resize((cbk.bytes as usize).max(padded.len()), 0);
        let cbb = dev.new_buffer_with_bytes(&padded).unwrap();
        let mut sizes = vec![0u32; 16];
        sizes[1] = 512;
        // the view: 20 of the buffer's 32 elements, plus 8 bytes of a 21st (a partial element)
        sizes[t1] = 20 * 16 + 8;
        let b = Bindings {
            buffers: vec![(1, &sout), (t1, &sinb), (cbk.slot as usize, &cbb)],
            bytes: vec![(UAV_SIZES_SLOT, words(&sizes))],
            ..Default::default()
        };
        run(&dev, &k, &b, 1);
        let got: Vec<f32> = read_words(&sout, 32 * 4)
            .into_iter()
            .map(f32::from_bits)
            .collect();
        for i in 0..32usize {
            let add = [i as f32, 1.0, -2.0, 0.5];
            for c in 0..4 {
                let inside = i < 20 || (i == 20 && c < 2);
                let v = if inside { sin[i * 4 + c] } else { 0.0 };
                assert_eq!(
                    got[i * 4 + c],
                    v * 2.0 + add[c],
                    "element {i}.{c}\n{}",
                    k.t.source
                );
            }
        }
    }
}
