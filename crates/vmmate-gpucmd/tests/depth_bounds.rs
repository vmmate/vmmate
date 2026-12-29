//! `Ext::DepthBounds`: wire layout, round trip and the decoder's refusals.
use vmmate_gpucmd::cmd::{RECORD_HEADER, op};
use vmmate_gpucmd::{Any, DecodeError, Ext, decode_any_record, decode_record, encode_record};

fn record(min: f32, max: f32) -> Vec<u8> {
    let mut rec = Vec::with_capacity(RECORD_HEADER + 8);
    rec.extend_from_slice(&16u32.to_le_bytes());
    rec.extend_from_slice(&op::DEPTH_BOUNDS.to_le_bytes());
    rec.extend_from_slice(&0u16.to_le_bytes());
    rec.extend_from_slice(&min.to_le_bytes());
    rec.extend_from_slice(&max.to_le_bytes());
    rec
}

#[test]
fn depth_bounds_layout_and_round_trip() {
    for (min, max) in [(0.0, 1.0), (0.25, 0.75), (0.5, 0.5), (0.0, 0.0), (1.0, 1.0)] {
        let c = Ext::DepthBounds { min, max };
        assert!(Ext::is_ext(c.opcode()));
        let rec = encode_record(&c);
        assert_eq!(rec, record(min, max), "header 8 + two f32");
        assert_eq!(rec.len(), RECORD_HEADER + c.payload_len());
        assert_eq!(decode_any_record(&rec), Ok(Any::Ext(c)));
        // a 1.0 decoder (and any consumer that predates the command) skips it
        assert_eq!(
            decode_record(&rec),
            Err(DecodeError::UnknownOpcode(op::DEPTH_BOUNDS))
        );
    }
}

#[test]
fn depth_bounds_decoder_refuses_what_metal_would_reject() {
    for (min, max) in [
        (f32::NAN, 1.0),
        (0.0, f32::NAN),
        (-0.0001, 1.0),
        (0.0, 1.0001),
        (0.75, 0.25),
        (f32::NEG_INFINITY, 1.0),
        (0.0, f32::INFINITY),
    ] {
        assert!(
            decode_any_record(&record(min, max)).is_err(),
            "({min}, {max}) must be refused"
        );
    }
    // -0.0 is in range (it compares equal to 0)
    assert!(decode_any_record(&record(-0.0, 1.0)).is_ok());
    // short and long payloads
    let mut short = record(0.0, 1.0);
    short.truncate(RECORD_HEADER + 4);
    short[..4].copy_from_slice(&12u32.to_le_bytes());
    assert!(decode_any_record(&short).is_err());
    let mut long = record(0.0, 1.0);
    long.extend_from_slice(&[0; 4]);
    long[..4].copy_from_slice(&20u32.to_le_bytes());
    assert!(decode_any_record(&long).is_err());
}
