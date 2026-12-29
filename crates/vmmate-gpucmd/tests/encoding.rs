//! Encoding round-trips for every command, plus the decoder against malformed input.
mod common;

use common::{Rng, all_any, all_commands, all_ext};
use vmmate_gpucmd::cmd::{RECORD_HEADER, op, swizzle};
use vmmate_gpucmd::{
    Any, Cmd, DecodeError, Ext, List, decode_any_record, decode_record, encode_record,
};

#[test]
fn every_opcode_round_trips() {
    let cmds = all_commands();
    let mut seen = std::collections::BTreeSet::new();
    for c in &cmds {
        let rec = encode_record(c);
        assert_eq!(rec.len(), RECORD_HEADER + c.payload_len());
        let back = decode_record(&rec).unwrap_or_else(|e| panic!("{c:?}: {e:?}"));
        assert_eq!(&back, c);
        // Re-encoding the decoded (wire-view) command gives identical bytes.
        assert_eq!(encode_record(&back), rec);
        seen.insert(c.opcode());
    }
    assert_eq!(seen.len(), 29, "a command has no round-trip sample");
}

/// Protocol 1.23 blend extensions (A8-as-R8 targets) ride in RtBlend's existing bytes: the
/// record keeps its size and both values round-trip.
#[test]
fn blend_ext_values_round_trip_in_create_blend_state() {
    use vmmate_gpucmd::cmd::{BlendDesc, RtBlend, blend_ext};
    let plain = Cmd::CreateBlendState {
        id: 7,
        desc: BlendDesc::default(),
    };
    let mut desc = BlendDesc {
        independent_blend: true,
        ..Default::default()
    };
    desc.targets[1] = RtBlend {
        enable: true,
        src: 5,
        dst: blend_ext::INV_BLEND_FACTOR_ALPHA,
        op: 1,
        src_alpha: blend_ext::BLEND_FACTOR_ALPHA,
        dst_alpha: 6,
        op_alpha: 1,
        write_mask: 1 | blend_ext::ALPHA_TO_RED,
    };
    let ext = Cmd::CreateBlendState { id: 7, desc };
    let rec = encode_record(&ext);
    assert_eq!(rec.len(), encode_record(&plain).len());
    assert_eq!(decode_record(&rec).unwrap(), ext);
}

#[test]
fn compact_sizes() {
    let draw = Cmd::Draw {
        vertex_count: 3,
        instance_count: 1,
        start_vertex: 0,
        start_instance: 0,
    };
    assert_eq!(encode_record(&draw).len(), 24);
    assert_eq!(encode_record(&Cmd::EndPass).len(), 8);
}

#[test]
fn truncation_and_trailing_bytes_are_errors() {
    for c in all_commands() {
        let rec = encode_record(&c);
        let (hdr, payload) = rec.split_at(RECORD_HEADER);
        let opcode = u16::from_le_bytes([hdr[4], hdr[5]]);
        for cut in 0..payload.len() {
            let e = Cmd::decode(opcode, 0, &payload[..cut]).expect_err("truncated payload decoded");
            assert!(
                matches!(
                    e,
                    DecodeError::Truncated { .. }
                        | DecodeError::TrailingBytes { .. }
                        | DecodeError::BadValue { .. }
                ),
                "{e:?}"
            );
        }
        let mut longer = payload.to_vec();
        longer.push(0);
        assert_eq!(
            Cmd::decode(opcode, 0, &longer),
            Err(DecodeError::TrailingBytes { opcode })
        );
    }
}

#[test]
fn specific_rejections() {
    assert_eq!(
        Cmd::decode(0x7777, 0, &[]),
        Err(DecodeError::UnknownOpcode(0x7777))
    );
    assert_eq!(
        Cmd::decode(op::END_PASS, 1, &[]),
        Err(DecodeError::BadFlags {
            opcode: op::END_PASS,
            flags: 1
        })
    );
    // Shader stage 8 does not exist (6 and 7 are the mesh stages, MINOR_MESH).
    let p = [10u32.to_le_bytes(), 8u32.to_le_bytes(), 0u32.to_le_bytes()].concat();
    assert!(matches!(
        Cmd::decode(op::CREATE_SHADER, 0, &p),
        Err(DecodeError::BadValue {
            field: "shader stage",
            ..
        })
    ));
    // Data kind 3 does not exist.
    let p = [1u32.to_le_bytes(), 0u32.to_le_bytes(), 3u32.to_le_bytes()].concat();
    assert!(matches!(
        Cmd::decode(op::CREATE_SHADER, 0, &p),
        Err(DecodeError::BadValue {
            field: "data kind",
            ..
        })
    ));
    // Inline length larger than the payload.
    let p = [
        1u32.to_le_bytes(),
        0u32.to_le_bytes(),
        1u32.to_le_bytes(),
        u32::MAX.to_le_bytes(),
    ]
    .concat();
    assert!(matches!(
        Cmd::decode(op::CREATE_SHADER, 0, &p),
        Err(DecodeError::Truncated { .. })
    ));
    // Huge counts are rejected before any iteration.
    let p = [0u32.to_le_bytes(), u32::MAX.to_le_bytes()].concat();
    assert!(matches!(
        Cmd::decode(op::SET_VERTEX_BUFFERS, 0, &p),
        Err(DecodeError::TooMany {
            count: u32::MAX,
            ..
        })
    ));
    // Slot ranges past the D3D11 limit (start 15 + 2 buffers > 16).
    let vb = [1u32, 4, 0].map(u32::to_le_bytes).concat();
    let p = [
        15u32.to_le_bytes().to_vec(),
        2u32.to_le_bytes().to_vec(),
        vb.clone(),
        vb,
    ]
    .concat();
    assert!(matches!(
        Cmd::decode(op::SET_VERTEX_BUFFERS, 0, &p),
        Err(DecodeError::BadValue {
            field: "slot range",
            ..
        })
    ));
    // Start slot near u32::MAX must not overflow.
    let p = [u32::MAX.to_le_bytes(), 0u32.to_le_bytes()].concat();
    assert!(Cmd::decode(op::SET_VERTEX_BUFFERS, 0, &p).is_err());
    // Bool fields accept only 0/1.
    let mut rec = encode_record(&all_commands()[10]); // CreateRasterizerState
    rec[RECORD_HEADER + 12] = 2; // front_ccw
    assert!(matches!(
        decode_record(&rec),
        Err(DecodeError::BadValue {
            field: "front_ccw",
            ..
        })
    ));
    // Record length must match.
    let mut rec = encode_record(&Cmd::EndPass);
    rec[0] = 9;
    assert!(decode_record(&rec).is_err());
    assert!(decode_record(&rec[..5]).is_err());
}

