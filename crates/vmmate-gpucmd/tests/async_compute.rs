//! Async compute lane records (docs/designs/d3d12-async-compute.md): wire
//! layout, round trips and the decoder's refusals.
use vmmate_gpucmd::asyncq::{LANE_EAGER, MINOR};
use vmmate_gpucmd::cmd::{RECORD_HEADER, op};
use vmmate_gpucmd::{Any, DecodeError, Ext, decode_any_record, decode_record, encode_record};

const _: () = assert!(MINOR <= vmmate_gpucmd::VERSION_MINOR);

fn record(opcode: u16, payload: &[u8]) -> Vec<u8> {
    let mut rec = Vec::with_capacity(RECORD_HEADER + payload.len());
    rec.extend_from_slice(&((RECORD_HEADER + payload.len()) as u32).to_le_bytes());
    rec.extend_from_slice(&opcode.to_le_bytes());
    rec.extend_from_slice(&0u16.to_le_bytes());
    rec.extend_from_slice(payload);
    rec
}

fn round_trip(c: Ext<'_>, payload: &[u8]) {
    assert!(Ext::is_ext(c.opcode()));
    let rec = encode_record(&c);
    assert_eq!(rec, record(c.opcode(), payload), "{c:?}");
    assert_eq!(rec.len(), RECORD_HEADER + c.payload_len());
    assert_eq!(decode_any_record(&rec), Ok(Any::Ext(c)));
    // a consumer that predates the records skips them
    assert_eq!(
        decode_record(&rec),
        Err(DecodeError::UnknownOpcode(c.opcode()))
    );
}

#[test]
fn lane_records_layout_and_round_trip() {
    round_trip(Ext::QueueLane { lane: 0 }, &[0]);
    round_trip(Ext::QueueLane { lane: 1 }, &[1]);
    round_trip(
        Ext::QueueLane {
            lane: 1 | LANE_EAGER,
        },
        &[0x81],
    );
    let mut p = vec![1];
    p.extend_from_slice(&7u64.to_le_bytes());
    round_trip(Ext::LaneSignal { lane: 1, point: 7 }, &p);
    let mut p = vec![0, 1];
    p.extend_from_slice(&u64::MAX.to_le_bytes());
    round_trip(
        Ext::LaneWait {
            lane: 0,
            on: 1,
            point: u64::MAX,
        },
        &p,
    );
    assert_eq!(
        (op::QUEUE_LANE, op::LANE_SIGNAL, op::LANE_WAIT),
        (0x36, 0x37, 0x38)
    );
}

#[test]
fn lane_records_decoder_refuses_lanes_and_points_that_do_not_exist() {
    let pt = |p: u64| p.to_le_bytes();
    let mut bad = vec![
        record(op::QUEUE_LANE, &[2]),
        record(op::QUEUE_LANE, &[0x82]),
        record(op::QUEUE_LANE, &[0xff]),
        record(op::QUEUE_LANE, &[]),
        record(op::QUEUE_LANE, &[1, 0]),
    ];
    for (lane, point) in [(2u8, 1u64), (1, 0), (0x81, 1)] {
        let mut p = vec![lane];
        p.extend_from_slice(&pt(point));
        bad.push(record(op::LANE_SIGNAL, &p));
    }
    for (lane, on, point) in [(1u8, 1u8, 1u64), (0, 0, 1), (0, 2, 1), (2, 0, 1), (0, 1, 0)] {
        let mut p = vec![lane, on];
        p.extend_from_slice(&pt(point));
        bad.push(record(op::LANE_WAIT, &p));
    }
    let mut short = vec![0, 1];
    short.extend_from_slice(&[1, 0, 0]);
    bad.push(record(op::LANE_WAIT, &short));
    for rec in bad {
        assert!(decode_any_record(&rec).is_err(), "{rec:x?} must be refused");
    }
}
