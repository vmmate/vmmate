// SPDX-License-Identifier: LGPL-2.1-or-later
//! The unix side's walk refuses malformed chunks and records before any call reads past them.
mod common;

use common::id;
use vmmate_vkrec::arena::{Chunk, HDR};
use vmmate_vkrec::replay::{Bad, MAX_CHUNKS, run};

/// A chunk of cap payload bytes in u64 storage, records appended by hand.
struct Mem(Vec<u64>);

impl Mem {
    fn new(cap: usize) -> Mem {
        let mut m = Mem(vec![0; (HDR + cap) / 8]);
        let c = m.chunk();
        // SAFETY: the header at the start of the storage.
        unsafe {
            c.write(Chunk {
                next: std::ptr::null_mut(),
                used: 0,
                cap: cap as u32,
            })
        };
        m
    }
    fn chunk(&mut self) -> *mut Chunk {
        self.0.as_mut_ptr().cast()
    }
    fn push(&mut self, id: u32, len: u32) {
        let c = self.chunk();
        // SAFETY: inside the storage (tests stay within cap).
        unsafe {
            let at = (c.cast::<u8>().add(HDR + (*c).used as usize)).cast::<u32>();
            at.write(id);
            at.add(1).write(len);
            (*c).used += len.max(8).next_multiple_of(8);
        }
    }
    fn set_used(&mut self, used: u32) {
        // SAFETY: the header.
        unsafe { (*self.chunk()).used = used };
    }
}

fn walk(head: *const Chunk) -> (Vec<u32>, Result<u32, (u32, Bad)>) {
    let mut ids = Vec::new();
    // SAFETY: test chunks.
    let r = unsafe { run(head, |id, _| ids.push(id)) };
    (ids, r)
}

#[test]
fn a_well_formed_list_runs_in_order() {
    let draw = id("vkCmdDraw");
    let pc = id("vkCmdPushConstants");
    let mut a = Mem::new(256);
    a.push(draw, 32);
    a.push(pc, 48 + 16);
    let mut b = Mem::new(64);
    b.push(draw, 32);
    // SAFETY: a's header.
    unsafe { (*a.chunk()).next = b.chunk() };
    assert_eq!(walk(a.chunk()), (vec![draw, pc, draw], Ok(3)));
    assert_eq!(walk(std::ptr::null()), (vec![], Ok(0)));
}

#[test]
fn malformed_input_stops_the_walk() {
    let draw = id("vkCmdDraw");
    type Scribble<'a> = Box<dyn Fn(&mut Mem) + 'a>;
    let cases: Vec<(&str, Scribble<'_>, Bad, usize)> = vec![
        (
            "used over cap",
            Box::new(|m| m.set_used(1024)),
            Bad::Chunk,
            0,
        ),
        (
            "used unaligned",
            Box::new(|m| m.set_used(36)),
            Bad::Chunk,
            0,
        ),
        ("length 0", Box::new(|m| m.push(draw, 0)), Bad::Record, 1),
        (
            "length unaligned",
            Box::new(|m| m.push(draw, 33)),
            Bad::Record,
            1,
        ),
        (
            "length past used",
            Box::new(|m| {
                m.push(draw, 40);
                m.set_used(64)
            }),
            Bad::Record,
            1,
        ),
        (
            "shorter than the params",
            Box::new(|m| m.push(draw, 16)),
            Bad::Record,
            1,
        ),
        (
            "a direct id",
            Box::new(|m| m.push(id("vkQueueSubmit"), 32)),
            Bad::Id,
            1,
        ),
        (
            "a fallback id",
            Box::new(|m| m.push(id("vkCmdExecuteCommands"), 32)),
            Bad::Id,
            1,
        ),
        (
            "the replay entry's id",
            Box::new(|m| m.push(vmmate_vkrec::cmds::UNIX_COUNT as u32, 32)),
            Bad::Id,
            1,
        ),
        (
            "an id past the table",
            Box::new(|m| m.push(u32::MAX, 32)),
            Bad::Id,
            1,
        ),
    ];
    for (what, f, bad, ran) in cases {
        let mut m = Mem::new(128);
        m.push(draw, 32);
        f(&mut m);
        let (ids, r) = walk(m.chunk());
        assert_eq!(r, Err((ran as u32, bad)), "{what}");
        assert_eq!(ids.len(), ran, "{what}");
    }
}

#[test]
fn a_cycle_is_bounded() {
    let mut m = Mem::new(64);
    m.push(id("vkCmdDraw"), 32);
    let c = m.chunk();
    // SAFETY: the header.
    unsafe { (*c).next = c };
    let (ids, r) = walk(c);
    assert_eq!(r, Err((MAX_CHUNKS as u32, Bad::Chunk)));
    assert_eq!(ids.len(), MAX_CHUNKS);
}