#[test]
fn data_resolve_bounds() {
    use vmmate_gpucmd::Data;
    let heap = [1u8, 2, 3, 4];
    assert_eq!(
        Data::Heap { offset: 1, len: 2 }.resolve(&heap),
        Some(&heap[1..3])
    );
    assert_eq!(
        Data::Heap { offset: 4, len: 0 }.resolve(&heap),
        Some(&heap[4..])
    );
    assert_eq!(Data::Heap { offset: 3, len: 2 }.resolve(&heap), None);
    assert_eq!(
        Data::Heap {
            offset: u64::MAX,
            len: 2
        }
        .resolve(&heap),
        None
    );
    assert_eq!(
        Data::Heap {
            offset: 1,
            len: u64::MAX
        }
        .resolve(&heap),
        None
    );
    assert_eq!(Data::None.resolve(&heap), Some(&[][..]));
}

/// Fuzz-style: random bytes, and valid records with random byte mutations, for every
/// opcode. Must never panic (the dev profile aborts on panic, failing the test binary);
/// whatever decodes must re-encode to a record that decodes back to the same bytes.
#[test]
fn fuzz_decoder() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let samples: Vec<Vec<u8>> = all_commands().iter().map(encode_record).collect();
    let (mut ok, mut err) = (0u32, 0u32);
    let mut check = |rec: &[u8]| match decode_record(rec) {
        Ok(c) => {
            ok += 1;
            // Bytes, not values: NaN payloads are legal and NaN != NaN.
            let again = encode_record(&c);
            assert_eq!(decode_record(&again).map(|d| encode_record(&d)), Ok(again));
        }
        Err(_) => err += 1,
    };
    for _ in 0..200_000 {
        let mut buf = if rng.below(4) == 0 {
            let mut b = vec![0u8; rng.below(300) as usize];
            rng.fill(&mut b);
            if b.len() >= 8 {
                // Plausible header: right length, an opcode near the real ones.
                let n = b.len() as u32;
                b[..4].copy_from_slice(&n.to_le_bytes());
                b[4] = rng.below(0x70) as u8;
                b[5] = 0;
                b[6] = 0;
                b[7] = 0;
            }
            b
        } else {
            samples[rng.below(samples.len() as u64) as usize].clone()
        };
        for _ in 0..=rng.below(4) {
            if buf.len() > RECORD_HEADER {
                let i = RECORD_HEADER + rng.below((buf.len() - RECORD_HEADER) as u64) as usize;
                buf[i] = rng.next() as u8;
            }
        }
        check(&buf);
        // Also feed as an unchecked payload under every opcode.
        let opcode = rng.below(0x70) as u16;
        let _ = Cmd::decode(opcode, 0, buf.get(RECORD_HEADER..).unwrap_or_default());
    }
    println!("fuzz_decoder: {ok} decoded, {err} rejected");
    assert!(ok > 1000 && err > 1000);
}

// ---------------------------------------------------------------- protocol 1.1 (Ext)

#[test]
fn every_ext_opcode_round_trips() {
    let mut seen = std::collections::BTreeSet::new();
    for c in all_ext() {
        assert!(Ext::is_ext(c.opcode()));
        let rec = encode_record(&c);
        assert_eq!(rec.len(), RECORD_HEADER + c.payload_len());
        let back = decode_any_record(&rec).unwrap_or_else(|e| panic!("{c:?}: {e:?}"));
        assert_eq!(back, Any::Ext(c));
        assert_eq!(encode_record(&back), rec);
        // A 1.0 decoder sees an unknown opcode (and skips the record), as before 1.1.
        assert_eq!(
            decode_record(&rec),
            Err(DecodeError::UnknownOpcode(c.opcode()))
        );
        seen.insert(c.opcode());
    }
    assert_eq!(seen.len(), 41, "an ext command has no round-trip sample");
    // Core commands decode identically through `Any`.
    for c in all_commands() {
        let rec = encode_record(&c);
        assert_eq!(decode_any_record(&rec), Ok(Any::Core(c)));
        assert!(!Ext::is_ext(c.opcode()));
        assert_eq!(encode_record(&Any::Core(c)), rec);
    }
}

#[test]
fn ext_wire_layout() {
    // Fixed sizes the executor can rely on (header 8 + payload).
    let copy = encode_record(&Ext::CopyResource { dst: 1, src: 2 });
    assert_eq!(copy.len(), 16);
    assert_eq!(&copy[4..6], &op::COPY_RESOURCE.to_le_bytes());
    assert_eq!(&copy[8..16], &[1, 0, 0, 0, 2, 0, 0, 0]);
    assert_eq!(encode_record(&Ext::GenerateMips { view: 9 }).len(), 12);
    // Indirect draws (1.24): buffer, offset; 16 bytes a call on the ring.
    let d = encode_record(&Ext::DrawIndexedIndirect {
        buffer: 7,
        offset: 20,
    });
    assert_eq!(d.len(), 16);
    assert_eq!(&d[4..6], &op::DRAW_INDEXED_INDIRECT.to_le_bytes());
    assert_eq!(&d[8..16], &[7, 0, 0, 0, 20, 0, 0, 0]);
    // ExecuteIndirect's gate (1.33): buffer, offset, index, work; 24 bytes on the ring.
    let g = encode_record(&Ext::IndirectCount {
        buffer: 7,
        offset: 4,
        index: 2,
        work: 9,
    });
    assert_eq!(g.len(), 24);
    assert_eq!(&g[4..6], &op::INDIRECT_COUNT.to_le_bytes());
    assert_eq!(&g[8..24], &[7, 0, 0, 0, 4, 0, 0, 0, 2, 0, 0, 0, 9, 0, 0, 0]);
    // Readback without a box: resource, sub, has_box 0, offset, len, row, depth.
    let rb = Ext::Readback {
        resource: 3,
        subresource: 1,
        src_box: None,
        offset: 0x100,
        len: 64,
        row_pitch: 16,
        depth_pitch: 64,
    };
    assert_eq!(encode_record(&rb).len(), 8 + 4 + 4 + 1 + 8 + 8 + 4 + 4);
    // 1.2 PresentRegion: left, top, right, bottom; empty regions are rejected.
    let region = Ext::PresentRegion {
        left: 1,
        top: 2,
        right: 3,
        bottom: 4,
    };
    let rec = encode_record(&region);
    assert_eq!(&rec[4..6], &op::PRESENT_REGION.to_le_bytes());
    assert_eq!(&rec[8..], &[1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 4, 0, 0, 0]);
    for (l, t, r, b) in [(3, 2, 3, 4), (1, 4, 3, 4), (5, 2, 3, 4)] {
        let mut bad = rec.clone();
        for (i, v) in [l, t, r, b].into_iter().enumerate() {
            bad[8 + i * 4..12 + i * 4].copy_from_slice(&u32::to_le_bytes(v));
        }
        assert!(matches!(
            decode_any_record(&bad),
            Err(DecodeError::BadValue { .. })
        ));
    }
}

