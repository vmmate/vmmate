// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The mirror against a model of the wineserver's registry (a second port of `get_value`,
//! `enum_key` and `enum_value` from `server/registry.c`, written separately from the reader):
//! random trees, handles, changes with the server's invalidation rules, and reads with random
//! reply sizes. Every read the mirror serves must equal the model's reply, byte for byte.
//! The engine probe (tests/engine/regread.c) is the oracle against Wine itself.

use crate::layout::*;
use crate::reader::*;
use crate::writer::*;

// UTF-16LE names "k", "v", "a" (statics: their pointers outlive the statement)
static K16: [u8; 2] = [b'k', 0];
static V16: [u8; 2] = [b'v', 0];
static A16: [u8; 2] = [b'a', 0];

pub(crate) struct Rng(pub(crate) u64);
impl Rng {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub(crate) fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// Wine's casemap format for ASCII + Latin-1 + Cyrillic lower-casing (deltas).
pub(crate) fn casemap() -> Vec<u16> {
    // level 1: 256 entries; level 2 blocks of 16; level 3 blocks of 16 deltas.
    let mut t = vec![0u16; 256];
    let zero3 = t.len() as u16;
    t.extend([0u16; 16]);
    let zero2 = t.len() as u16;
    t.extend([zero3; 16]);
    let page = |t: &mut Vec<u16>, hi: u16, lower: &dyn Fn(u16) -> u16| {
        let l2 = t.len();
        t.extend([zero3; 16]);
        for mid in 0..16u16 {
            let l3 = t.len() as u16;
            let mut any = false;
            let mut blk = [0u16; 16];
            for lo in 0..16u16 {
                let ch = (hi << 8) | (mid << 4) | lo;
                let d = lower(ch).wrapping_sub(ch);
                blk[lo as usize] = d;
                any |= d != 0;
            }
            if any {
                t.extend(blk);
                t[l2 + mid as usize] = l3;
            }
        }
        t[hi as usize] = l2 as u16;
    };
    t[..256].fill(zero2);
    page(&mut t, 0, &|c| {
        if (0x41..=0x5a).contains(&c) || (0xc0..=0xde).contains(&c) && c != 0xd7 {
            c + 32
        } else {
            c
        }
    });
    page(&mut t, 4, &|c| {
        if (0x410..=0x42f).contains(&c) {
            c + 32
        } else {
            c
        }
    });
    t
}

pub(crate) fn lower(map: &[u16], ch: u16) -> u16 {
    ch.wrapping_add(
        map[map[map[(ch >> 8) as usize] as usize + ((ch >> 4) & 0xf) as usize] as usize
            + (ch & 0xf) as usize],
    )
}

fn memicmp(map: &[u16], a: &[u16], b: &[u16], len: usize) -> i32 {
    for i in 0..len {
        let d = lower(map, a[i]) as i32 - lower(map, b[i]) as i32;
        if d != 0 {
            return d;
        }
    }
    0
}

fn bytes(s: &[u16]) -> Vec<u8> {
    s.iter().flat_map(|c| c.to_le_bytes()).collect()
}

#[derive(Clone)]
struct Val {
    name: Vec<u16>,
    ty: u32,
    data: Vec<u8>,
}

#[derive(Clone)]
struct Key {
    serial: u64,
    name: Vec<u16>,
    class: Vec<u16>,
    modif: i64,
    subkeys: Vec<usize>,
    values: Vec<Val>,
    parent: Option<usize>,
    deleted: bool,
}

#[derive(Debug, PartialEq, Default)]
struct Reply {
    error: u32,
    type_: i32,
    total: u32,
    namelen: u32,
    subkeys: i32,
    max_subkey: i32,
    max_class: i32,
    values: i32,
    max_value: i32,
    max_data: i32,
    modif: i64,
    data: Vec<u8>,
}

struct Model {
    map: Vec<u16>,
    keys: Vec<Key>,
    serial: u64,
    time: i64,
}

impl Model {
    /// `find_subkey`/`find_value`'s binary search; Ok(index) or Err(insert position).
    fn search(&self, names: &[&[u16]], name: &[u16]) -> Result<usize, usize> {
        let (mut min, mut max) = (0i32, names.len() as i32 - 1);
        while min <= max {
            let i = (min + max) / 2;
            let n = names[i as usize];
            let len = n.len().min(name.len());
            let mut res = memicmp(&self.map, n, name, len);
            if res == 0 {
                res = (n.len() as u32 * 2).wrapping_sub(name.len() as u32 * 2) as i32;
            }
            if res == 0 {
                return Ok(i as usize);
            }
            if res > 0 {
                max = i - 1;
            } else {
                min = i + 1;
            }
        }
        Err(min as usize)
    }
    fn tick(&mut self) -> i64 {
        self.time += 1;
        self.time
    }
    fn create(&mut self, parent: usize, name: Vec<u16>, class: Vec<u16>) -> Option<usize> {
        let names: Vec<Vec<u16>> = self.keys[parent]
            .subkeys
            .iter()
            .map(|&k| self.keys[k].name.clone())
            .collect();
        let refs: Vec<&[u16]> = names.iter().map(|n| &n[..]).collect();
        let at = self.search(&refs, &name).err()?;
        self.serial += 1;
        let modif = self.tick();
        let k = Key {
            serial: self.serial,
            name,
            class,
            modif,
            subkeys: vec![],
            values: vec![],
            parent: Some(parent),
            deleted: false,
        };
        self.keys.push(k);
        let id = self.keys.len() - 1;
        self.keys[parent].subkeys.insert(at, id);
        self.keys[parent].modif = self.tick();
        Some(id)
    }
    fn set_value(&mut self, k: usize, name: Vec<u16>, ty: u32, data: Vec<u8>) {
        let names: Vec<Vec<u16>> = self.keys[k].values.iter().map(|v| v.name.clone()).collect();
        let refs: Vec<&[u16]> = names.iter().map(|n| &n[..]).collect();
        match self.search(&refs, &name) {
            Ok(i) => {
                self.keys[k].values[i].ty = ty;
                self.keys[k].values[i].data = data;
            }
            Err(i) => self.keys[k].values.insert(i, Val { name, ty, data }),
        }
        self.keys[k].modif = self.tick();
    }
    fn get_value(&self, k: usize, name: &[u16], max: u32) -> Reply {
        let key = &self.keys[k];
        let refs: Vec<&[u16]> = key.values.iter().map(|v| &v.name[..]).collect();
        let mut r = Reply::default();
        match self.search(&refs, name) {
            Ok(i) => {
                let v = &key.values[i];
                r.type_ = v.ty as i32;
                r.total = v.data.len() as u32;
                r.data = v.data[..v.data.len().min(max as usize)].to_vec();
            }
            Err(_) => {
                r.type_ = -1;
                r.error = STATUS_OBJECT_NAME_NOT_FOUND;
            }
        }
        r
    }
    fn enum_value(&self, k: usize, i: i32, class: i32, max: u32) -> Reply {
        let key = &self.keys[k];
        let mut r = Reply::default();
        if i < 0 || i as usize >= key.values.len() {
            r.error = STATUS_NO_MORE_ENTRIES;
            return r;
        }
        let v = &key.values[i as usize];
        r.type_ = v.ty as i32;
        let name = bytes(&v.name);
        let mut namelen = name.len() as u32;
        r.total = match class {
            VALUE_BASIC => namelen,
            VALUE_FULL => namelen + v.data.len() as u32,
            _ => {
                namelen = 0;
                v.data.len() as u32
            }
        };
        let maxlen = r.total.min(max);
        if maxlen > 0 {
            if maxlen > namelen {
                r.namelen = namelen;
                r.data = name[..namelen as usize].to_vec();
                r.data
                    .extend_from_slice(&v.data[..(maxlen - namelen) as usize]);
            } else {
                r.namelen = maxlen;
                r.data = name[..maxlen as usize].to_vec();
            }
        }
        r
    }
    /// The key's full name, as `key_get_full_name` builds it.
    fn path(&self, k: usize) -> Vec<u16> {
        let mut p = match self.keys[k].parent {
            Some(q) => {
                let mut v = self.path(q);
                v.push(0x5c);
                v
            }
            None => vec![0x5c],
        };
        p.extend_from_slice(&self.keys[k].name);
        p
    }

