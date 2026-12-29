//! D3D12 stream output on the wire (`MINOR_SO12`, docs/designs/d3d12-streamout.md):
//! `Ext::SetStreamOutputTargets12`, `Ext::StreamOutputQuery`, `Ext::ResolveStreamOutputQueries`.

use vmmate_gpucmd::cmd::{limits, op};
use vmmate_gpucmd::{Any, Ext, decode_any_record, decode_record, encode_record};

fn targets(offsets: [u64; 4], sizes: [u32; 4], filled_offsets: [u64; 4]) -> Ext<'static> {
    Ext::SetStreamOutputTargets12 {
        buffers: [7, 0, 9, 0],
        offsets,
        sizes,
        filled: [8, 0, 0, 0],
        filled_offsets,
    }
}

fn resolve(src_offset: u64, count: u32, dst_offset: u64) -> Ext<'static> {
    Ext::ResolveStreamOutputQueries {
        src: 3,
        src_offset,
        count,
        dst: 4,
        dst_offset,
        zero: false,
    }
}

#[test]
fn d3d12_stream_output_commands_round_trip() {
    let cases = [
        (
            targets([0, 0, 256, 0], [4096, 0, 64, 0], [8188, 0, 0, 0]),
            8 + 112,
            op::SET_SO_TARGETS12,
        ),
        (
            targets(
                [u64::MAX - 3, 4, 8, 12],
                [u32::MAX - 3, 4, 0, 0],
                [4, 8, 12, u64::MAX - 3],
            ),
            8 + 112,
            op::SET_SO_TARGETS12,
        ),
        (
            Ext::StreamOutputQuery {
                buffer: 5,
                offset: 24,
            },
            8 + 12,
            op::SO_QUERY,
        ),
        (resolve(0, 1, 8), 8 + 29, op::RESOLVE_SO_QUERIES),
        (
            Ext::ResolveStreamOutputQueries {
                src: 1,
                src_offset: 16 << 10,
                count: limits::SO_QUERIES,
                dst: 2,
                dst_offset: 1 << 40,
                zero: true,
            },
            8 + 29,
            op::RESOLVE_SO_QUERIES,
        ),
    ];
    for (c, len, opcode) in cases {
        let rec = encode_record(&c);
        assert_eq!(rec.len(), len, "{c:?}");
        assert_eq!(&rec[4..6], &opcode.to_le_bytes());
        assert!(Ext::is_ext(c.opcode()));
        assert_eq!(decode_any_record(&rec), Ok(Any::Ext(c)));
        assert_eq!(encode_record(&decode_any_record(&rec).unwrap()), rec);
        // a decoder without the commands skips them as unknown
        assert!(decode_record(&rec).is_err());
        assert!(
            decode_any_record(&rec[..rec.len() - 1]).is_err(),
            "truncated {c:?}"
        );
    }
}

#[test]
fn d3d12_stream_output_commands_refused() {
    let bad = |c: Ext<'_>| assert!(decode_any_record(&encode_record(&c)).is_err(), "{c:?}");
    // unaligned view offsets, sizes and filled-size words
    bad(targets([2, 0, 0, 0], [16, 0, 0, 0], [0; 4]));
    bad(targets([0; 4], [0, 0, 18, 0], [0; 4]));
    bad(targets([0; 4], [16, 0, 0, 0], [0, 0, 0, 6]));
    bad(Ext::StreamOutputQuery {
        buffer: 1,
        offset: 2,
    });
    // resolves: unaligned, empty, past the query limit
    bad(resolve(4, 1, 0));
    bad(resolve(0, 1, 4));
    bad(resolve(0, 0, 0));
    bad(resolve(0, limits::SO_QUERIES + 1, 0));
    // a zero flag other than 0 or 1
    let mut rec = encode_record(&resolve(0, 1, 0));
    let last = rec.len() - 1;
    rec[last] = 2;
    assert!(decode_any_record(&rec).is_err());
}

/// CreateStreamOutput strides past D3D's 2048 bytes are refused at the decoder (the ring
/// is guest-written; the front's own check does not protect the executor).
#[test]
fn stream_output_strides_are_bounded() {
    use vmmate_gpucmd::cmd::SoDecl;
    let decl = [SoDecl {
        register: 1,
        lane: 0,
        count: 4,
        slot: 0,
    }];
    for (stride, ok) in [
        (2048u32, true),
        (2052, false),
        (0xd330_3030, false),
        (0, true),
    ] {
        let e = Ext::CreateStreamOutput {
            id: 3,
            shader: 2,
            rasterize: true,
            strides: [stride, 0, 0, 0],
            entries: vmmate_gpucmd::List::Slice(&decl),
        };
        assert_eq!(
            decode_any_record(&encode_record(&e)).is_ok(),
            ok,
            "stride {stride:#x}"
        );
    }
    assert_eq!(limits::SO_STRIDE, 2048);
}
