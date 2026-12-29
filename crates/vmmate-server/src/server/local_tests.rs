// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! Local opens (docs/designs/registry.md): every open the mirror answers must be the open the
//! server would have answered at that moment (status, key, access), on random trees and random
//! names, between random changes; local handles read like server handles; adoption, deleted
//! keys and inheritance follow the server's rules.
//!
//! The local handle table (local.rs) is one per process, so everything that uses it is in one
//! test function.

use super::reg::*;
use crate::layout::{self, TOTAL_SIZE, View};
use crate::local;
use crate::proto::*;
use vmmate_server::reader::{self as rdr, Reader, RegCall};

const T0: i64 = 133_000_000_000_000_000;
/// The calls below are a WoW64 process's (server `Ctx::wow64`, reader `RC_WOW64`).
static WOW: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
fn wow() -> bool {
    WOW.load(std::sync::atomic::Ordering::Relaxed)
}
const PID: u32 = 0x40;

fn ascii_casemap() -> Vec<u16> {
    let mut m = vec![0u16; 256];
    let zero_l2 = m.len();
    m.extend(std::iter::repeat_n(0u16, 16));
    let l2_0 = m.len();
    m.extend(std::iter::repeat_n(0u16, 16));
    let zero_l3 = m.len();
    m.extend(std::iter::repeat_n(0u16, 16));
    for e in m.iter_mut().take(256) {
        *e = zero_l2 as u16;
    }
    m[0] = l2_0 as u16;
    for i in 0..16 {
        m[zero_l2 + i] = zero_l3 as u16;
        m[l2_0 + i] = zero_l3 as u16;
    }
    for hi in [4usize, 5] {
        let l3 = m.len();
        m.extend(std::iter::repeat_n(0u16, 16));
        for lo in 0..16 {
            let c = (hi << 4) | lo;
            if (b'A' as usize..=b'Z' as usize).contains(&c) {
                m[l3 + lo] = 32;
            }
        }
        m[l2_0 + hi] = l3 as u16;
    }
    m
}

struct Env {
    reg: Reg,
    rd: Reader,
    _buf: Vec<u64>,
}

