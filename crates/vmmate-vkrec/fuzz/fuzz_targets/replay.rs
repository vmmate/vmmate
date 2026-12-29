// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-vkrec/LICENSE)
#![no_main]

use libfuzzer_sys::fuzz_target;
use vmmate_vkrec::arena::{Chunk, HDR};
use vmmate_vkrec::cmds::{CMDS, KINDS};
use vmmate_vkrec::desc::Kind;
use vmmate_vkrec::replay::run;

const CAP: usize = 512;

fuzz_target!(|data: &[u8]| {
    let Some((&shape, rest)) = data.split_first() else {
        return;
    };
    let count = 1 + (shape & 3) as usize;
    let mut store: Vec<Vec<u64>> = (0..count).map(|_| vec![0u64; (HDR + CAP) / 8]).collect();
    let mut input = rest.chunks(4 + CAP);
    for i in 0..count {
        let part = input.next().unwrap_or(&[]);
        let used = part.get(..2).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]) as u32);
        let link = part.get(2).copied().unwrap_or(0xff);
        let bytes: &mut [u8] = bytemuck(&mut store[i]);
        let payload = part.get(4..).unwrap_or(&[]);
        let n = payload.len().min(CAP);
        bytes[HDR..HDR + n].copy_from_slice(&payload[..n]);
        let next = match link as usize {
            j if j < count => store[j].as_mut_ptr().cast::<Chunk>(),
            _ => std::ptr::null_mut(),
        };
        // SAFETY: the header at the start of chunk i's storage.
        unsafe {
            store[i].as_mut_ptr().cast::<Chunk>().write(Chunk {
                next,
                used: used % (CAP as u32 + 64),
                cap: CAP as u32,
            })
        };
    }
    let ranges: Vec<(usize, usize)> = store
        .iter()
        .map(|s| {
            let b = s.as_ptr() as usize + HDR;
            // SAFETY: the header written above.
            let used = unsafe { (*s.as_ptr().cast::<Chunk>()).used } as usize;
            (b, b + used.min(CAP))
        })
        .collect();
    let mut calls = 0usize;
    // SAFETY: every chunk is CAP payload bytes of readable storage and every next is one of them or null.
    let r = unsafe {
        run(store[0].as_ptr().cast(), |id, p| {
            calls += 1;
            let Some(Kind::Record(i)) = KINDS.get(id as usize) else {
                panic!("called a non-record id {id}");
            };
            let at = p as usize;
            let end = at + CMDS[*i as usize].size as usize;
            assert!(
                ranges.iter().any(|&(b, e)| at >= b && end <= e && (at - b) % 8 == 0),
                "params of id {id} outside every chunk's used bytes"
            );
        })
    };
    let n = match r {
        Ok(n) | Err((n, _)) => n as usize,
    };
    assert_eq!(n, calls);
});

fn bytemuck(v: &mut [u64]) -> &mut [u8] {
    // SAFETY: u64 storage viewed as bytes.
    unsafe { std::slice::from_raw_parts_mut(v.as_mut_ptr().cast(), v.len() * 8) }
}