#[test]
fn ext_truncation_and_trailing_bytes_are_errors() {
    for c in all_ext() {
        let rec = encode_record(&c);
        let (hdr, payload) = rec.split_at(RECORD_HEADER);
        let opcode = u16::from_le_bytes([hdr[4], hdr[5]]);
        for cut in 0..payload.len() {
            let e = Any::decode(opcode, 0, &payload[..cut]).expect_err("truncated payload decoded");
            assert!(
                matches!(
                    e,
                    DecodeError::Truncated { .. }
                        | DecodeError::TrailingBytes { .. }
                        | DecodeError::BadValue { .. }
                ),
                "{e:?}"
            );
        }
        let mut longer = payload.to_vec();
        longer.push(0);
        assert_eq!(
            Any::decode(opcode, 0, &longer),
            Err(DecodeError::TrailingBytes { opcode })
        );
        assert_eq!(
            Any::decode(opcode, 4, payload),
            Err(DecodeError::BadFlags { opcode, flags: 4 })
        );
    }
}

#[test]
fn ext_specific_rejections() {
    let rb = |offset: u64, len: u64| {
        encode_record(&Ext::Readback {
            resource: 1,
            subresource: 0,
            src_box: None,
            offset,
            len,
            row_pitch: 4,
            depth_pitch: 4,
        })
    };
    for rec in [rb(0, 0), rb(u64::MAX, 1), rb(u64::MAX - 3, 8)] {
        assert!(matches!(
            decode_any_record(&rec),
            Err(DecodeError::BadValue {
                field: "readback range",
                ..
            })
        ));
    }
    assert!(decode_any_record(&rb(u64::MAX - 8, 8)).is_ok());
    // The has-box flag accepts only 0/1.
    let mut rec = encode_record(&Ext::CopySubresourceRegion {
        dst: 1,
        dst_subresource: 0,
        dst_x: 0,
        dst_y: 0,
        dst_z: 0,
        src: 2,
        src_subresource: 0,
        src_box: None,
    });
    rec[RECORD_HEADER + 28] = 2;
    assert!(matches!(
        decode_any_record(&rec),
        Err(DecodeError::BadValue {
            field: "has box",
            ..
        })
    ));
    // Data kinds are validated in the texture creations too.
    let mut rec = encode_record(&all_ext()[1]); // CreateTexture1D, Data::None
    let n = rec.len();
    rec[n - 4] = 9;
    assert!(matches!(
        decode_any_record(&rec),
        Err(DecodeError::BadValue {
            field: "data kind",
            ..
        })
    ));
    assert_eq!(
        Any::decode(0x7777, 0, &[]),
        Err(DecodeError::UnknownOpcode(0x7777))
    );
    assert_eq!(
        Ext::decode(op::DRAW, 0, &[0; 16]),
        Err(DecodeError::UnknownOpcode(op::DRAW))
    );
}

/// Fuzz-style, like `fuzz_decoder`, over every 1.0 and 1.1 command through `Any`.
#[test]
fn fuzz_any_decoder() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let samples: Vec<Vec<u8>> = all_any().iter().map(encode_record).collect();
    let (mut ok, mut err) = (0u32, 0u32);
    for _ in 0..200_000 {
        let mut buf = samples[rng.below(samples.len() as u64) as usize].clone();
        for _ in 0..=rng.below(4) {
            if buf.len() > RECORD_HEADER {
                let i = RECORD_HEADER + rng.below((buf.len() - RECORD_HEADER) as u64) as usize;
                buf[i] = rng.next() as u8;
            }
        }
        if rng.below(8) == 0 && buf.len() > RECORD_HEADER {
            buf.truncate(RECORD_HEADER + rng.below((buf.len() - RECORD_HEADER) as u64) as usize);
            let n = buf.len() as u32;
            buf[..4].copy_from_slice(&n.to_le_bytes());
        }
        match decode_any_record(&buf) {
            Ok(c) => {
                ok += 1;
                let again = encode_record(&c);
                assert_eq!(
                    decode_any_record(&again).map(|d| encode_record(&d)),
                    Ok(again)
                );
            }
            Err(_) => err += 1,
        }
        // The same bytes as an unchecked payload under ext and random opcodes.
        let payload = buf.get(RECORD_HEADER..).unwrap_or_default();
        let _ = Any::decode(0x50 + rng.below(8) as u16, 0, payload);
        let _ = Any::decode(rng.below(0x70) as u16, 0, payload);
    }
    println!("fuzz_any_decoder: {ok} decoded, {err} rejected");
    assert!(ok > 1000 && err > 1000);
}

/// Protocol 1.3 (compute, UAVs): layouts and the decoder's own limits. A pre-1.3
/// consumer sees each of these opcodes as unknown (reported and skipped, like any new
/// opcode).
/// 1.4 `BufferMemory`: layout, page-aligned non-empty regions only, unknown to a core
/// decoder.
#[test]
fn buffer_memory_layout_and_rejections() {
    let c = Ext::BufferMemory {
        buffer: 7,
        addr: 0x1_0000_4000,
        len: 0x4000,
    };
    let rec = encode_record(&c);
    assert_eq!(rec.len(), 8 + 20);
    assert_eq!(&rec[4..6], &op::BUFFER_MEMORY.to_le_bytes());
    assert_eq!(decode_any_record(&rec), Ok(vmmate_gpucmd::Any::Ext(c)));
    assert_eq!(
        decode_record(&rec),
        Err(DecodeError::UnknownOpcode(op::BUFFER_MEMORY))
    );
    for (addr, len) in [
        (0, 0x4000),
        (0x4000, 0),
        (0x4001, 0x4000),
        (0x4000, 0x4100),
        (u64::MAX - 0x3fff, 0x8000),
    ] {
        let rec = encode_record(&Ext::BufferMemory {
            buffer: 7,
            addr,
            len,
        });
        let e = decode_any_record(&rec);
        assert!(
            matches!(e, Err(DecodeError::BadValue { .. })),
            "{addr:#x}+{len:#x}: {e:?}"
        );
    }
}