fn env() -> Env {
    let mut r = Reg::new(ascii_casemap(), T0);
    let d = std::env::temp_dir().join(format!("vmm-local-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&d);
    r.init_registry(
        &d,
        &w("User\\S-1-5-21-0-0-0-1000"),
        &[0x8664, 0x14c],
        PrefixType::B64,
    );
    let mut buf = vec![0u64; TOTAL_SIZE / 8];
    // SAFETY: TOTAL_SIZE bytes that outlive the writer (kept in Env, dropped after reg).
    let m = unsafe {
        crate::writer::Writer::init(buf.as_mut_ptr().cast(), TOTAL_SIZE, T0, &ascii_casemap(), 1)
    }
    .unwrap();
    r.mirror = Some(m);
    r.vmm_root(true);
    let rd = Reader::new(
        View {
            base: buf.as_mut_ptr().cast(),
            size: TOTAL_SIZE,
        },
        T0,
    )
    .unwrap();
    Env {
        reg: r,
        rd,
        _buf: buf,
    }
}

fn call(r: &mut Reg, op: u32, fields: &[(usize, u32)], data: &[u8]) -> (u32, [u8; 64], Vec<u8>) {
    let mut req = [0u8; 64];
    for &(o, v) in fields {
        req[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    let ctx = Ctx {
        pid: PID,
        wow64: wow(),
        token: None,
        reply_max: 4096,
    };
    let mut rep = Reply::default();
    let f = r.dispatch(op, &ctx, &req, data, &[], &mut rep);
    (u32::from_le_bytes(f[0..4].try_into().unwrap()), f, rep.data)
}

fn g32(f: &[u8; 64], o: usize) -> u32 {
    u32::from_le_bytes(f[o..o + 4].try_into().unwrap())
}

fn objattr(rootdir: u32, name: &str) -> Vec<u8> {
    let n = u16s_bytes(&w(name));
    let mut v = Vec::new();
    for x in [
        rootdir,
        OBJ_CASE_INSENSITIVE | OBJ_OPENIF,
        0,
        n.len() as u32,
    ] {
        v.extend_from_slice(&x.to_le_bytes());
    }
    v.extend_from_slice(&n);
    while v.len() % 4 != 0 {
        v.push(0);
    }
    v
}

fn srv_open(r: &mut Reg, parent: u32, name: &str, access: u32) -> (u32, u32) {
    let (st, f, _) = call(
        r,
        OP_OPEN_KEY,
        &[(12, parent), (16, access), (20, OBJ_CASE_INSENSITIVE)],
        &u16s_bytes(&w(name)),
    );
    (st, g32(&f, 8))
}

fn srv_close(r: &mut Reg, h: u32) -> u32 {
    call(r, OP_CLOSE_HANDLE, &[(12, h)], &[]).0
}

/// Create `name` and the keys above it; the last one's handle.
fn create(r: &mut Reg, name: &str) -> u32 {
    let parts: Vec<&str> = name.split('\\').filter(|p| !p.is_empty()).collect();
    let mut h = 0;
    for i in 1..=parts.len() {
        if h != 0 {
            srv_close(r, h);
        }
        let p = format!("\\{}", parts[..i].join("\\"));
        let (st, f, _) = call(r, OP_CREATE_KEY, &[(12, KEY_ALL_ACCESS)], &objattr(0, &p));
        assert!(
            st == 0 || st == STATUS_OBJECT_NAME_EXISTS,
            "create {p}: {st:x}"
        );
        h = g32(&f, 8);
    }
    h
}

/// (status, handle) of a local open, `None` for a miss.
fn loc_open(e: &Env, parent: u32, name: &str, access: u32) -> Option<(u32, u32)> {
    loc_call(
        e,
        rdr::OP_OPEN_KEY,
        OBJ_CASE_INSENSITIVE,
        parent,
        name,
        access,
    )
}

/// A local `create_key` (of a key that exists).
fn loc_create(e: &Env, parent: u32, name: &str, access: u32) -> Option<(u32, u32)> {
    loc_call(
        e,
        rdr::OP_CREATE_KEY,
        OBJ_CASE_INSENSITIVE | OBJ_OPENIF,
        parent,
        name,
        access,
    )
}

fn loc_call(
    e: &Env,
    op: u32,
    attr: u32,
    parent: u32,
    name: &str,
    access: u32,
) -> Option<(u32, u32)> {
    let n = u16s_bytes(&w(name));
    let mut c = RegCall::new(op);
    c.hkey = parent;
    c.name = n.as_ptr();
    c.namelen = n.len() as u32;
    c.index = access as i32;
    c.info_class = attr as i32;
    c.pid = PID;
    if wow() {
        c.pad = rdr::RC_WOW64;
    }
    e.rd.serve(&mut c).then_some((c.error, c.total))
}

fn srv_create(r: &mut Reg, parent: u32, name: &str, access: u32) -> (u32, u32) {
    let (st, f, _) = call(r, OP_CREATE_KEY, &[(12, access)], &objattr(parent, name));
    (st, g32(&f, 8))
}

fn loc_get(e: &Env, h: u32, name: &str) -> Option<(u32, Vec<u8>)> {
    let n = u16s_bytes(&w(name));
    let mut out = vec![0u8; 4096];
    let mut c = RegCall::new(rdr::OP_GET_KEY_VALUE);
    c.hkey = h;
    c.name = n.as_ptr();
    c.namelen = n.len() as u32;
    c.reply = out.as_mut_ptr();
    c.reply_max = 4096;
    c.pid = PID;
    if !e.rd.serve(&mut c) {
        return None;
    }
    out.truncate(c.reply_size as usize);
    Some((c.error, out))
}

fn loc_close(e: &Env, h: u32) -> bool {
    let mut c = RegCall::new(rdr::OP_CLOSE);
    c.hkey = h;
    c.pid = PID;
    e.rd.serve(&mut c)
}

fn entry(r: &Reg, h: u32) -> HEntry {
    let i = native_index(h).unwrap();
    let p = &r.procs[&PID];
    match i.checked_sub(local::LOCAL_BASE) {
        Some(l) => p.local[l as usize].unwrap(),
        None => p.handles[i as usize].unwrap(),
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[(self.next() % v.len() as u64) as usize]
    }
}

const NAMES: &[&str] = &["a", "B", "ab", "Ab", "aB0", "b", "c", "Zz", "a-b", "x y"];
const ACCESS: &[u32] = &[
    KEY_QUERY_VALUE,
    KEY_ENUMERATE_SUB_KEYS,
    0x20019, // KEY_READ
    KEY_ALL_ACCESS,
    KEY_SET_VALUE,
    0x0200_0000, // MAXIMUM_ALLOWED
    0x8000_0000, // GENERIC_READ
    0,
    KEY_WOW64_32KEY | KEY_QUERY_VALUE,
];

fn rand_path(rng: &mut Rng) -> String {
    let depth = 1 + rng.next() % 4;
    let mut s = String::new();
    for i in 0..depth {
        if i > 0 {
            s.push('\\');
            if rng.next().is_multiple_of(16) {
                s.push('\\');
            }
        }
        let n = *rng.pick(NAMES);
        if rng.next().is_multiple_of(4) {
            s.push_str(&n.to_uppercase());
        } else {
            s.push_str(n);
        }
    }
    if rng.next().is_multiple_of(16) {
        s.push('\\');
    }
    s
}

#[test]
fn local_opens_match_the_server() {
    let mut e = env();
    let base = "\\Registry\\Machine\\Software\\T";
    create(&mut e.reg, base);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..300 {
        let p = format!("{base}\\{}", rand_path(&mut rng));
        let h = create(&mut e.reg, &p);
        srv_close(&mut e.reg, h);
    }
    // a parent handle from the server (shadowed in the mirror)
    let (st, top) = srv_open(&mut e.reg, 0, base, 0x20019);
    assert_eq!(st, 0);
    let (mut hits, mut misses, mut nf, mut ncreate) = (0u32, 0u32, 0u32, 0u32);
    for step in 0..20000 {
        match rng.next() % 10 {
            0 => {
                // a change: create, delete, or set a value
                let p = format!("{base}\\{}", rand_path(&mut rng));
                match rng.next() % 3 {
                    0 => {
                        let h = create(&mut e.reg, &p);
                        srv_close(&mut e.reg, h);
                    }
                    1 => {
                        let (st, h) = srv_open(&mut e.reg, 0, &p, KEY_ALL_ACCESS);
                        if st == 0 {
                            call(&mut e.reg, OP_DELETE_KEY, &[(12, h)], &[]);
                            srv_close(&mut e.reg, h);
                        }
                    }
                    _ => {
                        let (st, h) = srv_open(&mut e.reg, 0, &p, KEY_ALL_ACCESS);
                        if st == 0 {
                            let mut d = u16s_bytes(&w("v"));
                            let nl = d.len() as u32;
                            d.extend_from_slice(&(step as u32).to_le_bytes());
                            call(
                                &mut e.reg,
                                OP_SET_KEY_VALUE,
                                &[(12, h), (16, 4), (20, nl)],
                                &d,
                            );
                            srv_close(&mut e.reg, h);
                        }
                    }
                }
            }
            _ => {
                let rel = rand_path(&mut rng);
                let (parent, name) = if rng.next().is_multiple_of(3) {
                    let pre = if rng.next().is_multiple_of(2) {
                        "\\REGISTRY\\MACHINE\\software\\t"
                    } else {
                        base
                    };
                    (0, format!("{pre}\\{rel}"))
                } else {
                    (top, rel)
                };
                let access = *rng.pick(ACCESS);
                let creating = rng.next().is_multiple_of(4);
                let (loc, (sst, sh)) = if creating {
                    let l = loc_create(&e, parent, &name, access);
                    (l, srv_create(&mut e.reg, parent, &name, access))
                } else {
                    let l = loc_open(&e, parent, &name, access);
                    (l, srv_open(&mut e.reg, parent, &name, access))
                };
                if creating && loc.is_some() {
                    ncreate += 1;
                }
                match loc {
                    None => misses += 1,
                    Some((lst, lh)) => {
                        hits += 1;
                        assert_eq!(lst, sst, "step {step}: open {name:?} access {access:x}");
                        if lst == 0 || lst == STATUS_OBJECT_NAME_EXISTS {
                            let li = local::get(lh).unwrap();
                            let se = entry(&e.reg, sh);
                            assert_eq!(li.serial, e.reg.k(se.key).serial, "{name:?}");
                            assert_eq!(li.keyid, se.key);
                            assert_eq!(li.access, se.access, "{name:?} {access:x}");
                            // reads through the local handle are the server's
                            if access & KEY_QUERY_VALUE != 0 {
                                let mut srv = call(
                                    &mut e.reg,
                                    OP_GET_KEY_VALUE,
                                    &[(12, sh)],
                                    &u16s_bytes(&w("v")),
                                );
                                if let Some((ls, ld)) = loc_get(&e, lh, "v") {
                                    assert_eq!(ls, srv.0);
                                    srv.2.truncate(4096);
                                    assert_eq!(ld, srv.2);
                                }
                            }
                            assert!(loc_close(&e, lh));
                        } else {
                            nf += 1;
                        }
                    }
                }
                if sh != 0 {
                    srv_close(&mut e.reg, sh);
                }
            }
        }
    }
    eprintln!("local opens: {hits} served ({nf} not found, {ncreate} creates), {misses} missed");
    assert!(ncreate > 100);
    assert!(hits > misses, "{hits} served, {misses} missed");
    assert!(nf > 100);

    // ---- WoW64: the 32-bit view (registry.md increment 2) ----
    wow_view_matches_the_server(&mut e, &mut rng);

    // ---- adoption ----
    let p = format!("{base}\\adopt\\me");
    let h = create(&mut e.reg, &p);
    srv_close(&mut e.reg, h);
    let (_, h) = srv_open(&mut e.reg, 0, &p, KEY_ALL_ACCESS); // publishes the walk
    srv_close(&mut e.reg, h);
    let (st, lh) = loc_open(&e, 0, &p, KEY_ALL_ACCESS).expect("served");
    assert_eq!(st, 0);
    let li = local::get(lh).unwrap();
    // the server does not know it yet
    assert_eq!(
        call(
            &mut e.reg,
            OP_GET_KEY_VALUE,
            &[(12, lh)],
            &u16s_bytes(&w("v"))
        )
        .0,
        STATUS_INVALID_HANDLE
    );
    assert!(local::adopt_begin(lh));
    let adopt = |r: &mut Reg, h: u32, li: &local::Info| {
        call(
            r,
            OP_ADOPT,
            &[
                (12, h),
                (16, li.keyid),
                (20, li.serial as u32),
                (24, (li.serial >> 32) as u32),
                (28, li.access),
                (32, 0),
            ],
            &[],
        )
        .0
    };
    assert_eq!(adopt(&mut e.reg, lh, &li), 0);
    local::adopt_end(lh, true);
    // twice: the slot is taken
    assert_eq!(adopt(&mut e.reg, lh, &li), STATUS_OBJECT_NAME_COLLISION);
    let mut d = u16s_bytes(&w("v"));
    let nl = d.len() as u32;
    d.extend_from_slice(&7u32.to_le_bytes());
    assert_eq!(
        call(
            &mut e.reg,
            OP_SET_KEY_VALUE,
            &[(12, lh), (16, 4), (20, nl)],
            &d
        )
        .0,
        0
    );
    // the record went with the change, then the server's read published it again
    let srv = call(
        &mut e.reg,
        OP_GET_KEY_VALUE,
        &[(12, lh)],
        &u16s_bytes(&w("v")),
    );
    assert_eq!(srv.0, 0);
    assert_eq!(srv.2, 7u32.to_le_bytes().to_vec());
    assert!(
        loc_get(&e, lh, "v").is_none(),
        "an adopted handle reads through the server"
    );
    assert!(!loc_close(&e, lh), "an adopted handle closes on the server");
    // inheritance of an adopted handle: same value in the child, the child's floor above it
    assert_eq!(
        call(
            &mut e.reg,
            OP_SET_HANDLE_INFO,
            &[(12, lh), (16, 1), (20, 1)],
            &[]
        )
        .0,
        0
    );
    let child = 0x80;
    e.reg.inherit(PID, child, None);
    assert!(
        e.reg.procs[&child].local[native_index(lh).unwrap() as usize - local::LOCAL_BASE as usize]
            .is_some()
    );
    assert_eq!(
        e.rd.local_floor(child),
        native_index(lh).unwrap() - local::LOCAL_BASE + 1
    );
    e.reg.process_gone(child);
    assert_eq!(srv_close(&mut e.reg, lh), 0);
    local::closed(lh);
    assert!(local::get(lh).is_none());

    // a key deleted under a local handle: the adoption says so. (The write above dropped the
    // key's and its parent's records and published them again before its reply: the open is
    // local right away.)
    let (st, lh) = loc_open(&e, 0, &p, 0x20019).expect("served after a write");
    assert_eq!(st, 0);
    let li = local::get(lh).unwrap();
    let (_, dh) = srv_open(&mut e.reg, 0, &p, KEY_ALL_ACCESS);
    assert_eq!(call(&mut e.reg, OP_DELETE_KEY, &[(12, dh)], &[]).0, 0);
    srv_close(&mut e.reg, dh);
    assert!(loc_get(&e, lh, "v").is_none(), "its record is gone");
    assert!(local::adopt_begin(lh));
    let keys = e.reg.key_count();
    assert_eq!(
        adopt(&mut e.reg, lh, &li),
        0,
        "a handle to a deleted key, as Wine's"
    );
    local::adopt_end(lh, true);
    // Wine's order: the handle's access first, then the key's state
    let mut d = u16s_bytes(&w("v"));
    let nl = d.len() as u32;
    d.extend_from_slice(&7u32.to_le_bytes());
    assert_eq!(
        call(
            &mut e.reg,
            OP_SET_KEY_VALUE,
            &[(12, lh), (16, 4), (20, nl)],
            &d
        )
        .0,
        STATUS_ACCESS_DENIED
    );
    assert_eq!(
        call(
            &mut e.reg,
            OP_GET_KEY_VALUE,
            &[(12, lh)],
            &u16s_bytes(&w("v"))
        )
        .0,
        STATUS_KEY_DELETED
    );
    assert_eq!(srv_close(&mut e.reg, lh), 0);
    local::closed(lh);
    assert_eq!(e.reg.key_count(), keys, "the stand-in went with its handle");
    // and the open is answered "not found" locally (the parent's record was published again
    // after the delete)
    assert_eq!(
        loc_open(&e, 0, &p, 0x20019),
        Some((STATUS_OBJECT_NAME_NOT_FOUND, 0))
    );

    // ---- review fixes (reg-v1b) ----
    // 1. refused adoptions of a stale (keyid, serial) allocate nothing: a guest looping on them
    // must not grow the key table
    let stale = |h: u32, access: u32| {
        [
            (12, h),
            (16, 0x7fff_fff0),
            (20, 0x1234),
            (24, 0),
            (28, access),
            (32, 0),
        ]
    };
    let keys = e.reg.key_count();
    let (h1, h2) = (local::handle_of(5000), local::handle_of(5001));
    assert_eq!(call(&mut e.reg, OP_ADOPT, &stale(h1, 0x20019), &[]).0, 0);
    assert_eq!(e.reg.key_count(), keys + 1, "the deleted-key stand-in");
    for _ in 0..10_000 {
        assert_eq!(
            call(&mut e.reg, OP_ADOPT, &stale(h1, 0x20019), &[]).0,
            STATUS_OBJECT_NAME_COLLISION
        );
        assert_eq!(
            call(&mut e.reg, OP_ADOPT, &stale(h2, 0), &[]).0,
            STATUS_ACCESS_DENIED
        );
        assert_eq!(
            call(&mut e.reg, OP_ADOPT, &stale(0x10, 0x20019), &[]).0,
            STATUS_INVALID_HANDLE
        );
    }
    assert_eq!(e.reg.key_count(), keys + 1, "no key per refused adoption");
    assert_eq!(srv_close(&mut e.reg, h1), 0);
    assert_eq!(e.reg.key_count(), keys);

    // 4. an open the access check refuses publishes nothing, and a walk never publishes a key
    // with a security descriptor (so no local open goes through it)
    let sdp = format!("{base}\\sdkey");
    let sdc = format!("{sdp}\\child");
    let h = create(&mut e.reg, &sdc);
    srv_close(&mut e.reg, h);
    let (_, h) = srv_open(&mut e.reg, 0, &sdp, 0x20019);
    let sdk = entry(&e.reg, h).key;
    srv_close(&mut e.reg, h);
    let (_, h) = srv_open(&mut e.reg, 0, &sdc, 0x20019);
    let childk = entry(&e.reg, h).key;
    srv_close(&mut e.reg, h);
    // (both were published by the plain walks above; a descriptor drops the records)
    e.reg.km(sdk).set_sd(Some(super::sec::key_default_sd()));
    let (sds, cs) = (e.reg.k(sdk).serial, e.reg.k(childk).serial);
    e.reg.mirror.as_mut().unwrap().invalidate(sds);
    e.reg.mirror.as_mut().unwrap().invalidate(cs);
    let denied = Ctx {
        pid: PID,
        wow64: false,
        token: Some(&super::sec::Token::default()),
        reply_max: 4096,
    };
    let mut req = [0u8; 64];
    req[16..20].copy_from_slice(&0x20019u32.to_le_bytes());
    req[20..24].copy_from_slice(&OBJ_CASE_INSENSITIVE.to_le_bytes());
    let mut rep = Reply::default();
    let f = e.reg.dispatch(
        OP_OPEN_KEY,
        &denied,
        &req,
        &u16s_bytes(&w(&sdp)),
        &[],
        &mut rep,
    );
    assert_eq!(g32(&f, 0), STATUS_ACCESS_DENIED);
    let m = e.reg.mirror.as_ref().unwrap();
    assert!(
        !m.has(sds, false),
        "a refused open published the protected key"
    );
    // re-review item 2: a caller the descriptor admits opens it, and still its content is not
    // published (the image is every process's)
    // (the default descriptor without its DACL: an unprotected object, everyone)
    let mut open_sd = super::sec::key_default_sd();
    open_sd[0] &= !(super::sec::SE_DACL_PRESENT as u8);
    e.reg.km(sdk).set_sd(Some(open_sd));
    let mut rep = Reply::default();
    let f = e.reg.dispatch(
        OP_OPEN_KEY,
        &denied,
        &req,
        &u16s_bytes(&w(&sdp)),
        &[],
        &mut rep,
    );
    assert_eq!(g32(&f, 0), 0, "admitted");
    assert_ne!(g32(&f, 8), 0);
    assert!(
        !e.reg.mirror.as_ref().unwrap().has(sds, true),
        "content of a key with a descriptor"
    );
    srv_close(&mut e.reg, g32(&f, 8));
    // the child (no descriptor of its own) opens; its walk stops at the protected key
    let (st, h) = srv_open(&mut e.reg, 0, &sdc, 0x20019);
    assert_eq!(st, 0);
    srv_close(&mut e.reg, h);
    let m = e.reg.mirror.as_ref().unwrap();
    assert!(
        !m.has(sds, false),
        "a walk published a key with a descriptor"
    );
    // (the child itself is its opener's to read: published as any opened key)
    assert!(m.has(cs, true));
    assert!(
        loc_open(&e, 0, &sdc, 0x20019).is_none(),
        "not local below it"
    );

    // 7./2. a refused adoption leaves the handle local; a close frees a local slot too
    let (st, lh) = loc_open(&e, 0, base, 0x20019).expect("served");
    assert_eq!(st, 0);
    assert!(local::adopt_begin(lh));
    local::adopt_end(lh, false);
    assert_eq!(local::get(lh).unwrap().state, local::LOCAL);
    local::closed(lh);
    assert!(local::get(lh).is_none());

    // the kill switch: no local opens
    e.reg.mirror.as_mut().unwrap().set_root(0, 0, false);
    assert!(loc_open(&e, 0, base, 0x20019).is_none());
    let _ = layout::RK_SD;
}

/// Review findings 3 and 2 (reg-v1b): a directory slot reused by a process gets no floor of its
/// predecessor's; a floor that cannot be recorded turns local opens off for every process
/// without a slot.
#[test]
fn local_floor_slot_reuse_and_loss() {
    let mut buf = vec![0u64; TOTAL_SIZE / 8];
    // SAFETY: TOTAL_SIZE bytes that outlive the writer and the reader (dropped at the end).
    let mut m = unsafe {
        crate::writer::Writer::init(buf.as_mut_ptr().cast(), TOTAL_SIZE, T0, &ascii_casemap(), 1)
    }
    .unwrap();
    let rd = Reader::new(
        View {
            base: buf.as_mut_ptr().cast(),
            size: TOTAL_SIZE,
        },
        T0,
    )
    .unwrap();
    assert!(m.set_local_floor(0x99, 7));
    assert_eq!(rd.local_floor(0x99), 7);
    m.proc_gone(0x99);
    m.shadow(0x99, 0, 1, 1); // the same pid again: the tombstoned slot is reused
    assert_eq!(
        rd.local_floor(0x99),
        0,
        "the old floor went with the old process"
    );
    // every region taken: a child's floor cannot be recorded
    let mut pid = 0x1000;
    while m.set_local_floor(pid, 1) {
        pid += 4;
    }
    assert!(pid > 0x1000 + 4 * 500);
    assert_eq!(
        rd.local_floor(pid),
        local::LOCAL_MAX,
        "no local opens for it"
    );
    assert_eq!(
        rd.local_floor(0x7777_0000),
        local::LOCAL_MAX,
        "nor for any process without a slot"
    );
    assert_eq!(
        rd.local_floor(0x1000),
        1,
        "a process with a slot keeps its floor"
    );
    assert!(local::alloc(local::LOCAL_MAX, 1, 1, 1, 0).is_none());
    // re-review item 1: the child gets a slot later (a server handle: its shadow), with the
    // floor that could not be recorded, never 0
    assert!(!m.set_local_floor(pid, 9));
    m.proc_gone(0x1000);
    m.shadow(pid, 0, 1, 1);
    assert_eq!(
        rd.local_floor(pid),
        9,
        "the unrecorded floor is applied with the slot"
    );
    m.proc_gone(pid);
    m.shadow(pid, 0, 1, 1);
    assert_eq!(rd.local_floor(pid), 0, "and goes with the process");
    // (`m` and `rd` go before `buf`, declared first)
}

const WNAMES: &[&str] = &["a", "B", "Wow6432Node", "wow6432node", "c", "CLSID"];
const WACCESS: &[u32] = &[
    0x20019,
    KEY_QUERY_VALUE,
    KEY_WOW64_32KEY | 0x20019,
    KEY_WOW64_64KEY | 0x20019,
    KEY_WOW64_32KEY | KEY_SET_VALUE,
    KEY_SET_VALUE,
    0,
];

fn wrand_path(rng: &mut Rng) -> String {
    let depth = 1 + rng.next() % 4;
    let mut s = String::new();
    for i in 0..depth {
        if i > 0 {
            s.push('\\');
        }
        s.push_str(rng.pick(WNAMES));
    }
    s
}

/// Random opens and creates of a WoW64 process under keys with `Wow6432Node` children (and
/// the shared `Software\Classes\Wow6432Node`), between random changes that also link and
/// unlink `Wow6432Node` keys: every served open is the server's.
fn wow_view_matches_the_server(e: &mut Env, rng: &mut Rng) {
    let bases = [
        "\\Registry\\Machine\\Software\\W",
        "\\Registry\\Machine\\Software\\Classes",
        "\\Registry\\Machine\\Software\\Classes\\Wow6432Node",
    ];
    WOW.store(false, std::sync::atomic::Ordering::Relaxed);
    for _ in 0..200 {
        let b = rng.pick(&bases);
        let p = format!("{b}\\{}", wrand_path(rng));
        let h = create(&mut e.reg, &p);
        srv_close(&mut e.reg, h);
    }
    // parent handles (64-bit opens): the bases and some keys below them
    let mut parents = vec![0u32];
    for b in bases {
        let (st, h) = srv_open(&mut e.reg, 0, b, 0x20019);
        assert_eq!(st, 0, "{b}");
        parents.push(h);
        for sub in ["a", "Wow6432Node", "a\\Wow6432Node", "B\\a"] {
            let (st, h) = srv_open(&mut e.reg, 0, &format!("{b}\\{sub}"), 0x20019);
            if st == 0 {
                parents.push(h);
            }
        }
    }
    let (mut hits, mut misses, mut nf, mut redirected) = (0u32, 0u32, 0u32, 0u32);
    for step in 0..20000 {
        if rng.next().is_multiple_of(12) {
            WOW.store(false, std::sync::atomic::Ordering::Relaxed);
            let b = rng.pick(&bases);
            let p = format!("{b}\\{}", wrand_path(rng));
            if rng.next().is_multiple_of(2) {
                let h = create(&mut e.reg, &p);
                srv_close(&mut e.reg, h);
            } else {
                let (st, h) = srv_open(&mut e.reg, 0, &p, KEY_ALL_ACCESS);
                if st == 0 {
                    // (a key with subkeys is not deleted: Wine's rule)
                    call(&mut e.reg, OP_DELETE_KEY, &[(12, h)], &[]);
                    srv_close(&mut e.reg, h);
                }
            }
            continue;
        }
        WOW.store(true, std::sync::atomic::Ordering::Relaxed);
        let parent = *rng.pick(&parents);
        let rel = wrand_path(rng);
        let name = if parent == 0 {
            format!("{}\\{rel}", rng.pick(&bases))
        } else {
            rel
        };
        let access = *rng.pick(WACCESS);
        let creating = rng.next().is_multiple_of(4);
        let (loc, (sst, sh)) = if creating {
            let l = loc_create(e, parent, &name, access);
            (l, srv_create(&mut e.reg, parent, &name, access))
        } else {
            let l = loc_open(e, parent, &name, access);
            (l, srv_open(&mut e.reg, parent, &name, access))
        };
        match loc {
            None => misses += 1,
            Some((lst, lh)) => {
                hits += 1;
                assert_eq!(
                    lst, sst,
                    "step {step}: wow open {name:?} from {parent:x} access {access:x}"
                );
                if lst == 0 || lst == STATUS_OBJECT_NAME_EXISTS {
                    let li = local::get(lh).unwrap();
                    let se = entry(&e.reg, sh);
                    assert_eq!(
                        li.keyid, se.key,
                        "step {step}: wow open {name:?} access {access:x}"
                    );
                    assert_eq!(li.serial, e.reg.k(se.key).serial);
                    assert_eq!(li.access, se.access);
                    if String::from_utf16_lossy(&e.reg.full_name(se.key)).contains("Wow6432Node") {
                        redirected += 1;
                    }
                    assert!(loc_close(e, lh));
                } else {
                    nf += 1;
                }
            }
        }
        if sh != 0 {
            srv_close(&mut e.reg, sh);
        }
    }
    // the shared key: a subkey missing from Software\Classes\Wow6432Node is the 64-bit one
    WOW.store(false, std::sync::atomic::Ordering::Relaxed);
    let only64 = "\\Registry\\Machine\\Software\\Classes\\Only64";
    let h = create(&mut e.reg, only64);
    srv_close(&mut e.reg, h);
    WOW.store(true, std::sync::atomic::Ordering::Relaxed);
    let (st, sh) = srv_open(&mut e.reg, 0, only64, 0x20019);
    assert_eq!(st, 0);
    let (lst, lh) = loc_open(e, 0, only64, 0x20019).expect("served through the shared key");
    assert_eq!(lst, 0);
    assert_eq!(local::get(lh).unwrap().keyid, entry(&e.reg, sh).key);
    assert!(loc_close(e, lh));
    srv_close(&mut e.reg, sh);
    WOW.store(false, std::sync::atomic::Ordering::Relaxed);
    for h in parents.into_iter().skip(1) {
        srv_close(&mut e.reg, h);
    }
    eprintln!(
        "wow opens: {hits} served ({nf} not found, {redirected} in a 32-bit view), {misses} missed"
    );
    assert!(hits > 2000, "{hits} served, {misses} missed");
    assert!(redirected > 200);
    assert!(nf > 100);
}
