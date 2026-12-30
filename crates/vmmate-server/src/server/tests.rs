// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The registry family's semantics as Wine's server has them (the end-to-end oracle is the
//! regread/regstress engine probes and Wine's own advapi32/ntdll registry tests; these pin the
//! port's rules on the host).

use super::reg::*;
use crate::proto::*;

#[path = "hivefile_tests.rs"]
mod hivefile_tests;

const T0: i64 = 133_000_000_000_000_000;

/// An ASCII-only lower-case table in Wine's three-level layout.
fn ascii_casemap() -> Vec<u16> {
    // level 1: 256 entries -> level 2 offset; level 2: 16 -> level 3 offset; level 3: 16 deltas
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

fn tmpdir() -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!(
        "vmm-srv-test-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::create_dir_all(&d);
    d
}

pub(super) fn new_reg() -> Reg {
    let mut r = Reg::new(ascii_casemap(), T0);
    let d = tmpdir().join("empty");
    let _ = std::fs::create_dir_all(&d);
    r.init_registry(
        &d,
        &w("User\\S-1-5-21-0-0-0-1000"),
        &[0x8664, 0x14c],
        PrefixType::B64,
    );
    r
}

pub(super) fn objattr(rootdir: u32, attributes: u32, name: &str, class: Option<&str>) -> Vec<u8> {
    let n = u16s_bytes(&w(name));
    let mut v = Vec::new();
    for x in [rootdir, attributes, 0, n.len() as u32] {
        v.extend_from_slice(&x.to_le_bytes());
    }
    v.extend_from_slice(&n);
    while v.len() % 4 != 0 {
        v.push(0);
    }
    if let Some(c) = class {
        v.extend_from_slice(&u16s_bytes(&w(c)));
    }
    v
}

struct Call {
    status: u32,
    fixed: [u8; 64],
    rep: Reply,
}

fn call(
    r: &mut Reg,
    pid: u32,
    op: u32,
    fields: &[(usize, u32)],
    data: &[u8],
    extra: &[u8],
) -> Call {
    let mut req = [0u8; 64];
    for &(o, v) in fields {
        req[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    let ctx = Ctx {
        pid,
        wow64: false,
        token: None,
        reply_max: 4096,
    };
    let mut rep = Reply::default();
    let fixed = r.dispatch(op, &ctx, &req, data, extra, &mut rep);
    Call {
        status: u32::from_le_bytes(fixed[0..4].try_into().unwrap()),
        fixed,
        rep,
    }
}

fn g(f: &[u8; 64], o: usize) -> u32 {
    u32::from_le_bytes(f[o..o + 4].try_into().unwrap())
}

const CI: u32 = OBJ_CASE_INSENSITIVE | OBJ_OPENIF;

fn create(r: &mut Reg, pid: u32, root: u32, name: &str, options: u32) -> (u32, u32) {
    let c = call(
        r,
        pid,
        OP_CREATE_KEY,
        &[(12, KEY_ALL_ACCESS), (16, options)],
        &objattr(root, CI, name, None),
        &[],
    );
    (c.status, g(&c.fixed, 8))
}

fn open(r: &mut Reg, pid: u32, parent: u32, name: &str, access: u32, attr: u32) -> (u32, u32) {
    let c = call(
        r,
        pid,
        OP_OPEN_KEY,
        &[(12, parent), (16, access), (20, attr)],
        &u16s_bytes(&w(name)),
        &[],
    );
    (c.status, g(&c.fixed, 8))
}

fn set(r: &mut Reg, pid: u32, h: u32, name: &str, ty: u32, data: &[u8]) -> u32 {
    let mut d = u16s_bytes(&w(name));
    let nl = d.len() as u32;
    d.extend_from_slice(data);
    call(
        r,
        pid,
        OP_SET_KEY_VALUE,
        &[(12, h), (16, ty), (20, nl)],
        &d,
        &[],
    )
    .status
}

fn get(r: &mut Reg, pid: u32, h: u32, name: &str) -> (u32, u32, Vec<u8>) {
    let c = call(
        r,
        pid,
        OP_GET_KEY_VALUE,
        &[(12, h)],
        &u16s_bytes(&w(name)),
        &[],
    );
    (c.status, g(&c.fixed, 8), c.rep.data)
}

#[test]
fn create_open_set_get_delete() {
    let mut r = new_reg();
    let (st, h) = create(&mut r, 8, 0, "\\Registry\\Machine\\Software\\Test", 0);
    assert_eq!(st, 0);
    assert!(is_native_handle(h));
    let (st, h2) = create(&mut r, 8, 0, "\\REGISTRY\\MACHINE\\software\\test", 0);
    assert_eq!(st, STATUS_OBJECT_NAME_EXISTS);
    assert_ne!(h, h2);
    assert_eq!(set(&mut r, 8, h, "Val", REG_SZ, &u16s_bytes(&w("hi\0"))), 0);
    let (st, ty, d) = get(&mut r, 8, h2, "VAL");
    assert_eq!((st, ty), (0, REG_SZ));
    assert_eq!(d, u16s_bytes(&w("hi\0")));
    let (st, _, _) = get(&mut r, 8, h2, "none");
    assert_eq!(st, STATUS_OBJECT_NAME_NOT_FOUND);
    // a path that does not exist past its first missing element
    let (st, _) = open(
        &mut r,
        8,
        0,
        "\\Registry\\Machine\\Nope\\Deeper",
        KEY_READ_TEST,
        OBJ_CASE_INSENSITIVE,
    );
    assert_eq!(st, STATUS_OBJECT_NAME_NOT_FOUND);
    let (st, _) = open(
        &mut r,
        8,
        0,
        "\\Registry\\Machine\\Nope",
        KEY_READ_TEST,
        OBJ_CASE_INSENSITIVE,
    );
    assert_eq!(st, STATUS_OBJECT_NAME_NOT_FOUND);
    // relative opens, trailing backslashes
    let (st, hm) = open(
        &mut r,
        8,
        0,
        "\\Registry\\Machine",
        KEY_READ_TEST,
        OBJ_CASE_INSENSITIVE,
    );
    assert_eq!(st, 0);
    let (st, _) = open(&mut r, 8, hm, "Software\\Test\\\\", KEY_READ_TEST, 0);
    assert_eq!(st, 0);
    let (st, _) = open(&mut r, 8, hm, "\\Software", KEY_READ_TEST, 0);
    assert_eq!(st, STATUS_OBJECT_PATH_SYNTAX_BAD);
    // delete with handles open: further use reports a deleted key
    let c = call(&mut r, 8, OP_DELETE_KEY, &[(12, h)], &[], &[]);
    assert_eq!(c.status, 0);
    let (st, _, _) = get(&mut r, 8, h2, "Val");
    assert_eq!(st, STATUS_KEY_DELETED);
    assert_eq!(
        call(&mut r, 8, OP_CLOSE_HANDLE, &[(12, h)], &[], &[]).status,
        0
    );
    assert_eq!(
        call(&mut r, 8, OP_CLOSE_HANDLE, &[(12, h)], &[], &[]).status,
        STATUS_INVALID_HANDLE
    );
    assert_eq!(
        call(&mut r, 8, OP_CLOSE_HANDLE, &[(12, h2)], &[], &[]).status,
        0
    );
    let (st, _) = open(&mut r, 8, hm, "Software\\Test", KEY_READ_TEST, 0);
    assert_eq!(st, STATUS_OBJECT_NAME_NOT_FOUND);
}

const KEY_READ_TEST: u32 = 0x20019;

#[test]
fn access_is_checked_on_the_handle() {
    let mut r = new_reg();
    let (_, h) = create(&mut r, 8, 0, "\\Registry\\Machine\\Software\\A", 0);
    let (st, hr) = open(
        &mut r,
        8,
        0,
        "\\Registry\\Machine\\Software\\A",
        KEY_QUERY_VALUE,
        CI,
    );
    assert_eq!(st, 0);
    assert_eq!(
        set(&mut r, 8, hr, "x", REG_DWORD, &1u32.to_le_bytes()),
        0xc000_0022
    );
    assert_eq!(set(&mut r, 8, h, "x", REG_DWORD, &1u32.to_le_bytes()), 0);
    // another process cannot use this process's handle
    let (st, _, _) = get(&mut r, 9, h, "x");
    assert_eq!(st, STATUS_INVALID_HANDLE);
}

#[test]
fn symlinks_and_open_link() {
    let mut r = new_reg();
    let (_, t) = create(&mut r, 8, 0, "\\Registry\\Machine\\Software\\Target", 0);
    set(&mut r, 8, t, "v", REG_DWORD, &7u32.to_le_bytes());
    let c = call(
        &mut r,
        8,
        OP_CREATE_KEY,
        &[(12, KEY_ALL_ACCESS), (16, REG_OPTION_CREATE_LINK)],
        &objattr(0, CI, "\\Registry\\Machine\\Software\\Link", None),
        &[],
    );
    assert_eq!(c.status, 0);
    let l = g(&c.fixed, 8);
    let target = u16s_bytes(&w("\\Registry\\Machine\\Software\\Target"));
    assert_eq!(set(&mut r, 8, l, "SymbolicLinkValue", REG_LINK, &target), 0);
    assert_eq!(set(&mut r, 8, l, "other", REG_SZ, &[0, 0]), 0xc000_0022);
    let (st, h) = open(
        &mut r,
        8,
        0,
        "\\Registry\\Machine\\Software\\Link",
        KEY_READ_TEST,
        CI,
    );
    assert_eq!(st, 0);
    assert_eq!(get(&mut r, 8, h, "v").2, 7u32.to_le_bytes());
    let (st, hl) = open(
        &mut r,
        8,
        0,
        "\\Registry\\Machine\\Software\\Link",
        KEY_READ_TEST,
        CI | OBJ_OPENLINK,
    );
    assert_eq!(st, 0);
    assert_eq!(get(&mut r, 8, hl, "v").0, STATUS_OBJECT_NAME_NOT_FOUND);
    // the CurrentControlSet link of a fresh prefix
    let (st, _) = open(
        &mut r,
        8,
        0,
        "\\Registry\\Machine\\System\\CurrentControlSet",
        KEY_READ_TEST,
        CI,
    );
    assert_eq!(st, STATUS_OBJECT_NAME_NOT_FOUND); // ControlSet001 does not exist yet
    assert_eq!(
        create(
            &mut r,
            8,
            0,
            "\\Registry\\Machine\\System\\ControlSet001\\Services",
            0
        )
        .0,
        STATUS_OBJECT_NAME_NOT_FOUND
    );
    create(
        &mut r,
        8,
        0,
        "\\Registry\\Machine\\System\\ControlSet001",
        0,
    );
    create(
        &mut r,
        8,
        0,
        "\\Registry\\Machine\\System\\ControlSet001\\Services",
        0,
    );
    let (st, _) = open(
        &mut r,
        8,
        0,
        "\\Registry\\Machine\\System\\CurrentControlSet\\Services",
        KEY_READ_TEST,
        CI,
    );
    assert_eq!(st, 0);
}

#[test]
fn wow64_redirection() {
    let mut r = new_reg();
    create(
        &mut r,
        8,
        0,
        "\\Registry\\Machine\\Software\\Wow6432Node",
        0,
    );
    let mut req = [0u8; 64];
    req[12..16].copy_from_slice(&KEY_ALL_ACCESS.to_le_bytes());
    let ctx = Ctx {
        pid: 9,
        wow64: true,
        token: None,
        reply_max: 4096,
    };
    let mut rep = Reply::default();
    let f = r.dispatch(
        OP_CREATE_KEY,
        &ctx,
        &req,
        &objattr(0, CI, "\\Registry\\Machine\\Software\\Vendor", None),
        &[],
        &mut rep,
    );
    assert_eq!(g(&f, 0), 0);
    let (st, _) = open(
        &mut r,
        8,
        0,
        "\\Registry\\Machine\\Software\\Wow6432Node\\Vendor",
        KEY_READ_TEST,
        CI,
    );
    assert_eq!(st, 0);
    let (st, _) = open(
        &mut r,
        8,
        0,
        "\\Registry\\Machine\\Software\\Vendor",
        KEY_READ_TEST,
        CI,
    );
    assert_eq!(st, STATUS_OBJECT_NAME_NOT_FOUND);
}

#[test]
fn volatile_children() {
    let mut r = new_reg();
    let (st, v) = create(
        &mut r,
        8,
        0,
        "\\Registry\\Machine\\Software\\Vol",
        REG_OPTION_VOLATILE,
    );
    assert_eq!(st, 0);
    assert_eq!(
        create(&mut r, 8, v, "Child", 0).0,
        STATUS_CHILD_MUST_BE_VOLATILE
    );
    assert_eq!(create(&mut r, 8, v, "Child", REG_OPTION_VOLATILE).0, 0);
}

#[test]
fn notifications_fire_once_and_return_the_event() {
    let mut r = new_reg();
    r.proc_mut(8);
    let (_, h) = create(&mut r, 8, 0, "\\Registry\\Machine\\Software\\N", 0);
    let mut extra = Vec::new();
    for x in [0u32, 77, 0x99] {
        extra.extend_from_slice(&x.to_le_bytes());
    }
    let c = call(
        &mut r,
        8,
        OP_SET_REGISTRY_NOTIFICATION,
        &[(12, h), (20, 1), (24, REG_NOTIFY_CHANGE_LAST_SET)],
        &[],
        &extra,
    );
    assert_eq!(c.status, STATUS_PENDING);
    assert_eq!(r.resets, vec![77]);
    r.resets.clear();
    // a change somewhere else: nothing
    let (_, o) = create(&mut r, 9, 0, "\\Registry\\Machine\\Software\\Other", 0);
    set(&mut r, 9, o, "x", REG_DWORD, &1u32.to_le_bytes());
    assert!(r.signals.is_empty());
    // a value set by another process under the key fires it once
    let (_, sub) = create(&mut r, 9, 0, "\\Registry\\Machine\\Software\\N\\Sub", 0);
    assert!(r.signals.is_empty(), "name change is not in the filter");
    set(&mut r, 9, sub, "x", REG_DWORD, &1u32.to_le_bytes());
    assert_eq!(r.signals, vec![77]);
    assert_eq!(r.procs[&8].pending_close, vec![0x99]);
    r.signals.clear();
    set(&mut r, 9, sub, "x", REG_DWORD, &2u32.to_le_bytes());
    assert!(r.signals.is_empty());
}

#[test]
fn enum_key_classes_and_truncation() {
    let mut r = new_reg();
    let c = call(
        &mut r,
        8,
        OP_CREATE_KEY,
        &[(12, KEY_ALL_ACCESS)],
        &objattr(0, CI, "\\Registry\\Machine\\Software\\E", Some("Cls")),
        &[],
    );
    let h = g(&c.fixed, 8);
    create(&mut r, 8, h, "bb", 0);
    create(&mut r, 8, h, "A", 0);
    set(&mut r, 8, h, "val", REG_BINARY, &[1, 2, 3]);
    let c = call(
        &mut r,
        8,
        OP_ENUM_KEY,
        &[(12, h), (16, 0), (20, KEY_BASIC as u32)],
        &[],
        &[],
    );
    assert_eq!(c.status, 0);
    assert_eq!(c.rep.data, u16s_bytes(&w("A")));
    let c = call(
        &mut r,
        8,
        OP_ENUM_KEY,
        &[(12, h), (16, 2), (20, KEY_BASIC as u32)],
        &[],
        &[],
    );
    assert_eq!(c.status, STATUS_NO_MORE_ENTRIES);
    let c = call(
        &mut r,
        8,
        OP_ENUM_KEY,
        &[(12, h), (16, u32::MAX), (20, KEY_FULL as u32)],
        &[],
        &[],
    );
    assert_eq!(
        (
            g(&c.fixed, 8),
            g(&c.fixed, 12),
            g(&c.fixed, 20),
            g(&c.fixed, 28)
        ),
        (2, 4, 1, 3)
    );
    assert_eq!(c.rep.data, u16s_bytes(&w("Cls")));
    assert_eq!(g(&c.fixed, 44), 0);
    let c = call(
        &mut r,
        8,
        OP_ENUM_KEY,
        &[(12, h), (16, u32::MAX), (20, KEY_NAME as u32)],
        &[],
        &[],
    );
    assert_eq!(
        c.rep.data,
        u16s_bytes(&w("\\REGISTRY\\Machine\\Software\\E"))
    );
}

#[test]
fn rename_and_handle_flags() {
    let mut r = new_reg();
    let (_, p) = create(&mut r, 8, 0, "\\Registry\\Machine\\Software\\P", 0);
    let (_, a) = create(&mut r, 8, p, "zz", 0);
    create(&mut r, 8, p, "mm", 0);
    let c = call(
        &mut r,
        8,
        OP_RENAME_KEY,
        &[(12, a)],
        &u16s_bytes(&w("aa")),
        &[],
    );
    assert_eq!(c.status, 0);
    let c = call(
        &mut r,
        8,
        OP_ENUM_KEY,
        &[(12, p), (16, 0), (20, KEY_BASIC as u32)],
        &[],
        &[],
    );
    assert_eq!(c.rep.data, u16s_bytes(&w("aa")));
    let c = call(
        &mut r,
        8,
        OP_RENAME_KEY,
        &[(12, a)],
        &u16s_bytes(&w("mm")),
        &[],
    );
    assert_eq!(c.status, STATUS_CANNOT_DELETE);
    // protect from close
    let c = call(
        &mut r,
        8,
        OP_SET_HANDLE_INFO,
        &[
            (12, a),
            (16, HANDLE_FLAG_PROTECT_FROM_CLOSE),
            (20, HANDLE_FLAG_PROTECT_FROM_CLOSE),
        ],
        &[],
        &[],
    );
    assert_eq!(c.status, 0);
    assert_eq!(
        call(&mut r, 8, OP_CLOSE_HANDLE, &[(12, a)], &[], &[]).status,
        STATUS_HANDLE_NOT_CLOSABLE
    );
    // duplicate with the same access, then close the source through the duplicate call
    let mut extra = Vec::new();
    for x in [8u32, 8, 0] {
        extra.extend_from_slice(&x.to_le_bytes());
    }
    let c = call(
        &mut r,
        8,
        OP_DUP_HANDLE,
        &[
            (16, p),
            (32, DUPLICATE_SAME_ACCESS | DUPLICATE_CLOSE_SOURCE),
        ],
        &[],
        &extra,
    );
    assert_eq!(c.status, 0);
    assert_eq!(
        g(&c.fixed, 8),
        p,
        "DUPLICATE_CLOSE_SOURCE within a process reuses the handle"
    );
    // inheritance
    let c = call(
        &mut r,
        8,
        OP_SET_HANDLE_INFO,
        &[
            (12, p),
            (16, HANDLE_FLAG_INHERIT),
            (20, HANDLE_FLAG_INHERIT),
        ],
        &[],
        &[],
    );
    assert_eq!(c.status, 0);
    r.inherit(8, 12, None);
    assert_eq!(
        get(&mut r, 12, p, "nothing").0,
        STATUS_OBJECT_NAME_NOT_FOUND
    );
    assert_eq!(get(&mut r, 12, a, "nothing").0, STATUS_INVALID_HANDLE);
    r.process_gone(12);
    assert_eq!(get(&mut r, 12, p, "nothing").0, STATUS_INVALID_HANDLE);
}

#[test]
fn text_format_round_trips_byte_for_byte() {
    let mut r = new_reg();
    let (_, h) = create(&mut r, 8, 0, "\\Registry\\Machine\\Software\\Fmt", 0);
    set(&mut r, 8, h, "", REG_SZ, &u16s_bytes(&w("default\0")));
    set(
        &mut r,
        8,
        h,
        "quote\"back\\slash",
        REG_SZ,
        &u16s_bytes(&w("a\"b\\c\tx\u{e9}1\u{263a}z\u{1}7\0")),
    );
    set(&mut r, 8, h, "dw", REG_DWORD, &0xdead_beefu32.to_le_bytes());
    set(
        &mut r,
        8,
        h,
        "multi",
        REG_MULTI_SZ,
        &u16s_bytes(&w("a\0bb\0\0")),
    );
    set(
        &mut r,
        8,
        h,
        "exp",
        REG_EXPAND_SZ,
        &u16s_bytes(&w("%SystemRoot%\0")),
    );
    set(
        &mut r,
        8,
        h,
        "bin",
        REG_BINARY,
        &(0..200u32).map(|i| (i * 7) as u8).collect::<Vec<u8>>(),
    );
    set(&mut r, 8, h, "odd", 0x20, &[1, 2, 3]);
    set(&mut r, 8, h, "empty", REG_SZ, &[]);
    set(&mut r, 8, h, "unterminated", REG_SZ, &u16s_bytes(&w("abc")));
    let c = call(
        &mut r,
        8,
        OP_CREATE_KEY,
        &[(12, KEY_ALL_ACCESS)],
        &objattr(h, CI, "with [brackets]\\sub", None),
        &[],
    );
    assert_eq!(c.status, STATUS_OBJECT_NAME_NOT_FOUND); // no intermediate keys
    let c = call(
        &mut r,
        8,
        OP_CREATE_KEY,
        &[(12, KEY_ALL_ACCESS)],
        &objattr(h, CI, "with [brackets]", Some("klass")),
        &[],
    );
    assert_eq!(c.status, 0);
    let hklm = r.branches[0].key;
    let text1 = r.save_all_subkeys(hklm);
    let s = String::from_utf8_lossy(&text1);
    assert!(
        s.starts_with(
            "WINE REGISTRY Version 2\n;; All keys relative to REGISTRY\\\\Machine\n\n#arch=win64\n"
        ),
        "{s}"
    );
    assert!(
        s.contains("[Software\\\\Fmt\\\\with \\[brackets\\]]"),
        "{s}"
    );
    assert!(s.contains("\"dw\"=dword:deadbeef\n"));
    assert!(s.contains("\"multi\"=str(7):\"a\\0bb\\0\"\n"));
    assert!(s.contains("\"quote\\\"back\\\\slash\"="));
    // a registry started from that text as its system.reg saves the same bytes, except
    // Wine's quirk of keeping the class's terminator (parse_strW counts it)
    let d = tmpdir().join("rt");
    let _ = std::fs::create_dir_all(&d);
    std::fs::write(d.join("system.reg"), &text1).unwrap();
    let mut r2 = Reg::new(ascii_casemap(), T0);
    r2.init_registry(
        &d,
        &w("User\\S-1-5-21-0-0-0-1000"),
        &[0x8664, 0x14c],
        PrefixType::B64,
    );
    assert!(r2.branches[0].loaded);
    let hklm2 = r2.branches[0].key;
    let text2 = r2.save_all_subkeys(hklm2);
    let expect = s.replace("#class=\"klass\"", "#class=\"klass\\0\"");
    assert_eq!(expect, String::from_utf8_lossy(&text2));
    // clean after load; the hash of a branch does not depend on times
    assert!(!r2.is_dirty(hklm2));
    let text3 = r2.save_all_subkeys(hklm2);
    assert_eq!(text2, text3);
}

#[test]
fn parse_and_dump_strings_match_wine() {
    let mut out = Vec::new();
    dump_strw(
        &mut out,
        &[
            0xe9,
            b'a' as u16,
            0x263a,
            b'z' as u16,
            1,
            b'7' as u16,
            1,
            b'x' as u16,
        ],
        *b"\"\"",
    );
    assert_eq!(String::from_utf8_lossy(&out), "\\x00e9a\\x263az\\0017\\1x");
    let (s, n) = parse_strw(b"\\x00e9a\\x263az\\0017\\1x\"tail", b'"').unwrap();
    assert_eq!(
        s,
        vec![
            0xe9,
            b'a' as u16,
            0x263a,
            b'z' as u16,
            1,
            b'7' as u16,
            1,
            b'x' as u16,
            0
        ]
    );
    assert_eq!(n, 23);
    assert!(parse_strw(b"no end", b'"').is_none());
    let (s, _) = parse_strw("é\"".as_bytes(), b'"').unwrap();
    assert_eq!(s, vec![0xe9, 0]);
}

#[test]
fn adaptive_spin_grows_on_bursts_and_shrinks_when_idle() {
    use super::AdaptiveSpin;
    let mut a = AdaptiveSpin::new();
    let cap = 50_000;
    for _ in 0..10 {
        a.missed(cap);
    }
    assert_eq!(a.budget(cap), AdaptiveSpin::FLOOR_NS);
    a.caught(3_000);
    a.caught(9_000);
    assert!(a.budget(cap) >= 18_000);
    for _ in 0..10 {
        a.caught(1_000);
    }
    assert_eq!(a.budget(cap), cap);
    assert_eq!(a.budget(0), 0, "an overloaded machine never spins");
}

/// Create every element of `path` (NtCreateKey makes only the last one), returning (status,
/// handle of the last).
fn mkpath(r: &mut Reg, path: &str) -> (u32, u32) {
    let parts: Vec<&str> = path.trim_start_matches('\\').split('\\').collect();
    let mut cur = String::new();
    let mut last = (0, 0);
    for p in parts {
        cur.push('\\');
        cur.push_str(p);
        last = create(r, 8, 0, &cur, 0);
    }
    last
}

/// A registry and the zeroed heap buffer (the mapping's size) its mirror writer points into.
/// Callers bind the buffer before the registry, so the registry is dropped first.
struct CounterReg {
    reg: Reg,
    buf: Vec<u64>,
}

/// A registry whose mirror (a zeroed heap buffer of the mapping's size) carries the counter.
fn reg_with_counter(enable: bool) -> CounterReg {
    let mut r = new_reg();
    let mut buf = vec![0u64; crate::layout::TOTAL_SIZE / 8];
    // SAFETY: the buffer is TOTAL_SIZE bytes and outlives the writer (returned with it; a Vec's
    // heap block does not move when the Vec is moved).
    let mut m = unsafe {
        crate::writer::Writer::init(
            buf.as_mut_ptr().cast(),
            crate::layout::TOTAL_SIZE,
            T0,
            &ascii_casemap(),
            1,
        )
    }
    .unwrap();
    if enable {
        m.enable_changes(r.watched_links());
    }
    r.mirror = Some(m);
    CounterReg { reg: r, buf }
}

fn changes(r: &Reg) -> (u64, u64, u64) {
    r.mirror.as_ref().unwrap().changes()
}

#[test]
fn change_counter_counts_every_change_and_the_watched_classes() {
    use crate::layout::*;
    let cr = reg_with_counter(true);
    let buf = cr.buf; // declared before `r`: dropped after it
    let mut r = cr.reg;
    assert_eq!(
        changes(&r),
        (0, 0, 0),
        "zero after enable: the hive loads are not changes"
    );
    // the header ABI the controller reads (crates/vmmate/src/warm.rs duplicates it)
    assert_eq!(
        (W_CHG_MAGIC, W_CHG_GEN, W_CHG_WATCH_GEN, W_CHG_WATCH_MASK),
        (3584, 3592, 3600, 3608)
    );
    assert_eq!((CHG_RUN, CHG_PFRO, CHG_SERVICES), (1, 2, 4));
    let hdr = |o: usize| buf[o / 8];
    assert_eq!(hdr(W_CHG_MAGIC), u64::from_le_bytes(*b"VMMCHG01"));

    // an ordinary key: counted, not watched
    let (_, h) = mkpath(&mut r, "\\Registry\\Machine\\Software\\Vendor\\App");
    let after_create = changes(&r);
    assert!(
        after_create.0 >= 1 && after_create.1 == 0,
        "{after_create:?}"
    );
    assert_eq!(set(&mut r, 8, h, "v", REG_DWORD, &1u32.to_le_bytes()), 0);
    let g1 = changes(&r).0;
    assert_eq!(g1, after_create.0 + 1);
    // an identical write is no change
    assert_eq!(set(&mut r, 8, h, "v", REG_DWORD, &1u32.to_le_bytes()), 0);
    assert_eq!(changes(&r).0, g1);
    assert_eq!(hdr(W_CHG_GEN), g1, "published in the header");
    assert_eq!(changes(&r).2, 0);

    // RunOnce (HKLM) and its subtree (RunOnceEx\0001)
    let (_, ro) = mkpath(
        &mut r,
        "\\Registry\\Machine\\Software\\Microsoft\\Windows\\CurrentVersion\\RunOnce",
    );
    let (_, wg, mask) = changes(&r);
    assert_eq!((wg, mask), (1, CHG_RUN), "a new watched key counts");
    assert_eq!(
        set(&mut r, 8, ro, "x", REG_SZ, &u16s_bytes(&w("a.exe\0"))),
        0
    );
    let (_, wg, mask) = changes(&r);
    assert_eq!((wg, mask), (2, CHG_RUN));
    let (_, ex) = mkpath(
        &mut r,
        "\\Registry\\Machine\\Software\\Wow6432Node\\Microsoft\\Windows\\CurrentVersion\\RunOnceEx\\0001",
    );
    assert_eq!(set(&mut r, 8, ex, "y", REG_SZ, &u16s_bytes(&w("b\0"))), 0);
    assert!(changes(&r).1 > wg);
    // HKCU Run, any user; not HKCU RunServices
    let (_, u) = mkpath(
        &mut r,
        "\\Registry\\User\\S-1-5-21-0-0-0-1000\\Software\\Microsoft\\Windows\\CurrentVersion\\Run",
    );
    let wg = changes(&r).1;
    assert_eq!(set(&mut r, 8, u, "z", REG_SZ, &u16s_bytes(&w("c\0"))), 0);
    assert_eq!(changes(&r).1, wg + 1);
    let (_, us) = mkpath(
        &mut r,
        "\\Registry\\User\\S-1-5-21-0-0-0-1000\\Software\\Microsoft\\Windows\\CurrentVersion\\RunServices",
    );
    let wg = changes(&r).1;
    assert_eq!(set(&mut r, 8, us, "z", REG_SZ, &u16s_bytes(&w("c\0"))), 0);
    assert_eq!(changes(&r).1, wg);

    // PendingFileRenameOperations: the Session Manager key itself, not its subkeys
    let (st, sm) = mkpath(
        &mut r,
        "\\Registry\\Machine\\System\\ControlSet001\\Control\\Session Manager",
    );
    assert_eq!(st, 0);
    let (_, env) = create(&mut r, 8, sm, "Environment", 0);
    let (_, wg, _) = changes(&r);
    assert_eq!(
        set(&mut r, 8, env, "PATH", REG_SZ, &u16s_bytes(&w("C:\\x\0"))),
        0
    );
    assert_eq!(
        changes(&r).1,
        wg,
        "Session Manager\\Environment is not watched"
    );
    let pfro = u16s_bytes(&w("\\??\\C:\\a\0\0\0"));
    assert_eq!(
        set(&mut r, 8, sm, "PendingFileRenameOperations", 7, &pfro),
        0
    );
    assert_eq!(changes(&r).1, wg + 1);
    assert_eq!(changes(&r).2 & CHG_PFRO, CHG_PFRO);

    // Services and below
    let (_, sv) = mkpath(
        &mut r,
        "\\Registry\\Machine\\System\\ControlSet001\\Services\\mysvc\\Parameters",
    );
    assert_eq!(set(&mut r, 8, sv, "p", REG_DWORD, &2u32.to_le_bytes()), 0);
    assert_eq!(changes(&r).2, CHG_RUN | CHG_PFRO | CHG_SERVICES);

    // deleting a watched key counts in its class; a rename and a link count as every class
    let (_, wg, _) = changes(&r);
    assert_eq!(
        call(&mut r, 8, OP_DELETE_KEY, &[(12, ro)], &[], &[]).status,
        0
    );
    assert!(changes(&r).1 > wg);
    let (_, wg, _) = changes(&r);
    assert_eq!(
        call(
            &mut r,
            8,
            OP_RENAME_KEY,
            &[(12, h)],
            &u16s_bytes(&w("App2")),
            &[]
        )
        .status,
        0
    );
    assert_eq!(changes(&r).1, wg + 1);

    // a mirror reset (new epoch) leaves the counter alone
    let before = changes(&r);
    r.mirror.as_mut().unwrap().reset();
    assert_eq!(changes(&r), before);
}

#[test]
fn change_counter_is_silent_until_enabled() {
    // the in-wineserver writer (patch 0040) never enables it: nothing is advertised or counted
    let cr = reg_with_counter(false);
    let buf = cr.buf; // declared before `r`: dropped after it
    let mut r = cr.reg;
    let (_, h) = mkpath(
        &mut r,
        "\\Registry\\Machine\\Software\\Microsoft\\Windows\\CurrentVersion\\RunOnce",
    );
    assert_eq!(set(&mut r, 8, h, "x", REG_SZ, &u16s_bytes(&w("a\0"))), 0);
    assert_eq!(changes(&r), (0, 0, 0));
    assert_eq!(buf[crate::layout::W_CHG_MAGIC / 8], 0);
}

#[test]
fn watch_class_paths() {
    use crate::layout::*;
    let c = |p: &str| {
        let parts: Vec<Vec<u16>> = p.split('\\').map(w).collect();
        let refs: Vec<&[u16]> = parts.iter().map(|v| v.as_slice()).collect();
        watch_class_of(&refs)
    };
    assert_eq!(
        c("REGISTRY\\Machine\\Software\\Microsoft\\Windows\\CurrentVersion\\RunServicesOnce"),
        CHG_RUN
    );
    assert_eq!(
        c("REGISTRY\\MACHINE\\SOFTWARE\\microsoft\\windows\\currentversion\\run\\sub"),
        CHG_RUN
    );
    assert_eq!(
        c("REGISTRY\\Machine\\Software\\Microsoft\\Windows\\CurrentVersion\\Runner"),
        0
    );
    assert_eq!(
        c("REGISTRY\\Machine\\Software\\Microsoft\\Windows\\CurrentVersion"),
        0
    );
    assert_eq!(
        c(
            "REGISTRY\\User\\S-1\\Software\\Wow6432Node\\Microsoft\\Windows\\CurrentVersion\\RunOnceEx"
        ),
        CHG_RUN
    );
    assert_eq!(
        c("REGISTRY\\Machine\\System\\ControlSet002\\Control\\Session Manager"),
        CHG_PFRO
    );
    assert_eq!(
        c("REGISTRY\\Machine\\System\\ControlSet001\\Control\\Session Manager\\Environment"),
        0
    );
    assert_eq!(
        c("REGISTRY\\Machine\\System\\ControlSet001\\Services"),
        CHG_SERVICES
    );
    assert_eq!(
        c("REGISTRY\\Machine\\System\\ControlSet001\\Services\\x"),
        CHG_SERVICES
    );
    assert_eq!(
        c("REGISTRY\\Machine\\System\\ControlSet001\\Services\\x\\Parameters\\y"),
        CHG_SERVICES
    );
    assert_eq!(
        c("REGISTRY\\Machine\\System\\ControlSet001\\Enum\\ROOT\\LEGACY_X\\0000"),
        CHG_SERVICES
    );
    assert_eq!(
        c("REGISTRY\\Machine\\System\\ControlSet001\\Enum\\USB\\VID_1"),
        0
    );
    // runtime state below a service (PnP's Enum, a driver's own data) is not configuration
    assert_eq!(
        c("REGISTRY\\Machine\\System\\ControlSet001\\Services\\x\\Enum"),
        0
    );
    assert_eq!(c("REGISTRY\\Machine\\System\\ControlSet\\Services"), 0);
    assert_eq!(c("REGISTRY\\Machine\\Software\\Classes"), 0);
}

#[test]
fn links_on_watched_paths_are_flagged() {
    use crate::layout::*;
    let p = |s: &str| -> Vec<Vec<u16>> { s.split('\\').map(w).collect() };
    let on = |s: &str| {
        let v = p(s);
        on_watched_path(&v.iter().map(|x| x.as_slice()).collect::<Vec<_>>())
    };
    assert!(on(
        "REGISTRY\\Machine\\Software\\Microsoft\\Windows\\CurrentVersion"
    ));
    assert!(on("REGISTRY\\Machine\\Software\\Wow6432Node\\Microsoft"));
    assert!(on(
        "REGISTRY\\Machine\\Software\\Microsoft\\Windows\\CurrentVersion\\RunOnce"
    ));
    assert!(on("REGISTRY\\User\\S-1\\Software\\Microsoft"));
    assert!(on("REGISTRY\\Machine\\System\\ControlSet001"));
    assert!(on("REGISTRY\\Machine\\System\\ControlSet001\\Control"));
    assert!(!on("REGISTRY\\Machine\\System\\CurrentControlSet"));
    assert!(on("REGISTRY\\Machine\\System\\ControlSet001\\Enum"));
    assert!(on("REGISTRY\\Machine\\System\\ControlSet001\\Enum\\ROOT"));
    assert!(!on("REGISTRY\\Machine\\Software\\Classes"));
    assert!(!on("REGISTRY\\Machine\\Software\\Microsoft\\Windows NT"));
    assert!(!on(
        "REGISTRY\\Machine\\Software\\Microsoft\\Windows\\CurrentVersion\\Explorer"
    ));
    // the default registry's CurrentControlSet link is expected: no flag
    let cr = reg_with_counter(true);
    let _buf = cr.buf; // declared before `r`: dropped after it
    let mut r = cr.reg;
    assert_eq!(changes(&r).2 & CHG_LINKED, 0);
    // a link written on a watched path flags the mask
    let (_, k) = mkpath(
        &mut r,
        "\\Registry\\Machine\\Software\\Microsoft\\Windows\\CurrentVersion\\RunOnce",
    );
    let target = u16s_bytes(&w("\\Registry\\Machine\\Software\\Elsewhere"));
    set(&mut r, 8, k, "SymbolicLinkValue", REG_LINK, &target);
    assert_eq!(
        r.watched_links() & CHG_LINKED,
        0,
        "not a link key (no REG_OPTION_CREATE_LINK)"
    );
    assert_eq!(changes(&r).2 & CHG_LINKED, CHG_LINKED);
    // a link key (REG_OPTION_CREATE_LINK) already on a watched path when the counter starts
    let mut r2 = new_reg();
    mkpath(&mut r2, "\\Registry\\Machine\\Software\\Microsoft\\Windows");
    let (st, l) = create(
        &mut r2,
        8,
        0,
        "\\Registry\\Machine\\Software\\Microsoft\\Windows\\CurrentVersion",
        2,
    );
    assert_eq!(st, 0);
    assert_eq!(
        set(&mut r2, 8, l, "SymbolicLinkValue", REG_LINK, &target),
        0
    );
    assert_eq!(r2.watched_links(), CHG_LINKED);
}

/// The golden header the controller's reader is tested against (crates/vmmate/src/warm.rs reads
/// `crates/vmmate-server/testdata/mirror-header-chg.bin`): a fresh mirror's first 4 KiB after
/// enable_changes(CHG_LINKED) and five changes, two of them RUN, one SERVICES. A change on either
/// side fails one of the two tests. `VMMATE_BLESS=1` rewrites it (only after an intended ABI
/// change, together with the controller).
#[test]
fn golden_mirror_header_with_the_change_counter() {
    use crate::layout::*;
    let mut buf = vec![0u64; TOTAL_SIZE / 8];
    // SAFETY: TOTAL_SIZE bytes, alive for the writer's use below.
    let mut m = unsafe {
        crate::writer::Writer::init(
            buf.as_mut_ptr().cast(),
            TOTAL_SIZE,
            T0,
            &ascii_casemap(),
            4242,
        )
    }
    .unwrap();
    m.enable_changes(CHG_LINKED);
    for watch in [0, CHG_RUN, 0, CHG_RUN, CHG_SERVICES] {
        m.note_change(watch);
    }
    assert_eq!(m.changes(), (5, 3, CHG_LINKED | CHG_RUN | CHG_SERVICES));
    // SAFETY: the buffer holds at least HEADER_SIZE bytes.
    let hdr = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), HEADER_SIZE) };
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/mirror-header-chg.bin"
    );
    if std::env::var_os("VMMATE_BLESS").is_some() {
        std::fs::write(path, hdr).unwrap();
    }
    assert_eq!(
        std::fs::read(path).unwrap(),
        hdr,
        "the header ABI changed: see the doc comment"
    );
}