/// 1.5 `ReadbackMemory`: Readback's layout with an address, page-aligned non-empty
/// regions only, unknown to a core decoder.
#[test]
fn readback_memory_layout_and_rejections() {
    let c = Ext::ReadbackMemory {
        resource: 3,
        subresource: 1,
        src_box: None,
        addr: 0x1_0000_4000,
        len: 0x4000,
        row_pitch: 16,
        depth_pitch: 64,
    };
    let rec = encode_record(&c);
    assert_eq!(rec.len(), 8 + 4 + 4 + 1 + 8 + 8 + 4 + 4);
    assert_eq!(&rec[4..6], &op::READBACK_MEMORY.to_le_bytes());
    assert_eq!(decode_any_record(&rec), Ok(vmmate_gpucmd::Any::Ext(c)));
    assert_eq!(
        decode_record(&rec),
        Err(DecodeError::UnknownOpcode(op::READBACK_MEMORY))
    );
    for (addr, len) in [
        (0, 0x4000),
        (0x4000, 0),
        (0x4001, 0x4000),
        (0x4000, 0x4100),
        (u64::MAX - 0x3fff, 0x8000),
    ] {
        let rec = encode_record(&Ext::ReadbackMemory {
            resource: 3,
            subresource: 0,
            src_box: None,
            addr,
            len,
            row_pitch: 4,
            depth_pitch: 4,
        });
        let e = decode_any_record(&rec);
        assert!(
            matches!(e, Err(DecodeError::BadValue { .. })),
            "{addr:#x}+{len:#x}: {e:?}"
        );
    }
}

#[test]
fn compute_commands_layout_and_rejections() {
    use vmmate_gpucmd::List;
    use vmmate_gpucmd::cmd::ShaderStage;
    let d = encode_record(&Ext::Dispatch { x: 2, y: 3, z: 4 });
    assert_eq!(d.len(), 8 + 12);
    assert_eq!(&d[4..6], &op::DISPATCH.to_le_bytes());
    assert_eq!(&d[8..], &[2, 0, 0, 0, 3, 0, 0, 0, 4, 0, 0, 0]);
    let new = [
        op::CREATE_UAV,
        op::SET_COMPUTE_SHADER,
        op::SET_UAVS,
        op::DISPATCH,
        op::DISPATCH_INDIRECT,
        op::CLEAR_UAV,
        op::COPY_STRUCTURE_COUNT,
    ];
    let mut n = 0;
    for c in all_ext().iter().filter(|c| new.contains(&c.opcode())) {
        let rec = encode_record(c);
        assert_eq!(
            decode_record(&rec),
            Err(DecodeError::UnknownOpcode(c.opcode())),
            "a core decoder skips {c:?}"
        );
        n += 1;
    }
    assert_eq!(n, 10);
    let bad = |c: &Ext<'_>| {
        let e = decode_any_record(&encode_record(c)).expect_err("decoded");
        assert!(
            matches!(
                e,
                DecodeError::BadValue { .. } | DecodeError::TooMany { .. }
            ),
            "{c:?}: {e:?}"
        );
    };
    bad(&Ext::Dispatch {
        x: 65536,
        y: 1,
        z: 1,
    });
    bad(&Ext::Dispatch {
        x: 1,
        y: 1,
        z: u32::MAX,
    });
    bad(&Ext::DispatchIndirect {
        buffer: 1,
        offset: 2,
    });
    bad(&Ext::DrawIndirect {
        buffer: 1,
        offset: 6,
    });
    bad(&Ext::DrawIndexedIndirect {
        buffer: 1,
        offset: 1,
    });
    bad(&Ext::IndirectCount {
        buffer: 1,
        offset: 2,
        index: 0,
        work: 0,
    });
    bad(&Ext::CopyStructureCount {
        dst: 1,
        offset: 6,
        view: 2,
    });
    let uavs = |stage, start_slot, views: &'static [u32], counts: &'static [u32]| {
        Ext::SetUnorderedAccessViews {
            stage,
            start_slot,
            views: List::Slice(views),
            counts: List::Slice(counts),
        }
    };
    bad(&uavs(ShaderStage::Vertex, 0, &[1], &[]));
    bad(&uavs(ShaderStage::Geometry, 0, &[1], &[]));
    bad(&uavs(ShaderStage::Compute, 31, &[1, 2], &[]));
    bad(&uavs(ShaderStage::Compute, u32::MAX, &[1], &[]));
    bad(&uavs(ShaderStage::Compute, 0, &[0; 33], &[]));
    bad(&uavs(ShaderStage::Pixel, 0, &[1, 2], &[5]));
    let ok = |c: &Ext<'_>| assert!(decode_any_record(&encode_record(c)).is_ok(), "{c:?}");
    ok(&uavs(ShaderStage::Pixel, 0, &[0; 16], &[0; 16]));
    ok(&uavs(ShaderStage::Compute, 7, &[1, 2], &[]));
    // typed UAV slots 16-31 (protocol 1.14)
    ok(&uavs(ShaderStage::Compute, 15, &[1, 2], &[]));
    ok(&uavs(ShaderStage::Compute, 0, &[0; 32], &[]));
    ok(&Ext::Dispatch {
        x: 0,
        y: 65535,
        z: 1,
    });
    // The clear's float flag is a strict bool.
    let mut rec = encode_record(&Ext::ClearUnorderedAccessView {
        view: 1,
        float: true,
        values: [0; 4],
    });
    rec[RECORD_HEADER + 4] = 2;
    assert!(matches!(
        decode_any_record(&rec),
        Err(DecodeError::BadValue { .. })
    ));
}

#[test]
fn import_surface_wire_and_rejections() {
    use vmmate_gpucmd::cmd::op;
    let c = Ext::ImportSurface {
        luma: 1,
        chroma: 2,
        format: 104,
        width: 64,
        height: 32,
        surface: 7,
    };
    let rec = encode_record(&c);
    assert_eq!(rec.len(), RECORD_HEADER + 24);
    assert_eq!(c.opcode(), op::IMPORT_SURFACE);
    assert_eq!(decode_any_record(&rec), Ok(Any::Ext(c)));
    let imp = |luma, chroma, format, width, height| Ext::ImportSurface {
        luma,
        chroma,
        format,
        width,
        height,
        surface: 7,
    };
    assert_eq!(imp(1, 2, 104, 64, 32), c);
    for bad in [
        imp(1, 2, 28, 64, 32),
        imp(1, 1, 103, 64, 32),
        imp(1, 2, 103, 63, 32),
        imp(1, 2, 103, 64, 0),
    ] {
        assert!(decode_any_record(&encode_record(&bad)).is_err(), "{bad:?}");
    }
}

