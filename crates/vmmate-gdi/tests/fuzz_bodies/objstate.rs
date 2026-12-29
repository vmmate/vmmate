// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-gdi/LICENSE)
// The objstate fuzz body (fuzz_targets/objstate.rs and tests/fuzz_regress.rs): sequences of
// alloc/free (set/clear), restamp, selection counts (inc/dec, wrapping like Wine's WORD), delete
// decisions, pins and funcs lookups on vmmate-gdi's object table, with handles of any index and
// high word, each result checked against a model of win32u's object header (selcount, deleted)
// plus the table's pins and closing state. One thread, win32u's protocol: set only on a free
// index, clear only with no pin left (clear waits for pins).

use vmmate_gdi::objstate::{ObjState, Put};

#[derive(Clone, Copy, Debug)]
struct E {
    unique: u16,
    ext: u8,
    sel: u16,
    pins: u16,
    deleted: bool,
    closing: bool,
    funcs: usize,
}

fn names(e: &Option<E>, handle: u32) -> Option<E> {
    let e = (*e)?;
    let hi = (handle >> 16) as u16;
    (!e.closing && (hi == 0 || hi == e.unique)).then_some(e)
}

pub fn run(data: &[u8]) -> usize {
    let mut inp = In::new(data);
    let n = inp.range(1, 300) as u32;
    let Some(st) = ObjState::new(n) else {
        return 0;
    };
    let mut m: Vec<Option<E>> = vec![None; n as usize];
    let obj = |i: u32| (0x1000 + i as usize * 16) as *mut u8;
    let mut calls = 0;
    while inp.more() && calls < 400 {
        let op = inp.u8() % 10;
        // an index: mostly a real one, sometimes past the table
        let index = if inp.u8().is_multiple_of(8) {
            inp.u16() as u32
        } else {
            inp.range(0, n as i32 - 1) as u32
        };
        let i = index as usize;
        let e = m.get(i).copied().flatten();
        let hi = match inp.u8() % 4 {
            0 => 0,
            1 => inp.u16() as u32,
            _ => e.map_or(0, |e| e.unique as u32),
        };
        let handle = index & 0xffff | hi << 16;
        let cur = m
            .get(i)
            .copied()
            .flatten()
            .and_then(|_| names(&m[i], handle));
        match op {
            0 => {
                let unique = inp.u16();
                let ext = inp.u8();
                let funcs = if inp.u8().is_multiple_of(4) {
                    0
                } else {
                    0x9000 + i * 8
                };
                if i < m.len() && m[i].is_some() {
                    continue; // alloc_gdi_handle only takes a free index
                }
                st.set(index, unique, ext, obj(index), funcs as *const u8);
                if i < m.len() {
                    m[i] = Some(E {
                        unique,
                        ext,
                        sel: 0,
                        pins: 0,
                        deleted: false,
                        closing: false,
                        funcs,
                    });
                }
            }
            1 => {
                if e.is_some_and(|e| e.pins != 0) {
                    continue; // free_gdi_handle never runs with a pin held (delete_check)
                }
                st.clear(index);
                if i < m.len() {
                    m[i] = None;
                }
            }
            2 => {
                let unique = inp.u16();
                st.restamp(index, unique);
                if let Some(Some(e)) = m.get_mut(i) {
                    e.unique = unique;
                }
            }
            3 => {
                let ok = st.inc(handle);
                assert_eq!(ok, cur.is_some(), "inc {handle:#x} {cur:?}");
                if ok {
                    let e = m[i].as_mut().unwrap();
                    e.sel = e.sel.wrapping_add(1);
                }
            }
            4 => {
                let got = st.dec(handle);
                let want = match cur {
                    _ if handle >> 16 == 0 => Put::Miss,
                    None => Put::Miss,
                    Some(c) => {
                        let e = m[i].as_mut().unwrap();
                        if c.sel == 0 {
                            Put::Done
                        } else {
                            e.sel -= 1;
                            if c.sel == 1 && c.pins == 0 && c.deleted {
                                e.deleted = false;
                                Put::RunDelete
                            } else {
                                Put::Done
                            }
                        }
                    }
                };
                assert_eq!(got, want, "dec {handle:#x} {cur:?}");
            }
            5 => {
                let got = st.get(handle);
                assert_eq!(got, cur.map(|c| c.sel as u32), "get {handle:#x}");
            }
            6 => {
                let got = st.delete_check(handle);
                let want = cur.map(|c| {
                    let e = m[i].as_mut().unwrap();
                    if c.sel != 0 || c.pins != 0 {
                        e.deleted = true;
                        true
                    } else {
                        e.deleted = false;
                        e.closing = true;
                        false
                    }
                });
                assert_eq!(got, want, "delete_check {handle:#x} {cur:?}");
            }
            7 => {
                let types = if inp.bool() {
                    cur.map_or(0, |c| c.ext as u32) | (inp.u8() as u32) << 8
                } else {
                    inp.u32()
                };
                let add_ref = inp.bool();
                let got = st.pin(handle, types, add_ref);
                let want = match cur {
                    _ if handle >> 16 == 0 => None,
                    Some(c)
                        if c.ext != 0
                            && types.to_le_bytes().contains(&c.ext)
                            && c.pins != 0xffff =>
                    {
                        let e = m[i].as_mut().unwrap();
                        e.pins += 1;
                        if add_ref {
                            e.sel = e.sel.wrapping_add(1);
                        }
                        Some((obj(index), c.ext))
                    }
                    _ => None,
                };
                assert_eq!(got, want, "pin {handle:#x} types {types:#x} {cur:?}");
            }
            8 => {
                let got = st.unpin(handle);
                let want = match e {
                    Some(c) if c.pins > 0 && (handle >> 16) as u16 == c.unique => {
                        let e = m[i].as_mut().unwrap();
                        e.pins -= 1;
                        if e.pins == 0 && c.sel == 0 && c.deleted && !c.closing {
                            e.deleted = false;
                            Put::RunDelete
                        } else {
                            Put::Done
                        }
                    }
                    _ => Put::Miss,
                };
                assert_eq!(got, want, "unpin {handle:#x} {e:?}");
            }
            _ => {
                let got = st.funcs(handle);
                let want = cur.filter(|c| c.funcs != 0).map(|c| {
                    (
                        c.funcs as *const u8,
                        index & 0xffff | (c.unique as u32) << 16,
                    )
                });
                assert_eq!(got, want, "funcs {handle:#x} {cur:?}");
            }
        }
        calls += 1;
    }
    calls
}