#[test]
fn a_retargeted_current_control_set_is_flagged() {
    use crate::layout::*;
    let mut r = new_reg();
    // the default link (to ControlSet001) is expected
    assert_eq!(r.watched_links(), 0);
    let (st, h) = open(
        &mut r,
        8,
        0,
        "\\Registry\\Machine\\System\\CurrentControlSet",
        KEY_ALL_ACCESS,
        OBJ_CASE_INSENSITIVE | OBJ_OPENLINK,
    );
    assert_eq!(st, 0);
    let t = u16s_bytes(&w("\\Registry\\Machine\\System\\Elsewhere"));
    assert_eq!(set(&mut r, 8, h, "SymbolicLinkValue", REG_LINK, &t), 0);
    assert_eq!(r.watched_links(), CHG_LINKED);
    let t = u16s_bytes(&w("\\Registry\\Machine\\System\\ControlSet002"));
    assert_eq!(set(&mut r, 8, h, "SymbolicLinkValue", REG_LINK, &t), 0);
    assert_eq!(r.watched_links(), 0);
}

#[test]
fn a_link_off_the_watched_paths_is_a_plain_change() {
    let cr = reg_with_counter(true);
    let _buf = cr.buf; // declared before `r`: dropped after it
    let mut r = cr.reg;
    // explorer's display setup links Control\Video keys on every desktop start
    let (_, k) = mkpath(
        &mut r,
        "\\Registry\\Machine\\System\\ControlSet001\\Control\\Video\\{a201}\\0000",
    );
    let before = changes(&r);
    let t = u16s_bytes(&w(
        "\\Registry\\Machine\\System\\CurrentControlSet\\Control\\Class\\{4D36E968}\\0000",
    ));
    assert_eq!(set(&mut r, 8, k, "SymbolicLinkValue", REG_LINK, &t), 0);
    let after = changes(&r);
    assert_eq!(after.0, before.0 + 1, "counted as a change");
    assert_eq!(
        (after.1, after.2),
        (before.1, before.2),
        "not watched, not linked"
    );
}