#[test]
fn prewarm_hints_round_trip() {
    use vmmate_gpucmd::cmd::{PipelineState, op};
    let state = PipelineState {
        vs: 3,
        ps: 4,
        input_layout: 5,
        blend: 6,
        rasterizer: 7,
        depth_stencil: 8,
        topology: 4,
        sample_mask: u32::MAX,
        rt_formats: [28, 10, 0, 0, 0, 0, 0, 0],
        depth_format: 45,
        sample_count: 1,
    };
    let p = Ext::PrewarmPipeline { state };
    assert_eq!(p.opcode(), op::PREWARM_PIPELINE);
    assert!(Ext::is_ext(op::PREWARM_PIPELINE) && Ext::is_ext(op::PREWARM_COMPUTE));
    assert_eq!(decode_any_record(&encode_record(&p)), Ok(Any::Ext(p)));
    let c = Ext::PrewarmCompute { shader: 9 };
    let rec = encode_record(&c);
    assert_eq!(rec.len(), RECORD_HEADER + 4);
    assert_eq!(decode_any_record(&rec), Ok(Any::Ext(c)));
    // 1.11 view swizzles: four selectors, each at most ONE
    let w = Ext::ViewSwizzle {
        view: 7,
        swizzle: [swizzle::BLUE, swizzle::GREEN, swizzle::RED, swizzle::ONE],
    };
    assert_eq!(w.opcode(), op::VIEW_SWIZZLE);
    assert!(Ext::is_ext(op::VIEW_SWIZZLE));
    let rec = encode_record(&w);
    assert_eq!(rec.len(), RECORD_HEADER + 8);
    assert_eq!(decode_any_record(&rec), Ok(Any::Ext(w)));
    let mut bad = rec.clone();
    bad[RECORD_HEADER + 4] = swizzle::ONE + 1;
    assert!(decode_any_record(&bad).is_err());
    // 1.12 heaps and placements
    let h = Ext::CreateHeap {
        id: 40,
        size: 64 << 20,
        textures: true,
    };
    assert!(Ext::is_ext(op::CREATE_HEAP) && Ext::is_ext(op::PLACE));
    let rec = encode_record(&h);
    assert_eq!(rec.len(), RECORD_HEADER + 13);
    assert_eq!(decode_any_record(&rec), Ok(Any::Ext(h)));
    let mut bad = rec.clone();
    bad[RECORD_HEADER + 12] = 2;
    assert!(decode_any_record(&bad).is_err(), "heap kind");
    let pl = Ext::Place {
        resource: 41,
        heap: 40,
        offset: 64 << 10,
        size: 4 << 20,
    };
    let rec = encode_record(&pl);
    assert_eq!(rec.len(), RECORD_HEADER + 24);
    assert_eq!(decode_any_record(&rec), Ok(Any::Ext(pl)));
    let wrap = Ext::Place {
        resource: 41,
        heap: 40,
        offset: u64::MAX,
        size: 1,
    };
    assert!(
        decode_any_record(&encode_record(&wrap)).is_err(),
        "offset + size wraps"
    );
    // truncated payloads are refused
    let rec = encode_record(&p);
    let mut short = rec[..rec.len() - 4].to_vec();
    let len = (short.len() as u32).to_le_bytes();
    short[0..4].copy_from_slice(&len);
    assert!(decode_any_record(&short).is_err());
}

/// 1.16 `CopyBufferToTexture`: ids, the destination box, a 64-bit offset and the pitches;
/// empty boxes are refused, a core decoder does not know it.
#[test]
fn copy_buffer_to_texture_layout_and_rejections() {
    use vmmate_gpucmd::cmd::Box3;
    let bx = Box3 {
        left: 4,
        top: 8,
        front: 0,
        right: 20,
        bottom: 24,
        back: 1,
    };
    let make = |dst_box| Ext::CopyBufferToTexture {
        dst: 7,
        dst_subresource: 3,
        dst_box,
        src: 9,
        offset: 0x1_0000_0200,
        row_pitch: 256,
        depth_pitch: 4096,
    };
    assert!(Ext::is_ext(op::COPY_BUFFER_TO_TEXTURE));
    let rec = encode_record(&make(bx));
    assert_eq!(rec.len(), RECORD_HEADER + 4 + 4 + 24 + 4 + 8 + 4 + 4);
    assert_eq!(&rec[4..6], &op::COPY_BUFFER_TO_TEXTURE.to_le_bytes());
    assert_eq!(decode_any_record(&rec), Ok(Any::Ext(make(bx))));
    assert_eq!(
        decode_record(&rec),
        Err(DecodeError::UnknownOpcode(op::COPY_BUFFER_TO_TEXTURE))
    );
    for empty in [
        Box3 { right: 4, ..bx },
        Box3 { bottom: 8, ..bx },
        Box3 { back: 0, ..bx },
    ] {
        let rec = encode_record(&make(empty));
        let e = decode_any_record(&rec);
        assert!(
            matches!(e, Err(DecodeError::BadValue { .. })),
            "{empty:?}: {e:?}"
        );
    }
}

/// 1.19 descriptor heaps: sizes within D3D12's limits, whole four-word records, at least one,
/// and a range that cannot pass the largest heap.
#[test]
fn descriptor_heap_rejections() {
    let heap = |count: u32, samplers: bool| {
        encode_record(&Ext::DescriptorHeap {
            id: 1,
            count,
            samplers,
        })
    };
    assert!(decode_any_record(&heap(1_000_000, false)).is_ok());
    assert!(
        decode_any_record(&heap(0, false)).is_ok(),
        "count 0 destroys"
    );
    assert!(decode_any_record(&heap(1_000_001, false)).is_err());
    assert!(decode_any_record(&heap(4096, true)).is_ok());
    assert!(decode_any_record(&heap(4097, true)).is_err());
    let mut bad_kind = heap(4, false);
    let last = bad_kind.len() - 1;
    bad_kind[last] = 2;
    assert!(decode_any_record(&bad_kind).is_err());
    let write = |first: u32, entries: &[u32]| {
        encode_record(&Ext::HeapWrite {
            heap: 1,
            first,
            entries: List::Slice(entries),
        })
    };
    assert!(decode_any_record(&write(0, &[1, 2, 0, 0])).is_ok());
    assert!(decode_any_record(&write(0, &[])).is_err(), "no records");
    assert!(
        decode_any_record(&write(0, &[1, 2, 0])).is_err(),
        "partial record"
    );
    assert!(decode_any_record(&write(999_999, &[0; 4])).is_ok());
    assert!(decode_any_record(&write(1_000_000, &[0; 4])).is_err());
    assert!(
        decode_any_record(&write(u32::MAX, &[0; 4])).is_err(),
        "overflow"
    );
    let big = vec![0u32; 4097 * 4];
    assert!(
        decode_any_record(&write(0, &big)).is_err(),
        "more than 4096 records"
    );
    let tables = |stage, n: usize| {
        let bases = vec![1u32; n];
        encode_record(&Ext::HeapTables {
            stage,
            res: 1,
            smp: 0,
            bases: List::Slice(&bases),
        })
    };
    use vmmate_gpucmd::cmd::ShaderStage;
    assert!(decode_any_record(&tables(ShaderStage::Vertex, 64)).is_ok());
    assert!(decode_any_record(&tables(ShaderStage::Compute, 0)).is_ok());
    assert!(decode_any_record(&tables(ShaderStage::Pixel, 65)).is_err());
    // 1.20: the tessellation stages read heap ranges too
    assert!(decode_any_record(&tables(ShaderStage::Hull, 1)).is_ok());
    assert!(decode_any_record(&tables(ShaderStage::Domain, 64)).is_ok());
    assert!(decode_any_record(&tables(ShaderStage::Domain, 65)).is_err());
}

