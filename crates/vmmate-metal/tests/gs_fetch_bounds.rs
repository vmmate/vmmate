//! Robust input assembly of geometry shader draws (vmmate-dxbc gs.rs, shared with
//! vmmate-dxil): the object function's vertex pulling (`fetch`, `vmm_ldw`) and index
//! reads (`vmm_index`) on the GPU with out-of-range elements, huge element numbers whose
//! byte address wraps in 32 bits, unaligned elements at a buffer's end and indices past
//! the index buffer. Every out-of-range read returns 0; the buffers' bytes after the
//! sizes the draw states are a sentinel pattern, so any read past them shows up.
#![cfg(target_os = "macos")]

#[path = "../../vmmate-dxbc/tests/shaders/mod.rs"]
mod shaders;
mod support;

use support::raw::{self, Bindings};
use support::*;
use vmmate_dxbc::msl::gs::{DRAW_STRUCT, GsDraw, LDW_HELPER, fetch};
use vmmate_metal::{Buffer, Pool};

const GUARD: u8 = 0xab;

fn read_words(b: &Buffer, n: usize) -> Vec<u32> {
    let mut out = vec![0u8; n * 4];
    b.read(0, &mut out).unwrap();
    out.chunks(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect()
}

/// A 4 KiB buffer holding `data` followed by the guard pattern.
fn guarded(dev: &vmmate_metal::Device, data: &[u8]) -> Buffer {
    let mut b = vec![GUARD; 4096];
    b[..data.len()].copy_from_slice(data);
    dev.new_buffer_with_bytes(&b).unwrap()
}

fn kernels() -> String {
    let mut s = String::from("#include <metal_stdlib>\nusing namespace metal;\n");
    s.push_str(DRAW_STRUCT);
    s.push_str(LDW_HELPER);
    s.push_str(
        "kernel void fetch_k(constant VmmGsDraw &vmm_d [[buffer(0)]],
    device const uint *vmm_vb1 [[buffer(1)]], device const uint *vmm_vb2 [[buffer(2)]],
    device const uint *elems [[buffer(3)]], device uint4 *out [[buffer(4)]],
    uint tid [[thread_position_in_grid]]) {
    {
        uint vmm_e = elems[tid];
",
    );
    // ushort3 (6 bytes: unaligned elements), slot 1
    let ty = fetch(14, 1, 0, &mut s).unwrap();
    assert_eq!(ty, "uint4");
    s.push_str(
        "        out[tid * 2u] = vmm_val;\n    }\n    {\n        uint vmm_e = elems[tid];\n",
    );
    // float4 (16 bytes), slot 2
    let ty = fetch(31, 2, 0, &mut s).unwrap();
    assert_eq!(ty, "float4");
    s.push_str(
        "        out[tid * 2u + 1u] = as_type<uint4>(vmm_val);
    }
}

kernel void index_k(constant VmmGsDraw &vmm_d [[buffer(0)]],
    device const uint *vmm_ib [[buffer(1)]], device const uint *seqs [[buffer(3)]],
    device uint *out [[buffer(4)]], uint tid [[thread_position_in_grid]]) {
    out[tid] = vmm_index(vmm_ib, vmm_d, seqs[tid]);
}
",
    );
    s
}

#[test]
fn geometry_draw_vertex_and_index_fetch_stay_inside_their_buffers() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let src = kernels();
    let lib = dev
        .compile(&src)
        .unwrap_or_else(|e| panic!("{e}\n--- msl ---\n{src}"));
    let q = dev.new_queue().unwrap();

    // vertex pulling: slot 1 = 30 bytes of ushort3 (5 elements, the size not a multiple
    // of 4), slot 2 = 20 bytes read as float4 at stride 4 (elements 0, 1 fit)
    let vb1: Vec<u8> = (1..=15u16).flat_map(|v| v.to_le_bytes()).collect();
    let vb2: Vec<u8> = (1..=5u32).flat_map(|v| v.to_le_bytes()).collect();
    let (b1, b2) = (guarded(&dev, &vb1), guarded(&dev, &vb2));
    let mut d = GsDraw::default();
    d.strides[1] = 6;
    d.strides[2] = 4;
    d.vb_bytes[1] = 30;
    d.vb_bytes[2] = 20;
    // 4: the last whole ushort3; 5: past the end; 0x2aaaaaab * 6 and 0x40000000 * 4 wrap
    // to small addresses in 32 bits; u32::MAX: base vertex -1 on index 0
    let elems = [0u32, 1, 4, 5, 2, 0x2aaa_aaab, 0x4000_0000, u32::MAX];
    let eb = dev.new_buffer_with_bytes(&words(&elems)).unwrap();
    let out = dev
        .new_buffer_with_bytes(&words(&[0xdead_beef; 8 * 8]))
        .unwrap();
    let f = lib.function("fetch_k").unwrap();
    let p = raw::compute_pipeline(&dev, &f);
    let b = Bindings {
        buffers: vec![(1, &b1), (2, &b2), (3, &eb), (4, &out)],
        bytes: vec![(0, d.to_bytes().to_vec())],
        ..Default::default()
    };
    raw::dispatch(q.raw(), &p, &b, [1, 1, 1], [elems.len(), 1, 1]);
    let got = read_words(&out, 8 * 8);
    for (t, &e) in elems.iter().enumerate() {
        let us = &got[t * 8..t * 8 + 4];
        let fl = &got[t * 8 + 4..t * 8 + 8];
        let want_us = if e < 5 {
            vec![e * 3 + 1, e * 3 + 2, e * 3 + 3, 1]
        } else {
            vec![0, 0, 0, 1]
        };
        assert_eq!(us, want_us.as_slice(), "ushort3 element {e:#x}");
        let want_fl = if e < 2 {
            vec![e + 1, e + 2, e + 3, e + 4]
        } else {
            vec![0; 4]
        };
        assert_eq!(fl, want_fl.as_slice(), "float4 element {e:#x}");
    }

    // indices: 16-bit [5, 6, 7, 8, 0xffff] (10 bytes) from byte 2; 32-bit [1, 2, 3] from 4
    let ib16: Vec<u8> = [5u16, 6, 7, 8, 0xffff]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    let ib32 = words(&[1, 2, 3]);
    let f = lib.function("index_k").unwrap();
    let p = raw::compute_pipeline(&dev, &f);
    let seqs = [0u32, 1, 2, 3, 4, 0x8000_0000, u32::MAX];
    let sb = dev.new_buffer_with_bytes(&words(&seqs)).unwrap();
    for (ib, size, offset, bytes, want) in [
        (&ib16, 2, 2, 10, [6, 7, 8, 0xffff, 0, 0, 0]),
        (&ib32, 4, 4, 12, [2, 3, 0, 0, 0, 0, 0]),
    ] {
        let ibuf = guarded(&dev, ib);
        let d = GsDraw {
            index_size: size,
            index_offset: offset,
            ib_bytes: bytes,
            ..Default::default()
        };
        let out = dev
            .new_buffer_with_bytes(&words(&[0xdead_beef; 7]))
            .unwrap();
        let b = Bindings {
            buffers: vec![(1, &ibuf), (3, &sb), (4, &out)],
            bytes: vec![(0, d.to_bytes().to_vec())],
            ..Default::default()
        };
        raw::dispatch(q.raw(), &p, &b, [1, 1, 1], [seqs.len(), 1, 1]);
        assert_eq!(read_words(&out, 7), want, "{size}-byte indices");
    }
}
