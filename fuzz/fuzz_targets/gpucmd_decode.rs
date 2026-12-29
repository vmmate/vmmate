//! The GPU command decoder (vmmate-gpucmd): one record (header and payload) as the GPU
//! process reads it from a producer's ring, core and extension commands.
#![no_main]

use libfuzzer_sys::fuzz_target;
use vmmate_gpucmd::cmd::{RECORD_HEADER, op};

fuzz_target!(|data: &[u8]| {
    let _ = vmmate_gpucmd::cmd::decode_any_record(data);
    if let Some((&flags, payload)) = data.split_first() {
        for opcode in [op::PERSIST_PASS, op::CB_SLAB] {
            let len = (RECORD_HEADER + payload.len()) as u32;
            let mut rec = Vec::with_capacity(len as usize);
            rec.extend_from_slice(&len.to_le_bytes());
            rec.extend_from_slice(&opcode.to_le_bytes());
            rec.extend_from_slice(&u16::from(flags & 3).to_le_bytes());
            rec.extend_from_slice(payload);
            let _ = vmmate_gpucmd::cmd::decode_any_record(&rec);
        }
    }
});