/// 1.34 ExecuteIndirect root arguments: the layouts on the ring, and the decoder's bounds on
/// what the producer (the app's signature and offsets) controls.
#[test]
fn indirect_call_records() {
    use vmmate_gpucmd::roots::{self, Kind, NO_SLOT, Op};
    let va = encode_record(&Ext::BufferVa {
        buffer: 9,
        va: 0x1_0000_0000,
        len: 256,
    });
    assert_eq!(va.len(), 28);
    assert_eq!(&va[4..6], &op::BUFFER_VA.to_le_bytes());
    assert_eq!(&va[8..12], &[9, 0, 0, 0]);
    assert_eq!(&va[12..20], &0x1_0000_0000u64.to_le_bytes());
    let end = encode_record(&Ext::IndirectCallEnd);
    assert_eq!(end.len(), 8);
    assert_eq!(&end[4..6], &op::INDIRECT_CALL_END.to_le_bytes());
    let replay = encode_record(&Ext::ShaderReplay);
    assert_eq!(replay.len(), 8);
    assert_eq!(&replay[4..6], &op::SHADER_REPLAY.to_le_bytes());
    let cbv = |at| Op {
        kind: Kind::Cbv,
        at,
        slots: [0, NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT],
    };
    let rec = |first: u32, stride: u32, n: u32, ops: &[u32]| {
        encode_record(&Ext::IndirectCall {
            args: 1,
            first,
            stride,
            n,
            at: 8,
            ops: List::Slice(ops),
        })
    };
    let bad = |first: u32, stride: u32, n: u32, ops: &[u32]| {
        decode_any_record(&rec(first, stride, n, ops)).is_err()
    };
    let w = roots::encode(&[cbv(0)]);
    let sample = rec(0, 24, 1024, &w);
    match decode_any_record(&sample) {
        Ok(Any::Ext(Ext::IndirectCall { n, ops, .. })) => {
            assert_eq!(n, 1024);
            assert_eq!(ops.iter().collect::<Vec<_>>(), w);
        }
        other => panic!("{other:?}"),
    }
    assert!(bad(2, 24, 1, &w), "unaligned first");
    assert!(bad(0, 26, 1, &w), "unaligned stride");
    assert!(bad(0, 4, 1, &w), "a CBV past the stride");
    assert!(bad(0, 24, roots::MAX_RECORDS + 1, &w), "too many records");
    assert!(!bad(0, 24, 1, &[]), "a call without root arguments");
    assert!(bad(0, 8, 1, &[]), "the command at the stride");
    assert!(bad(0, 24, 1, &w[..5]), "a cut op");
    let wrap = roots::encode(&[cbv(u32::MAX - 3)]);
    assert!(bad(0, u32::MAX - 3, 1, &wrap), "an op end that wraps");
    let too_long = vec![0u32; roots::MAX_OP_WORDS as usize + 1];
    assert!(bad(0, 24, 1, &too_long), "past the op word cap");
}

/// 1.22 `Ext::Upscale`: seven ids and the MetalFX-convention settings, round trip.
#[test]
fn upscale_round_trips() {
    use vmmate_gpucmd::cmd::{UpscaleParams, upscale_flags, upscale_kind};
    let u = Ext::Upscale {
        context: 90,
        color: 1,
        depth: 2,
        motion: 3,
        exposure: 0,
        reactive: 5,
        output: 6,
        params: UpscaleParams {
            kind: upscale_kind::TEMPORAL,
            render_width: 1280,
            render_height: 720,
            jitter: [-0.25, 0.125],
            motion_scale: [1280.0, -720.0],
            pre_exposure: 1.0,
            flags: upscale_flags::RESET | upscale_flags::DEPTH_REVERSED,
        },
    };
    assert_eq!(u.opcode(), op::UPSCALE);
    assert!(Ext::is_ext(op::UPSCALE));
    let rec = encode_record(&u);
    assert_eq!(rec.len(), RECORD_HEADER + 7 * 4 + 9 * 4);
    assert_eq!(decode_any_record(&rec), Ok(Any::Ext(u)));
    assert!(decode_any_record(&rec[..rec.len() - 1]).is_err());
}

/// Present flags: the scaling bits sit above every DXGI present flag and round-trip.
#[test]
fn present_scaling_flags() {
    use vmmate_gpucmd::cmd::present_flags as pf;
    // DXGI_PRESENT_* use bits 0-9 (ALLOW_TEARING = 0x200): untouched
    let dxgi = 0x3ff;
    for mode in [pf::SCALE_NONE, pf::SCALE_STRETCH, pf::SCALE_ASPECT] {
        let f = pf::with_scaling(dxgi, mode);
        assert_eq!(f & 0x3ff, dxgi);
        assert_eq!(pf::scaling(f), mode);
        let p = Cmd::Present {
            texture: 3,
            hwnd: 0x10,
            sync_interval: 1,
            flags: f,
        };
        assert_eq!(decode_any_record(&encode_record(&p)), Ok(Any::Core(p)));
    }
    // flags of older producers (no bits) and the unused value 3: 1:1
    assert_eq!(pf::scaling(0x200), pf::SCALE_NONE);
    assert_eq!(pf::scaling(3 << pf::SCALE_SHIFT), pf::SCALE_NONE);
    // re-setting replaces the mode
    let f = pf::with_scaling(pf::with_scaling(0, pf::SCALE_ASPECT), pf::SCALE_STRETCH);
    assert_eq!(pf::scaling(f), pf::SCALE_STRETCH);
}

