//! `Ext::VertexBufferSizes` (1.38): round trip, an older decoder
//! skipping it, and the decoder's slot bound.
use vmmate_gpucmd::cmd::{RECORD_HEADER, limits, op};
use vmmate_gpucmd::{Any, DecodeError, Ext, List, decode_any_record, decode_record, encode_record};

#[test]
fn vertex_buffer_sizes_round_trip() {
    let sizes = [24u32, u32::MAX, 0];
    for start_slot in [0, 5, limits::VERTEX_BUFFERS - 3] {
        let c = Ext::VertexBufferSizes {
            start_slot,
            sizes: List::Slice(&sizes),
        };
        assert!(Ext::is_ext(c.opcode()));
        let rec = encode_record(&c);
        assert_eq!(rec.len(), RECORD_HEADER + c.payload_len());
        assert_eq!(decode_any_record(&rec), Ok(Any::Ext(c)));
        assert_eq!(
            decode_record(&rec),
            Err(DecodeError::UnknownOpcode(op::VERTEX_BUFFER_SIZES))
        );
    }
}

#[test]
fn vertex_buffer_sizes_past_the_slots_are_refused() {
    let sizes = [1u32, 2];
    let c = Ext::VertexBufferSizes {
        start_slot: limits::VERTEX_BUFFERS - 1,
        sizes: List::Slice(&sizes),
    };
    assert!(decode_any_record(&encode_record(&c)).is_err());
    let many = [0u32; limits::VERTEX_BUFFERS as usize + 1];
    let c = Ext::VertexBufferSizes {
        start_slot: 0,
        sizes: List::Slice(&many),
    };
    assert!(decode_any_record(&encode_record(&c)).is_err());
}