/// Hive text read into its own mapping (footprint lane): same bytes as `std::fs::read`, for an
/// empty file, a one-byte file, a page-sized one and a large one.
#[test]
fn hive_text_reads_like_fs_read() {
    let dir = std::env::temp_dir().join(format!("vmm-hivetext-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (i, n) in [0usize, 1, 16384, 70001].into_iter().enumerate() {
        let p = dir.join(format!("f{i}"));
        let bytes: Vec<u8> = (0..n).map(|j| (j * 7 + 3) as u8).collect();
        std::fs::write(&p, &bytes).unwrap();
        let t = read_unmappable(&p).unwrap();
        assert_eq!(&t[..], &bytes[..], "size {n}");
    }
    assert!(read_unmappable(&dir.join("missing")).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A key's class, notifications and security descriptor live in one box that only keys with
/// any of them carry; clearing them all drops it (footprint lane).
#[test]
fn key_rare_parts_round_trip() {
    let mut r = Reg::new(ascii_casemap(), T0);
    let root = r.root;
    let k = r
        .create_key_recursive(root, &w("Machine\\Soft"), T0)
        .unwrap();
    assert!(r.k(k).class().is_none() && r.k(k).sd().is_none() && r.k(k).notify().is_empty());
    r.km(k).set_class(Some(w("cls")));
    r.km(k).set_sd(Some(vec![1, 2, 3]));
    assert_eq!(r.k(k).class().map(|c| &c[..]), Some(&w("cls")[..]));
    assert_eq!(r.k(k).sd().map(|s| &s[..]), Some(&[1u8, 2, 3][..]));
    r.km(k).set_class(None);
    assert!(r.k(k).class().is_none() && r.k(k).sd().is_some());
    r.km(k).set_sd(None);
    assert!(r.k(k).sd().is_none());
    assert!(r.km(k).take_notify().is_empty());
}

/// MP107-REG: the exit and shutdown scans read the headers of the served and pending channels
/// only, so the anonymous shared ring's other channel pages are never allocated.
#[test]
fn the_exit_scan_reads_only_the_served_channels() {
    // SAFETY: only reads a system setting.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    // SAFETY: an anonymous shared mapping of our own, unmapped below.
    let base = unsafe {
        libc::mmap(
            core::ptr::null_mut(),
            TOTAL_SIZE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(base, libc::MAP_FAILED);
    let r = Ring { base: base.cast() };
    let mut s = super::Served([0; CHANNELS / 64]);
    for ch in [0, 5, 64, 4095, CHANNELS] {
        s.add(ch);
    }
    r.pending(1)
        .store(1 << 13, core::sync::atomic::Ordering::Relaxed);
    let chans: Vec<usize> = super::channels_of(s.with_pending(r)).collect();
    assert_eq!(chans, [0, 5, 64, 77, 4095]);
    let mut sum = 0u32;
    for &ch in &chans {
        sum += r
            .ch32(ch, C_OWNER)
            .load(core::sync::atomic::Ordering::Relaxed);
    }
    assert_eq!(sum, 0);
    let mut v = vec![0u8; TOTAL_SIZE.div_ceil(page)];
    // SAFETY: the mapping above, one status byte per page.
    let rc = unsafe { libc::mincore(base, TOTAL_SIZE, v.as_mut_ptr().cast()) };
    assert_eq!(rc, 0);
    let resident: Vec<usize> = (0..v.len()).filter(|&p| v[p] & 1 != 0).collect();
    // the header's page (with 16 KiB pages channel 0's header shares it) and one page per other
    // channel read
    let mut want: Vec<usize> = core::iter::once(0)
        .chain(
            chans
                .iter()
                .map(|&ch| (HEADER_SIZE + ch * CHANNEL_SIZE) / page),
        )
        .collect();
    want.dedup();
    assert_eq!(resident, want);
    // SAFETY: our own mapping.
    assert_eq!(unsafe { libc::munmap(base, TOTAL_SIZE) }, 0);
}