/// 1.22 `ShareTexture` / `OpenSharedTexture`: an id and a 64-bit key each.
#[test]
fn share_and_open_shared_texture_round_trip() {
    for e in [
        Ext::ShareTexture {
            id: 7,
            key: 0x4000_0002_0000_0001,
        },
        Ext::OpenSharedTexture {
            id: 9,
            key: u64::MAX,
        },
    ] {
        let rec = encode_record(&e);
        assert_eq!(rec.len(), RECORD_HEADER + 12);
        assert_eq!(decode_any_record(&rec), Ok(Any::Ext(e)));
        let mut short = rec[..rec.len() - 4].to_vec();
        let len = (short.len() as u32).to_le_bytes();
        short[0..4].copy_from_slice(&len);
        assert!(decode_any_record(&short).is_err(), "truncated");
    }
    assert!(Ext::is_ext(op::SHARE_TEXTURE) && Ext::is_ext(op::OPEN_SHARED_TEXTURE));
}

/// `Timestamp`: kind, target, offset; GPU and CLOCK kinds only, offsets
/// multiple of 8, a non-zero target (a buffer, or a CLOCK request's tag).
#[test]
fn timestamp_round_trip_and_rejections() {
    use vmmate_gpucmd::cmd::timestamp;
    for e in [
        Ext::Timestamp {
            kind: timestamp::GPU,
            target: 7,
            offset: 8 * 4095,
        },
        Ext::Timestamp {
            kind: timestamp::GPU_REPEAT,
            target: 9,
            offset: 16,
        },
        Ext::Timestamp {
            kind: timestamp::CLOCK,
            target: u32::MAX,
            offset: u64::MAX - 7,
        },
    ] {
        let rec = encode_record(&e);
        assert_eq!(rec.len(), RECORD_HEADER + 16);
        assert_eq!(&rec[4..6], &op::TIMESTAMP.to_le_bytes());
        assert_eq!(decode_any_record(&rec), Ok(Any::Ext(e)));
        assert_eq!(encode_record(&decode_any_record(&rec).unwrap()), rec);
        assert_eq!(
            decode_record(&rec),
            Err(DecodeError::UnknownOpcode(op::TIMESTAMP))
        );
        let (hdr, payload) = rec.split_at(RECORD_HEADER);
        let opcode = u16::from_le_bytes([hdr[4], hdr[5]]);
        for cut in 0..payload.len() {
            assert!(
                Any::decode(opcode, 0, &payload[..cut]).is_err(),
                "truncated at {cut}"
            );
        }
        let mut long = payload.to_vec();
        long.push(0);
        assert!(Any::decode(opcode, 0, &long).is_err(), "trailing byte");
    }
    assert!(Ext::is_ext(op::TIMESTAMP));
    for (kind, target, offset) in [
        (3, 7, 8),
        (2, 0, 8),
        (2, 7, 4),
        (u32::MAX, 7, 8),
        (0, 0, 8),
        (1, 0, 0),
        (0, 7, 4),
        (1, 7, 1),
    ] {
        let rec = encode_record(&Ext::Timestamp {
            kind,
            target,
            offset,
        });
        assert!(
            matches!(decode_any_record(&rec), Err(DecodeError::BadValue { .. })),
            "{kind} {target} {offset}"
        );
    }
}

/// The CLOCK answer: four words, the tag last; another request's tag or a zeroed mailbox
/// never reads as an answer.
#[test]
fn timestamp_clock_answer_words() {
    use vmmate_gpucmd::cmd::timestamp::{CLOCK_BYTES, Clock, answer_tag, clock_words, read_clock};
    assert_eq!(CLOCK_BYTES, 32);
    let c = Clock {
        gpu: 123_456_789_000,
        host_ns: 987_654_321,
        frequency: 1_000_000_000,
    };
    let w = clock_words(c, 5);
    assert_eq!(w[3], answer_tag(5));
    assert_eq!(read_clock(w, 5), Some(c));
    assert_eq!(read_clock(w, 6), None);
    assert_eq!(read_clock([0; 4], 5), None);
    assert_ne!(answer_tag(1), 0);
    assert_ne!(answer_tag(1), 1);
    let none = clock_words(Clock::default(), u32::MAX);
    assert_eq!(read_clock(none, u32::MAX), Some(Clock::default()));
}

/// GR1 `Ext::GammaRamp`: a window's ramp (384 packed words) or a clear, round trip; any
/// other word count is refused.
#[test]
fn gamma_ramp_round_trips() {
    use vmmate_gpucmd::List;
    use vmmate_gpucmd::cmd::gamma;
    let mut ramp = [0u16; gamma::ENTRIES];
    for (i, v) in ramp.iter_mut().enumerate() {
        *v = (65535 - (i % 256) * 257) as u16 ^ (i as u16 >> 8);
    }
    let words = gamma::pack(&ramp);
    let set = Ext::GammaRamp {
        hwnd: 0x1_0000_0042,
        ramp: List::Slice(&words),
    };
    assert_eq!(set.opcode(), op::GAMMA_RAMP);
    assert!(Ext::is_ext(op::GAMMA_RAMP));
    let rec = encode_record(&set);
    assert_eq!(rec.len(), RECORD_HEADER + 8 + 4 + 384 * 4);
    let Ok(Any::Ext(Ext::GammaRamp { hwnd, ramp: back })) = decode_any_record(&rec) else {
        panic!("gamma ramp did not decode");
    };
    assert_eq!(hwnd, 0x1_0000_0042);
    assert_eq!(gamma::unpack(&back), Some(ramp));
    assert!(decode_any_record(&rec[..rec.len() - 1]).is_err());

    let clear = Ext::GammaRamp {
        hwnd: 7,
        ramp: List::Slice(&[]),
    };
    let rec = encode_record(&clear);
    assert_eq!(rec.len(), RECORD_HEADER + 12);
    assert_eq!(decode_any_record(&rec), Ok(Any::Ext(clear)));
    assert_eq!(gamma::unpack(&List::Slice(&[])), None);

    for n in [1usize, 383, 385] {
        let w = vec![0u32; n];
        let rec = encode_record(&Ext::GammaRamp {
            hwnd: 7,
            ramp: List::Slice(&w),
        });
        assert!(decode_any_record(&rec).is_err(), "{n} words");
    }
}