    fn enum_key(&self, k: usize, index: i32, class: i32, max: u32) -> Reply {
        let mut r = Reply::default();
        let id = if index == -1 {
            k
        } else {
            if index < 0 || index as usize >= self.keys[k].subkeys.len() {
                r.error = STATUS_NO_MORE_ENTRIES;
                return r;
            }
            self.keys[k].subkeys[index as usize]
        };
        let key = &self.keys[id];
        let name = if class == KEY_NAME {
            bytes(&self.path(id))
        } else {
            bytes(&key.name)
        };
        let class_b = bytes(&key.class);
        let mut namelen = name.len() as u32;
        let mut classlen = class_b.len() as u32;
        match class {
            KEY_BASIC | KEY_NAME => classlen = 0,
            KEY_NODE => {}
            _ => {
                for &s in &key.subkeys {
                    r.max_subkey = r.max_subkey.max(self.keys[s].name.len() as i32 * 2);
                    r.max_class = r.max_class.max(self.keys[s].class.len() as i32 * 2);
                }
                for v in &key.values {
                    r.max_value = r.max_value.max(v.name.len() as i32 * 2);
                    r.max_data = r.max_data.max(v.data.len() as i32);
                }
                r.namelen = namelen;
                if class == KEY_CACHED {
                    classlen = 0;
                }
                namelen = 0;
            }
        }
        r.subkeys = key.subkeys.len() as i32;
        r.values = key.values.len() as i32;
        r.modif = key.modif;
        r.total = namelen + classlen;
        let len = r.total.min(max);
        if len > 0 {
            if len > namelen {
                r.namelen = namelen;
                r.data = name[..namelen as usize].to_vec();
                r.data
                    .extend_from_slice(&class_b[..(len - namelen) as usize]);
            } else {
                r.namelen = if class == KEY_NAME { namelen } else { len };
                r.data = name[..len as usize].to_vec();
            }
        }
        r
    }
}

struct Mapping(*mut u8);
impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: mapped in `mapping`.
        unsafe { libc::munmap(self.0.cast(), TOTAL_SIZE) };
    }
}
fn mapping() -> Mapping {
    // SAFETY: anonymous zeroed mapping.
    let p = unsafe {
        libc::mmap(
            core::ptr::null_mut(),
            TOTAL_SIZE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANON | libc::MAP_PRIVATE,
            -1,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED);
    Mapping(p.cast())
}

fn publish(w: &mut Writer, m: &Model, k: usize, content: bool) {
    let key = &m.keys[k];
    let name = bytes(&key.name);
    let class = bytes(&key.class);
    let path = bytes(&m.path(k));
    let subs: Vec<ChildIn> = key
        .subkeys
        .iter()
        .map(|&s| ChildIn {
            serial: m.keys[s].serial,
            namelen: m.keys[s].name.len() as u32 * 2,
            classlen: m.keys[s].class.len() as u32 * 2,
        })
        .collect();
    let vnames: Vec<Vec<u8>> = key.values.iter().map(|v| bytes(&v.name)).collect();
    let vals: Vec<ValueIn> = key
        .values
        .iter()
        .zip(&vnames)
        .map(|(v, n)| ValueIn {
            name: n.as_ptr(),
            data: v.data.as_ptr(),
            namelen: n.len() as u32,
            type_: v.ty,
            len: v.data.len() as u32,
            pad: 0,
        })
        .collect();
    let ki = KeyIn {
        serial: key.serial,
        modif: key.modif,
        name: name.as_ptr(),
        class: class.as_ptr(),
        subs: subs.as_ptr(),
        vals: vals.as_ptr(),
        namelen: name.len() as u32,
        classlen: class.len() as u32,
        nsub: subs.len() as u32,
        nval: vals.len() as u32,
        content: content as u32,
        pathlen: path.len() as u32,
        path: path.as_ptr(),
    };
    // SAFETY: all pointers live for this call.
    assert!(unsafe { w.publish(&ki) });
}

fn rand_name(rng: &mut Rng) -> Vec<u16> {
    const ALPHA: &[u16] = &[
        0x61, 0x41, 0x62, 0x42, 0x63, 0x5f, 0xe9, 0xc9, 0x430, 0x410, 0x31, 0x7a,
    ];
    let n = rng.below(4) + if rng.below(5) == 0 { 0 } else { 1 };
    (0..n).map(|_| ALPHA[rng.below(ALPHA.len())]).collect()
}

fn reply_of(c: &RegCall, buf: &[u8]) -> Reply {
    Reply {
        error: c.error,
        type_: c.type_,
        total: c.total,
        namelen: c.namelen_out,
        subkeys: c.subkeys,
        max_subkey: c.max_subkey,
        max_class: c.max_class,
        values: c.values,
        max_value: c.max_value,
        max_data: c.max_data,
        modif: c.modif,
        data: buf[..c.reply_size as usize].to_vec(),
    }
}

#[test]
fn mirror_matches_model() {
    for seed in 1..=6u64 {
        run(seed, 6000);
    }
}

fn run(seed: u64, steps: usize) {
    let mut rng = Rng(seed.wrapping_mul(0x2545_f491_4f6c_dd1d) | 1);
    let map = mapping();
    let cm = casemap();
    // SAFETY: fresh zeroed mapping of TOTAL_SIZE.
    let mut w = unsafe { Writer::init(map.0, TOTAL_SIZE, 1234, &cm, 1) }.unwrap();
    let r = Reader::new(
        View {
            base: map.0,
            size: TOTAL_SIZE,
        },
        1234,
    )
    .unwrap();
    assert!(
        Reader::new(
            View {
                base: map.0,
                size: TOTAL_SIZE
            },
            999
        )
        .is_none(),
        "another server's mirror"
    );
    let mut m = Model {
        map: cm.clone(),
        keys: vec![],
        serial: 1,
        time: 100,
    };
    m.keys.push(Key {
        serial: 1,
        name: vec![0x52],
        class: vec![],
        modif: 1,
        subkeys: vec![],
        values: vec![],
        parent: None,
        deleted: false,
    });
    // open handles: (pid, handle index) -> (key, access)
    let pids = [8u32, 0x1c, 0x24];
    let mut handles: Vec<(u32, u32, usize, u32)> = vec![];
    let (mut served, mut total) = (0usize, 0usize);
    let invalidate = |w: &mut Writer, m: &Model, k: usize| {
        w.invalidate(m.keys[k].serial);
        if let Some(p) = m.keys[k].parent {
            w.invalidate(m.keys[p].serial);
        }
    };
    for _ in 0..steps {
        let live: Vec<usize> = (0..m.keys.len()).filter(|&k| !m.keys[k].deleted).collect();
        let k = live[rng.below(live.len())];
        match rng.below(12) {
            0 | 1 => {
                let class = if rng.below(4) == 0 {
                    rand_name(&mut rng)
                } else {
                    vec![]
                };
                if let Some(c) = m.create(k, rand_name(&mut rng), class) {
                    invalidate(&mut w, &m, c); // the parent's subkeys and time changed
                }
            }
            2 | 3 => {
                let len = [0, 1, 4, 7, 300][rng.below(5)];
                let data: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
                m.set_value(k, rand_name(&mut rng), rng.below(12) as u32, data);
                invalidate(&mut w, &m, k);
            }
            4 => {
                // delete a leaf key without handles
                if k != 0 && m.keys[k].subkeys.is_empty() && !handles.iter().any(|h| h.2 == k) {
                    invalidate(&mut w, &m, k);
                    let p = m.keys[k].parent.unwrap();
                    m.keys[p].subkeys.retain(|&s| s != k);
                    m.keys[p].modif = m.tick();
                    m.keys[k].deleted = true;
                }
            }
            5 | 6 => {
                // open: the server publishes the key with its content
                let pid = pids[rng.below(pids.len())];
                if handles.len() > 150 {
                    continue;
                }
                let free = (0..256u32)
                    .find(|i| !handles.iter().any(|h| h.0 == pid && h.1 == *i))
                    .unwrap();
                let access = [0x20019u32, 0xf003f, 0x1, 0x8, 0x2][rng.below(5)];
                handles.push((pid, free, k, access));
                w.shadow(pid, free, m.keys[k].serial, access);
                if !w.has(m.keys[k].serial, true) {
                    publish(&mut w, &m, k, true);
                }
            }
            7 => {
                if !handles.is_empty() {
                    let h = handles.swap_remove(rng.below(handles.len()));
                    w.shadow(h.0, h.1, 0, 0);
                }
            }
            8 if rng.below(40) == 0 => w.reset(),
            8 if rng.below(20) == 0 => {
                // a process exits: its handles go, its region is reused with a new generation
                let pid = pids[rng.below(pids.len())];
                handles.retain(|h| h.0 != pid);
                w.proc_gone(pid);
            }
            _ => {
                if handles.is_empty() {
                    continue;
                }
                let (pid, idx, key, access) = handles[rng.below(handles.len())];
                let op = [OP_GET_KEY_VALUE, OP_ENUM_KEY, OP_ENUM_KEY_VALUE][rng.below(3)];
                let max = [0u32, 1, 2, 3, 8, 13, 64, 4096][rng.below(8)];
                let mut buf = vec![0xccu8; max as usize];
                let mut c = RegCall::new(op);
                c.pid = pid;
                c.hkey = ((idx + 1) << 2) | rng.below(4) as u32; // tag bits are ignored
                c.reply = buf.as_mut_ptr();
                c.reply_max = max;
                let qname = if !m.keys[key].values.is_empty() && rng.below(2) == 0 {
                    // an existing name in another case
                    let v = &m.keys[key].values[rng.below(m.keys[key].values.len())];
                    v.name
                        .iter()
                        .map(|&ch| {
                            if (0x61..=0x7a).contains(&ch) && rng.below(2) == 0 {
                                ch - 32
                            } else {
                                ch
                            }
                        })
                        .collect()
                } else {
                    rand_name(&mut rng)
                };
                let qb = bytes(&qname);
                c.name = qb.as_ptr();
                c.namelen = qb.len() as u32;
                c.index = if op == OP_ENUM_KEY && rng.below(3) == 0 {
                    -1
                } else {
                    rng.below(6) as i32 - 1
                };
                c.info_class = if op == OP_ENUM_KEY {
                    [KEY_BASIC, KEY_NODE, KEY_FULL, KEY_CACHED, KEY_NAME, 9][rng.below(6)]
                } else {
                    rng.below(4) as i32
                };
                total += 1;
                let need = match op {
                    OP_ENUM_KEY if c.index == -1 => 0,
                    OP_ENUM_KEY => KEY_ENUMERATE_SUB_KEYS,
                    _ => KEY_QUERY_VALUE,
                };
                let want = match op {
                    OP_GET_KEY_VALUE => m.get_value(key, &qname, max),
                    OP_ENUM_KEY => m.enum_key(key, c.index, c.info_class, max),
                    _ => m.enum_value(key, c.index, c.info_class, max),
                };
                if r.serve(&mut c) {
                    served += 1;
                    assert_eq!(
                        access & need,
                        need,
                        "served without the access the server checks"
                    );
                    assert_eq!(
                        reply_of(&c, &buf),
                        want,
                        "seed {seed} op {op} class {} index {} max {max}",
                        c.info_class,
                        c.index
                    );
                } else {
                    // the server answers and publishes what it read (lazily, as patch 0040 does)
                    if access & need == need && !w.has(m.keys[key].serial, true) {
                        publish(&mut w, &m, key, true);
                    }
                    if op == OP_ENUM_KEY
                        && c.index >= 0
                        && (c.index as usize) < m.keys[key].subkeys.len()
                    {
                        let ch = m.keys[key].subkeys[c.index as usize];
                        if !w.has(m.keys[ch].serial, false) {
                            publish(&mut w, &m, ch, false);
                        }
                    }
                }
            }
        }
    }
    assert!(
        served * 4 > total,
        "seed {seed}: only {served} of {total} reads served"
    );
}

#[test]
fn shadow_regions_and_generations() {
    let map = mapping();
    let cm = casemap();
    // SAFETY: fresh mapping.
    let mut w = unsafe { Writer::init(map.0, TOTAL_SIZE, 7, &cm, 1) }.unwrap();
    let r = Reader::new(
        View {
            base: map.0,
            size: TOTAL_SIZE,
        },
        7,
    )
    .unwrap();
    let key = KeyIn {
        serial: 42,
        modif: 5,
        name: K16.as_ptr(),
        class: core::ptr::null(),
        subs: core::ptr::null(),
        vals: core::ptr::null(),
        namelen: 2,
        classlen: 0,
        nsub: 0,
        nval: 0,
        content: 1,
        pathlen: 0,
        path: core::ptr::null(),
    };
    // SAFETY: valid pointers.
    assert!(unsafe { w.publish(&key) });
    let q = |r: &Reader, pid: u32, h: u32| {
        let mut c = RegCall::new(OP_ENUM_KEY);
        c.pid = pid;
        c.hkey = h;
        c.index = -1;
        c.info_class = KEY_CACHED;
        r.serve(&mut c)
    };
    // every region in use, then more processes than regions: those get no fast path
    for pid in 1..=(REGIONS as u32 + 10) {
        w.shadow(pid * 4, 0, 42, 0x20019);
    }
    assert!(q(&r, 4, 4));
    assert!(!q(&r, (REGIONS as u32 + 5) * 4, 4));
    assert!(!q(&r, 4, 8), "handle 8 was never a key");
    assert!(
        !q(&r, 4, 0) && !q(&r, 4, 3),
        "handle values below 4 are not table handles"
    );
    assert!(
        !q(&r, 4, (REGION_ENTRIES as u32 + 1) * 4),
        "beyond the shadow"
    );
    w.shadow(4, 0, 0, 0);
    assert!(!q(&r, 4, 4), "closed");
    // a process exits; a new process gets its region: its entries start empty
    w.proc_gone(8);
    w.shadow(10_000, 5, 42, 0x20019);
    assert!(!q(&r, 8, 4));
    let r2 = Reader::new(
        View {
            base: map.0,
            size: TOTAL_SIZE,
        },
        7,
    )
    .unwrap();
    assert!(
        !q(&r2, 10_000, 4),
        "the previous owner's entry must not show through"
    );
    assert!(q(&r2, 10_000, 24));
    // a new epoch hides every record; handles stay
    w.reset();
    assert!(!q(&r2, 10_000, 24));
    // SAFETY: valid pointers.
    assert!(unsafe { w.publish(&key) });
    assert!(q(&r2, 10_000, 24));
    let (live, _, resets, published) = w.stats();
    assert_eq!((live, resets, published), (1, 1, 2));
}

#[test]
fn index_full_and_heap_full_start_new_epochs() {
    let map = mapping();
    let cm = casemap();
    // SAFETY: fresh mapping.
    let mut w = unsafe { Writer::init(map.0, TOTAL_SIZE, 7, &cm, 1) }.unwrap();
    let big = vec![7u8; 900_000];
    let v = ValueIn {
        name: V16.as_ptr(),
        data: big.as_ptr(),
        namelen: 2,
        type_: 3,
        len: big.len() as u32,
        pad: 0,
    };
    let mut k = KeyIn {
        serial: 1,
        modif: 0,
        name: K16.as_ptr(),
        class: core::ptr::null(),
        subs: core::ptr::null(),
        vals: &v,
        namelen: 2,
        classlen: 0,
        nsub: 0,
        nval: 1,
        content: 1,
        pathlen: 0,
        path: core::ptr::null(),
    };
    for s in 1..200u64 {
        k.serial = s;
        // SAFETY: valid pointers.
        assert!(unsafe { w.publish(&k) });
    }
    assert!(w.stats().2 >= 2, "64 MB of 900 KB records needs new epochs");
    assert!(w.has(199, true) && !w.has(1, true));
    k.nval = 0;
    for s in 1000..(1000 + INDEX_SLOTS as u64) {
        k.serial = s;
        // SAFETY: valid pointers.
        assert!(unsafe { w.publish(&k) });
    }
    assert!(w.has(1000 + INDEX_SLOTS as u64 - 1, false));
    // too big for a record: not published, an older record of the key is dropped
    let huge = vec![0u8; RECORD_MAX + 1];
    let hv = ValueIn {
        name: V16.as_ptr(),
        data: huge.as_ptr(),
        namelen: 2,
        type_: 3,
        len: huge.len() as u32,
        pad: 0,
    };
    k.serial = 1000 + INDEX_SLOTS as u64 - 1;
    k.vals = &hv;
    k.nval = 1;
    // SAFETY: valid pointers.
    assert!(!unsafe { w.publish(&k) });
    assert!(!w.has(k.serial, false));
}

#[test]
fn corrupt_mappings_are_misses() {
    let map = mapping();
    let cm = casemap();
    // SAFETY: fresh mapping.
    let mut w = unsafe { Writer::init(map.0, TOTAL_SIZE, 7, &cm, 1) }.unwrap();
    let vals = [ValueIn {
        name: A16.as_ptr(),
        data: b"xyz".as_ptr(),
        namelen: 2,
        type_: 1,
        len: 3,
        pad: 0,
    }];
    let k = KeyIn {
        serial: 9,
        modif: 0,
        name: K16.as_ptr(),
        class: core::ptr::null(),
        subs: core::ptr::null(),
        vals: vals.as_ptr(),
        namelen: 2,
        classlen: 0,
        nsub: 0,
        nval: 1,
        content: 1,
        pathlen: 0,
        path: core::ptr::null(),
    };
    // SAFETY: valid pointers.
    assert!(unsafe { w.publish(&k) });
    w.shadow(4, 0, 9, 1);
    let r = Reader::new(
        View {
            base: map.0,
            size: TOTAL_SIZE,
        },
        7,
    )
    .unwrap();
    let mut rng = Rng(77);
    let off = HEAP_OFF;
    let mut buf = [0u8; 64];
    for _ in 0..20_000 {
        // scribble on the record and the index slot, then read: never a crash, never out of range
        let at = off + rng.below(120);
        // SAFETY: inside the mapping.
        unsafe { *map.0.add(at) = rng.next() as u8 };
        let mut c = RegCall::new([OP_GET_KEY_VALUE, OP_ENUM_KEY, OP_ENUM_KEY_VALUE][rng.below(3)]);
        c.pid = 4;
        c.hkey = 4;
        c.name = A16.as_ptr();
        c.namelen = 2;
        c.reply = buf.as_mut_ptr();
        c.reply_max = buf.len() as u32;
        c.index = -1;
        c.info_class = 2;
        if r.serve(&mut c) {
            assert!(c.reply_size <= c.reply_max);
        }
    }
}
