// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-gdi/LICENSE)
// The objtab fuzz body (fuzz_targets/objtab.rs and tests/fuzz_regress.rs): the DC table (pool,
// shadow handle words, lock-free get_dc_ptr) under sequences of dc_alloc/dc_free, handle_set/
// handle_clear (any index, any type, pool or foreign objects), get_dc with any handle and
// thread, release_dc_ptr and attr->disabled flips, on layouts the table accepts. Every lookup is
// checked against the DC fields read before it (Wine's get_dc_ptr rules) and every pool slot's
// bytes are checked unchanged except the fields a call may write.

use vmmate_gdi::objtab::{DEAD, Layout, ObjTab};

struct Dc {
    p: *mut u8,
    attr: Box<[u32]>,
}

fn rd(p: *mut u8, off: u32) -> u32 {
    // SAFETY: a live pool slot, a 4-aligned offset inside it (Layout::valid).
    unsafe { p.add(off as usize).cast::<u32>().read() }
}

fn wr(p: *mut u8, off: u32, v: u32) {
    // SAFETY: as above.
    unsafe { p.add(off as usize).cast::<u32>().write(v) }
}

pub fn run(data: &[u8]) -> usize {
    let mut inp = In::new(data);
    let mut layout = Layout {
        size: size_of::<Layout>() as u32,
        max_handles: inp.range(1, 600) as u32,
        dc_size: inp.range(16, 600) as u32,
        refcount_off: inp.range(0, 150) as u32 * 4,
        thread_off: inp.range(0, 150) as u32 * 4,
        attr_off: inp.range(0, 75) as u32 * 8,
        disabled_off: inp.range(0, 1023) as u32 * 4,
    };
    let cap = inp.range(1, 48) as u32;
    let t = match ObjTab::new(layout, cap) {
        Some(t) => t,
        None => {
            // a refused layout: go on with win32u's own shape
            layout = Layout {
                size: size_of::<Layout>() as u32,
                max_handles: 256,
                dc_size: 0x60,
                refcount_off: 0x3c,
                thread_off: 0x38,
                attr_off: 0x48,
                disabled_off: 4,
            };
            ObjTab::new(layout, cap).expect("win32u's layout")
        }
    };
    let slot_bytes = layout.dc_size as usize;
    let mut live: Vec<Dc> = Vec::new();
    let mut attrs: Vec<Box<[u32]>> = Vec::new();
    // shadow model: index -> (pool slot pointer, ext type, unique)
    let mut shadow: Vec<Option<(*mut u8, u8, u16)>> = vec![None; layout.max_handles as usize];
    let snapshot = |live: &[Dc]| -> Vec<Vec<u8>> {
        live.iter()
            // SAFETY: live slots are dc_size bytes of pool memory.
            .map(|d| unsafe { core::slice::from_raw_parts(d.p, slot_bytes) }.to_vec())
            .collect()
    };
    let mut calls = 0;
    while inp.more() && calls < 300 {
        let before = snapshot(&live);
        let mut may: Option<*mut u8> = None;
        match inp.u8() % 7 {
            0 => {
                let p = t.dc_alloc();
                if live.len() as u32 == cap && !live.iter().any(|_| false) {
                    assert!(p.is_null(), "dc_alloc past the pool's {cap} slots");
                    calls += 1;
                    continue;
                }
                assert!(
                    !p.is_null(),
                    "dc_alloc with {} of {cap} slots live",
                    live.len()
                );
                assert!(
                    live.iter().all(|d| d.p != p),
                    "dc_alloc handed out a live slot"
                );
                assert_eq!(rd(p, layout.refcount_off), DEAD, "a new slot's count");
                // SAFETY: the slot is ours now.
                let bytes = unsafe { core::slice::from_raw_parts(p, slot_bytes) };
                for (k, b) in bytes.iter().enumerate() {
                    let rc = layout.refcount_off as usize;
                    if (rc..rc + 4).contains(&k) {
                        continue;
                    }
                    assert_eq!(*b, 0, "a new slot's byte {k}");
                }
                // alloc_dc_ptr: count 1 owned by the creating thread, attr set
                let attr = vec![0u32; 1024].into_boxed_slice();
                let tid = inp.range(1, 4) as u32;
                wr(p, layout.refcount_off, 1);
                wr(p, layout.thread_off, tid);
                // SAFETY: attr_off is 8-aligned inside the slot.
                unsafe {
                    p.add(layout.attr_off as usize)
                        .cast::<*const u32>()
                        .write(attr.as_ptr())
                };
                live.push(Dc { p, attr });
                assert_eq!(t.live(), live.len() as u32);
                calls += 1;
                continue;
            }
            1 => {
                if live.is_empty() || inp.u8().is_multiple_of(4) {
                    // a pointer the pool never handed out (win32u's calloc)
                    let foreign = vec![0u8; slot_bytes];
                    assert!(!t.dc_free(foreign.as_ptr() as *mut u8));
                    if let Some(d) = live.first() {
                        assert!(
                            !t.dc_free(d.p.wrapping_add(4)),
                            "a misaligned pool pointer freed"
                        );
                    }
                } else {
                    let k = inp.range(0, live.len() as i32 - 1) as usize;
                    let d = live.swap_remove(k);
                    for (i, s) in shadow.iter_mut().enumerate() {
                        if s.is_some_and(|(p, _, _)| p == d.p) {
                            // free_gdi_handle comes first
                            t.handle_clear(i as u32);
                            *s = None;
                        }
                    }
                    assert!(t.dc_free(d.p));
                    // win32u never frees a dc_attr bucket: stale lookups may still read it
                    attrs.push(d.attr);
                    assert_eq!(t.live(), live.len() as u32);
                }
                calls += 1;
                continue;
            }
            2 => {
                let index = if inp.u8().is_multiple_of(8) {
                    inp.u16() as u32
                } else {
                    inp.range(0, layout.max_handles as i32 - 1) as u32
                };
                let unique = inp.u16();
                let ext = match inp.u8() % 5 {
                    0 => 0x01,
                    1 => 0x21,
                    2 => 0x41,
                    _ => inp.u8(),
                };
                let (obj, slot) = if !live.is_empty() && !inp.u8().is_multiple_of(4) {
                    let d = &live[inp.range(0, live.len() as i32 - 1) as usize];
                    (d.p as *const u8, Some(d.p))
                } else {
                    (inp.u32() as usize as *const u8, None)
                };
                t.handle_set(index, unique, ext, obj);
                if let Some(s) = shadow.get_mut(index as usize) {
                    *s = slot
                        .filter(|_| [0x01, 0x21, 0x41].contains(&ext))
                        .map(|p| (p, ext, unique));
                }
            }
            3 => {
                let index = inp.range(0, layout.max_handles as i32 + 4) as u32;
                t.handle_clear(index);
                if let Some(s) = shadow.get_mut(index as usize) {
                    *s = None;
                }
            }
            4 => {
                let index = inp.range(0, layout.max_handles as i32 + 4) as u32;
                let entry = shadow.get(index as usize).copied().flatten();
                let hi = match inp.u8() % 3 {
                    0 => 0,
                    1 => inp.u16() as u32,
                    _ => entry.map_or(0, |e| e.2 as u32),
                };
                let handle = index | hi << 16;
                let tid = inp.range(0, 4) as u32;
                let want = entry
                    .filter(|e| hi == 0 || hi == e.2 as u32)
                    .and_then(|(p, _, _)| {
                        let d = live.iter().find(|d| d.p == p)?;
                        if d.attr[layout.disabled_off as usize / 4] != 0 {
                            return None;
                        }
                        let rc = rd(p, layout.refcount_off);
                        let ok =
                            rc == 0 || (rc < DEAD && tid != 0 && rd(p, layout.thread_off) == tid);
                        ok.then_some((p, rc))
                    });
                let got = t.get_dc(handle, tid);
                match want {
                    None => assert!(
                        got.is_null(),
                        "get_dc {handle:#x} tid {tid}: a DC where Wine's rules give none"
                    ),
                    Some((p, rc)) => {
                        assert_eq!(got, p, "get_dc {handle:#x} tid {tid}");
                        assert_eq!(rd(p, layout.refcount_off), rc + 1, "get_dc's reference");
                        assert_eq!(rd(p, layout.thread_off), tid, "get_dc's owner");
                        may = Some(p);
                    }
                }
            }
            5 => {
                // release_dc_ptr on a referenced DC
                if let Some(d) = live.get(inp.range(0, live.len() as i32 - 1).max(0) as usize) {
                    let rc = rd(d.p, layout.refcount_off);
                    if rc > 0 && rc < DEAD {
                        if rc == 1 {
                            wr(d.p, layout.thread_off, 0);
                        }
                        wr(d.p, layout.refcount_off, rc - 1);
                    }
                }
                calls += 1;
                continue;
            }
            _ => {
                if !live.is_empty() {
                    let k = inp.range(0, live.len() as i32 - 1) as usize;
                    let v = inp.u8() as u32 % 2;
                    let off = layout.disabled_off as usize / 4;
                    live[k].attr[off] = v;
                }
                calls += 1;
                continue;
            }
        }
        // nothing but the looked-up DC's count and owner may change
        let after = snapshot(&live);
        for (k, (a, b)) in before.iter().zip(&after).enumerate() {
            if Some(live[k].p) == may {
                continue;
            }
            assert_eq!(
                a, b,
                "pool slot {k} changed by a call that must not touch it"
            );
        }
        calls += 1;
    }
    calls
}