/// HDR1 `Ext::HdrOutput`: a window's colour space with or without HDR10 metadata, round trip;
/// an unknown space or any other word count is refused.
#[test]
fn hdr_output_round_trips() {
    use vmmate_gpucmd::List;
    use vmmate_gpucmd::hdr::{Hdr10, META_WORDS, Space};
    let m = Hdr10 {
        red: [35400, 14600],
        green: [8500, 39850],
        blue: [6550, 2300],
        white: [15635, 16450],
        max_mastering: 1000,
        min_mastering: 50,
        max_cll: 1000,
        max_fall: 400,
    };
    let words = m.pack();
    let set = Ext::HdrOutput {
        hwnd: 0x1_0000_0042,
        space: Space::Pq.wire(),
        meta: List::Slice(&words),
    };
    assert_eq!(set.opcode(), op::HDR_OUTPUT);
    assert!(Ext::is_ext(op::HDR_OUTPUT));
    let rec = encode_record(&set);
    assert_eq!(
        rec.len(),
        RECORD_HEADER + 8 + 4 + 4 + META_WORDS as usize * 4
    );
    let Ok(Any::Ext(Ext::HdrOutput { hwnd, space, meta })) = decode_any_record(&rec) else {
        panic!("hdr output did not decode");
    };
    assert_eq!(
        (hwnd, Space::from_wire(space)),
        (0x1_0000_0042, Some(Space::Pq))
    );
    assert_eq!(Hdr10::unpack(&meta), Some(m));
    assert!(decode_any_record(&rec[..rec.len() - 1]).is_err());

    for s in [Space::Sdr, Space::ScRgb] {
        let plain = Ext::HdrOutput {
            hwnd: 7,
            space: s.wire(),
            meta: List::Slice(&[]),
        };
        let rec = encode_record(&plain);
        assert_eq!(rec.len(), RECORD_HEADER + 16);
        assert_eq!(decode_any_record(&rec), Ok(Any::Ext(plain)));
    }
    let bad_space = encode_record(&Ext::HdrOutput {
        hwnd: 7,
        space: 3,
        meta: List::Slice(&[]),
    });
    assert!(decode_any_record(&bad_space).is_err(), "space 3");
    for n in [1usize, 6, 8] {
        let w = vec![0u32; n];
        let rec = encode_record(&Ext::HdrOutput {
            hwnd: 7,
            space: Space::ScRgb.wire(),
            meta: List::Slice(&w),
        });
        assert!(decode_any_record(&rec).is_err(), "{n} words");
    }
}

/// Va12 flags: GPU_READ_ONLY decodes, an unknown bit is refused.
#[test]
fn va12_refuses_unknown_flags() {
    let va12 = |flags: u32| {
        [
            0x1_0000_0000u64.to_le_bytes().as_slice(),
            0x1000u64.to_le_bytes().as_slice(),
            81u32.to_le_bytes().as_slice(),
            0u64.to_le_bytes().as_slice(),
            flags.to_le_bytes().as_slice(),
        ]
        .concat()
    };
    assert!(matches!(
        Ext::decode(op::VA12, 0, &va12(1)),
        Ok(Ext::Va12 { flags: 1, .. })
    ));
    assert!(matches!(
        Ext::decode(op::VA12, 0, &va12(2)),
        Err(DecodeError::BadValue {
            field: "Va12 flags",
            ..
        })
    ));
}

/// Protocol 1.40 `Ext::PersistPass`: round-trips both bool values, rejects bad payloads/flags,
/// and is reported as UnknownOpcode by the 1.0 Core decoder.
#[test]
fn persist_pass_roundtrip_and_invalid() {
    for persist in [false, true] {
        let cmd = Ext::PersistPass { persist };
        let rec = encode_record(&cmd);
        assert_eq!(decode_any_record(&rec), Ok(Any::Ext(cmd)));
        assert_eq!(
            decode_record(&rec),
            Err(DecodeError::UnknownOpcode(op::PERSIST_PASS))
        );
    }
    assert_eq!(
        Ext::decode(op::PERSIST_PASS, 0, &[]),
        Err(DecodeError::Truncated {
            opcode: op::PERSIST_PASS
        })
    );
    assert_eq!(
        Ext::decode(op::PERSIST_PASS, 0, &[2]),
        Err(DecodeError::BadValue {
            opcode: op::PERSIST_PASS,
            field: "persist"
        })
    );
    assert_eq!(
        Ext::decode(op::PERSIST_PASS, 0, &[0, 0]),
        Err(DecodeError::TrailingBytes {
            opcode: op::PERSIST_PASS
        })
    );
    assert_eq!(
        Ext::decode(op::PERSIST_PASS, 1, &[1]),
        Err(DecodeError::BadFlags {
            opcode: op::PERSIST_PASS,
            flags: 1
        })
    );
}

#[test]
fn cb_range_size_minor_and_roundtrip() {
    const { assert!(vmmate_gpucmd::MINOR_CB_RANGE_SIZE <= vmmate_gpucmd::VERSION_MINOR) };
    let c = Cmd::SetConstantBuffer {
        stage: vmmate_gpucmd::cmd::ShaderStage::Pixel,
        slot: 3,
        buffer: 42,
        offset: 256,
        size: 16,
    };
    let rec = encode_record(&c);
    assert_eq!(decode_record(&rec), Ok(c));
    assert_eq!(decode_any_record(&rec), Ok(Any::Core(c)));

    // Protocol 1.41 `Ext::CbSlab`: round-trip, core rejection, truncation, trailing, bad flags.
    for buffer in [0u32, 1, 42, u32::MAX] {
        let cmd = Ext::CbSlab { buffer };
        let rec = encode_record(&cmd);
        assert_eq!(decode_any_record(&rec), Ok(Any::Ext(cmd)));
        assert_eq!(
            decode_record(&rec),
            Err(DecodeError::UnknownOpcode(op::CB_SLAB))
        );
    }
    assert_eq!(
        Ext::decode(op::CB_SLAB, 0, &[1, 2, 3]),
        Err(DecodeError::Truncated {
            opcode: op::CB_SLAB
        })
    );
    assert_eq!(
        Ext::decode(op::CB_SLAB, 0, &[1, 0, 0, 0, 0]),
        Err(DecodeError::TrailingBytes {
            opcode: op::CB_SLAB
        })
    );
    assert_eq!(
        Ext::decode(op::CB_SLAB, 1, &[1, 0, 0, 0]),
        Err(DecodeError::BadFlags {
            opcode: op::CB_SLAB,
            flags: 1
        })
    );
}
