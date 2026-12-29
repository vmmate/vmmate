// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! regf hive files through the requests (reg/hivefile.rs): NtSaveKey writes regf
//! that vmmate-regf's reader takes back, NtLoadKey and NtRestoreKey take regf (and Wine's text),
//! a bad file changes nothing, and no mutated file panics the server.

use super::*;
use crate::server::reg::hivefile::{self, REG_FORCE_RESTORE, REG_WHOLE_HIVE_VOLATILE};
use crate::server::sec::{self, Token};
use vmmate_regf::hive::{Hive, ROOT as HROOT};
use vmmate_regf::{read, write};

const PID: u32 = 8;

fn token() -> Token {
    Token {
        user: sec::builtin_sid(544),
        privs: vec![
            (sec::SE_BACKUP_PRIVILEGE, 0, sec::SE_PRIVILEGE_ENABLED),
            (sec::SE_RESTORE_PRIVILEGE, 0, sec::SE_PRIVILEGE_ENABLED),
        ],
        ..Token::default()
    }
}

fn call_tok(
    r: &mut Reg,
    op: u32,
    fields: &[(usize, u32)],
    data: &[u8],
    extra: &[u8],
    tok: Option<&Token>,
) -> Call {
    let mut req = [0u8; 64];
    for &(o, v) in fields {
        req[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    let ctx = Ctx {
        pid: PID,
        wow64: false,
        token: tok,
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

fn save(r: &mut Reg, h: u32, format: u32) -> (u32, Vec<u8>) {
    let t = token();
    let c = call_tok(
        r,
        OP_SAVE_REGISTRY,
        &[(12, h), (24, format)],
        &[],
        &[],
        Some(&t),
    );
    (c.status, c.rep.extra)
}

fn with_status(content: &[u8]) -> Vec<u8> {
    let mut x = 0u32.to_le_bytes().to_vec();
    x.extend_from_slice(content);
    x
}

/// NtLoadKey as RegLoadKey sends it: a name relative to HKLM's handle (the server, as Wine's,
/// looks the name up case-sensitively).
fn load(r: &mut Reg, name: &str, content: &[u8]) -> u32 {
    let t = token();
    let (st, hklm) = open(
        r,
        PID,
        0,
        "\\Registry\\Machine",
        KEY_QUERY_VALUE,
        OBJ_CASE_INSENSITIVE,
    );
    assert_eq!(st, 0);
    let rel = name
        .strip_prefix("\\Registry\\Machine\\")
        .expect("an HKLM path");
    call_tok(
        r,
        OP_LOAD_REGISTRY,
        &[],
        &objattr(hklm, 0, rel, None),
        &with_status(content),
        Some(&t),
    )
    .status
}

fn restore(r: &mut Reg, h: u32, flags: u32, content: &[u8], tok: Option<&Token>) -> u32 {
    call_tok(
        r,
        OP_RESTORE_KEY,
        &[(12, h), (24, flags)],
        &[],
        &with_status(content),
        tok,
    )
    .status
}

/// An open with the token (imported keys carry the hive's descriptors, so the access check needs it).
fn open_t(r: &mut Reg, path: &str) -> (u32, u32) {
    let t = token();
    let c = call_tok(
        r,
        OP_OPEN_KEY,
        &[(12, 0), (16, KEY_QUERY_VALUE), (20, OBJ_CASE_INSENSITIVE)],
        &u16s_bytes(&w(path)),
        &[],
        Some(&t),
    );
    (c.status, g(&c.fixed, 8))
}

fn exists(r: &mut Reg, path: &str) -> bool {
    open_t(r, path).0 == 0
}

fn value(r: &mut Reg, path: &str, name: &str) -> Option<(u32, Vec<u8>)> {
    let (st, h) = open_t(r, path);
    if st != 0 {
        return None;
    }
    let (st, ty, d) = get(r, PID, h, name);
    (st == 0).then_some((ty, d))
}

fn sz(s: &str) -> Vec<u8> {
    u16s_bytes(&w(&format!("{s}\0")))
}

/// A hive as Microsoft's offreg would write one: root values, nested keys, a class, big data.
fn sample_hive(minor: u32) -> Vec<u8> {
    let mut h = Hive::new();
    h.set_value(HROOT, &w("RootVal"), REG_DWORD, &7u32.to_le_bytes())
        .unwrap();
    let (a, _) = h
        .create(HROOT, &w("Alpha"), Some(&w("Cls")), None, false)
        .unwrap();
    h.set_value(a, &w(""), REG_SZ, &sz("default")).unwrap();
    h.set_value(a, &w("Big"), REG_BINARY, &vec![0x5a; 40_000])
        .unwrap();
    h.set_value(a, &w("Empty"), REG_BINARY, &[]).unwrap();
    let (b, _) = h.create(a, &w("Beta\\Gamma"), None, None, false).unwrap();
    h.set_value(b, &w("Deep"), REG_SZ, &sz("deep")).unwrap();
    write::serialize(&h, minor).unwrap()
}

#[test]
fn save_writes_regf_the_reader_takes_back() {
    let mut r = new_reg();
    let (_, h) = mkpath(&mut r, "\\Registry\\Machine\\Software\\Src");
    assert_eq!(set(&mut r, PID, h, "S", REG_SZ, &sz("text")), 0);
    assert_eq!(set(&mut r, PID, h, "E", REG_BINARY, &[]), 0);
    let (_, c) = create(
        &mut r,
        PID,
        0,
        "\\Registry\\Machine\\Software\\Src\\Child",
        0,
    );
    assert_eq!(set(&mut r, PID, c, "D", REG_DWORD, &1u32.to_le_bytes()), 0);
    let (_, v) = create(
        &mut r,
        PID,
        0,
        "\\Registry\\Machine\\Software\\Src\\Vol",
        REG_OPTION_VOLATILE,
    );
    assert_ne!(v, 0);

    let (st, file) = save(&mut r, h, 0);
    assert_eq!(st, 0);
    assert!(hivefile::is_regf(&file));
    assert_eq!(
        u32::from_le_bytes(file[0x18..0x1c].try_into().unwrap()),
        3,
        "NtSaveKey: 1.3"
    );
    let hv = read::parse(&file).expect("our own save parses");
    let root = hv.key(HROOT);
    assert_eq!(root.name, w("Src"));
    assert_eq!(hv.get_value(HROOT, &w("S")).unwrap().data, sz("text"));
    assert!(hv.get_value(HROOT, &w("E")).unwrap().data.is_empty());
    let child = hv.open(HROOT, &w("Child")).unwrap();
    assert_eq!(
        hv.get_value(child, &w("D")).unwrap().data,
        1u32.to_le_bytes()
    );
    assert!(
        hv.open(HROOT, &w("Vol")).is_err(),
        "volatile keys are not saved"
    );
    // every key carries a descriptor the reader accepted (the server's default here)
    assert_eq!(hv.sds.iter().filter(|s| s.refs > 0).count(), 1);

    let (st, file5) = save(&mut r, h, hivefile::REG_LATEST_FORMAT);
    assert_eq!(st, 0);
    assert_eq!(u32::from_le_bytes(file5[0x18..0x1c].try_into().unwrap()), 5);
    read::parse(&file5).expect("1.5 parses");

    // and the file loads back under another name (RegSaveKey -> RegLoadKey)
    assert_eq!(load(&mut r, "\\Registry\\Machine\\Copy", &file), 0);
    assert_eq!(
        value(&mut r, "\\Registry\\Machine\\Copy", "S"),
        Some((REG_SZ, sz("text")))
    );
    assert_eq!(
        value(&mut r, "\\Registry\\Machine\\Copy\\Child", "D"),
        Some((REG_DWORD, 1u32.to_le_bytes().to_vec()))
    );
}

#[test]
fn load_takes_regf_and_still_takes_wine_text() {
    let mut r = new_reg();
    for minor in [3, 5] {
        let name = format!("\\Registry\\Machine\\L{minor}");
        assert_eq!(load(&mut r, &name, &sample_hive(minor)), 0);
        assert_eq!(
            value(&mut r, &name, "RootVal"),
            Some((REG_DWORD, 7u32.to_le_bytes().to_vec()))
        );
        let a = format!("{name}\\Alpha");
        assert_eq!(value(&mut r, &a, ""), Some((REG_SZ, sz("default"))));
        // (the helper's reply holds 4096 bytes: the start of the 40,000)
        assert_eq!(
            value(&mut r, &a, "Big"),
            Some((REG_BINARY, vec![0x5a; 4096]))
        );
        assert_eq!(value(&mut r, &a, "Empty"), Some((REG_BINARY, vec![])));
        assert_eq!(
            value(&mut r, &format!("{a}\\Beta\\Gamma"), "Deep"),
            Some((REG_SZ, sz("deep")))
        );
    }
    // Wine's own text (what NtSaveKey wrote before) loads as before
    let (_, h) = mkpath(&mut r, "\\Registry\\Machine\\T");
    assert_eq!(set(&mut r, PID, h, "x", REG_SZ, &sz("y")), 0);
    let key = r.handle_key_for_test(PID, h).unwrap();
    let text = r.save_all_subkeys(key);
    assert!(text.starts_with(b"WINE REGISTRY Version 2"));
    assert_eq!(load(&mut r, "\\Registry\\Machine\\TextCopy", &text), 0);
    assert_eq!(
        value(&mut r, "\\Registry\\Machine\\TextCopy", "x"),
        Some((REG_SZ, sz("y")))
    );
}

/// A hive made and saved by our offline registry library loads in the server. The file comes from
/// vmmate-offreg, whose test `the_servers_test_hive_is_ours` keeps it equal to what the library
/// saves; no dependency on that crate, because the engine source archive doesn't carry it.
#[test]
fn a_hive_of_the_offline_library_loads() {
    let file = include_bytes!("../../testdata/offline-hive.dat");
    let mut r = new_reg();
    assert_eq!(load(&mut r, "\\Registry\\Machine\\Offline", file), 0);
    assert_eq!(
        value(&mut r, "\\Registry\\Machine\\Offline\\Soft\\Tool", "Name"),
        Some((REG_SZ, sz("ours")))
    );
}

#[test]
fn a_corrupt_regf_creates_no_key() {
    let mut r = new_reg();
    let mut bad = sample_hive(5);
    bad.truncate(4096 + 100); // the bins are cut
    assert_eq!(
        load(&mut r, "\\Registry\\Machine\\Bad", &bad),
        hivefile::STATUS_REGISTRY_CORRUPT
    );
    assert!(!exists(&mut r, "\\Registry\\Machine\\Bad"));
    // a file that is neither format: Wine's text loader's answer, as before
    assert_eq!(
        load(&mut r, "\\Registry\\Machine\\Junk", b"junk"),
        STATUS_NOT_REGISTRY_FILE
    );
}

#[test]
fn restore_replaces_the_subtree() {
    let mut r = new_reg();
    let (_, h) = mkpath(&mut r, "\\Registry\\Machine\\Software\\Dst");
    assert_eq!(set(&mut r, PID, h, "Old", REG_SZ, &sz("old")), 0);
    let (_, o) = create(
        &mut r,
        PID,
        0,
        "\\Registry\\Machine\\Software\\Dst\\OldKey",
        0,
    );
    let file = sample_hive(5);

    // no privilege: refused, nothing changed
    let plain = Token {
        user: sec::builtin_sid(545),
        ..Token::default()
    };
    assert_eq!(
        restore(&mut r, h, 0, &file, Some(&plain)),
        sec::STATUS_PRIVILEGE_NOT_HELD
    );
    // an open handle below the key: refused without REG_FORCE_RESTORE
    let t = token();
    assert_eq!(restore(&mut r, h, 0, &file, Some(&t)), STATUS_CANNOT_DELETE);
    assert!(exists(&mut r, "\\Registry\\Machine\\Software\\Dst\\OldKey"));
    // a corrupt file: refused before anything is deleted
    assert_eq!(
        restore(&mut r, h, REG_FORCE_RESTORE, &file[..5000], Some(&t)),
        hivefile::STATUS_REGISTRY_CORRUPT
    );
    assert!(exists(&mut r, "\\Registry\\Machine\\Software\\Dst\\OldKey"));
    assert_eq!(
        restore(&mut r, h, 0x100, &file, Some(&t)),
        STATUS_INVALID_PARAMETER
    );

    assert_eq!(restore(&mut r, h, REG_FORCE_RESTORE, &file, Some(&t)), 0);
    let d = "\\Registry\\Machine\\Software\\Dst";
    assert!(!exists(&mut r, &format!("{d}\\OldKey")));
    assert_eq!(value(&mut r, d, "Old"), None);
    assert_eq!(
        value(&mut r, d, "RootVal"),
        Some((REG_DWORD, 7u32.to_le_bytes().to_vec()))
    );
    assert_eq!(
        value(&mut r, &format!("{d}\\Alpha\\Beta\\Gamma"), "Deep"),
        Some((REG_SZ, sz("deep")))
    );
    // the handle to the replaced subkey names a deleted key now
    assert_eq!(get(&mut r, PID, o, "x").0, STATUS_KEY_DELETED);

    // closed handles: a plain restore works; REG_WHOLE_HIVE_VOLATILE makes the keys volatile
    let (_, v) = mkpath(&mut r, "\\Registry\\Machine\\Software\\Vol");
    assert_eq!(
        restore(&mut r, v, REG_WHOLE_HIVE_VOLATILE, &file, Some(&t)),
        0
    );
    let key = r.handle_key_for_test(PID, v).unwrap();
    let alpha = r.k(key).subkeys[0];
    assert_ne!(r.k(alpha).flags & KEY_VOLATILE, 0);
    // and the volatile copy is not in a save of its parent
    let (_, parent) = open(
        &mut r,
        PID,
        0,
        "\\Registry\\Machine\\Software",
        KEY_QUERY_VALUE,
        OBJ_CASE_INSENSITIVE,
    );
    let (_, saved) = save(&mut r, parent, 0);
    let hv = read::parse(&saved).unwrap();
    let vol = hv.open(HROOT, &w("Vol")).unwrap();
    assert!(hv.key(vol).children.is_empty());

    // a volatile target: its imported children are volatile too (none skipped)
    let (_, vt) = create(
        &mut r,
        PID,
        0,
        "\\Registry\\Machine\\Software\\VolTarget",
        REG_OPTION_VOLATILE,
    );
    assert_eq!(restore(&mut r, vt, REG_FORCE_RESTORE, &file, Some(&t)), 0);
    assert_eq!(
        value(
            &mut r,
            "\\Registry\\Machine\\Software\\VolTarget\\Alpha\\Beta\\Gamma",
            "Deep"
        ),
        Some((REG_SZ, sz("deep")))
    );
}

#[test]
fn restore_takes_wine_text() {
    let mut r = new_reg();
    let (_, s) = mkpath(&mut r, "\\Registry\\Machine\\Src");
    let (_, c) = create(&mut r, PID, 0, "\\Registry\\Machine\\Src\\Sub", 0);
    assert_eq!(set(&mut r, PID, c, "v", REG_SZ, &sz("t")), 0);
    let key = r.handle_key_for_test(PID, s).unwrap();
    let text = r.save_all_subkeys(key);
    let (_, d) = mkpath(&mut r, "\\Registry\\Machine\\Dst");
    let t = token();
    assert_eq!(restore(&mut r, d, 0, &text, Some(&t)), 0);
    assert_eq!(
        value(&mut r, "\\Registry\\Machine\\Dst\\Sub", "v"),
        Some((REG_SZ, sz("t")))
    );
    assert_eq!(
        restore(&mut r, d, 0, b"neither", Some(&t)),
        STATUS_NOT_REGISTRY_FILE
    );
    assert!(exists(&mut r, "\\Registry\\Machine\\Dst\\Sub"));

    // a garbled text file: refused, nothing changed (parsed into a scratch tree first)
    let mut bad = text.clone();
    bad.extend_from_slice(b"\n[Broken\n\"x\"=garbage\n");
    assert_eq!(
        restore(&mut r, d, REG_FORCE_RESTORE, &bad, Some(&t)),
        hivefile::STATUS_REGISTRY_CORRUPT
    );
    assert_eq!(
        value(&mut r, "\\Registry\\Machine\\Dst\\Sub", "v"),
        Some((REG_SZ, sz("t")))
    );
    assert!(!exists(&mut r, "\\Registry\\Machine\\Dst\\Broken"));
    let keys = r.key_count();
    assert_eq!(
        restore(&mut r, d, REG_FORCE_RESTORE, &bad, Some(&t)),
        hivefile::STATUS_REGISTRY_CORRUPT
    );
    assert_eq!(r.key_count(), keys, "the scratch tree is freed");
    // REG_WHOLE_HIVE_VOLATILE applies to a text file too
    assert_eq!(
        restore(
            &mut r,
            d,
            REG_WHOLE_HIVE_VOLATILE | REG_FORCE_RESTORE,
            &text,
            Some(&t)
        ),
        0
    );
    let dk = r.handle_key_for_test(PID, d).unwrap();
    let sub = r.k(dk).subkeys[0];
    assert_ne!(r.k(sub).flags & KEY_VOLATILE, 0);
    // a deleted key: STATUS_KEY_DELETED
    let (_, gone) = create(&mut r, PID, 0, "\\Registry\\Machine\\Gone", 0);
    assert_eq!(
        call(&mut r, 8, OP_DELETE_KEY, &[(12, gone)], &[], &[]).status,
        0
    );
    assert_eq!(
        restore(&mut r, gone, REG_FORCE_RESTORE, &text, Some(&t)),
        STATUS_KEY_DELETED
    );
}

#[test]
fn an_import_into_an_existing_key_keeps_its_own_class() {
    let mut r = new_reg();
    // (NtLoadKey refuses an existing key, as Wine's; an import still opens a key that exists when a
    // hive holds two names the server folds together): such a key keeps its class, takes the values
    let (_, hv) = mkpath(&mut r, "\\Registry\\Machine\\Hv");
    let (_, a) = mkpath(&mut r, "\\Registry\\Machine\\Hv\\Alpha");
    let hk = r.handle_key_for_test(PID, hv).unwrap();
    let ak = r.handle_key_for_test(PID, a).unwrap();
    r.km(ak).set_class(Some(w("Mine")));
    let h = read::parse(&sample_hive(3)).unwrap();
    let st = r.import_hive(hk, &h, false, true);
    assert_eq!(st.skipped_keys, 0);
    assert_eq!(r.k(ak).class(), Some(&w("Mine")));
    assert_eq!(r.k(ak).sd(), None, "an existing key keeps its descriptor");
    assert_eq!(
        value(
            &mut r,
            "\\Registry\\Machine\\Hv\\Alpha\\Beta\\Gamma",
            "Deep"
        ),
        Some((REG_SZ, sz("deep")))
    );
}

#[test]
fn links_classes_and_descriptors_round_trip() {
    let mut r = new_reg();
    let (_, h) = mkpath(&mut r, "\\Registry\\Machine\\Src");
    let (st, l) = create(
        &mut r,
        PID,
        0,
        "\\Registry\\Machine\\Src\\Link",
        REG_OPTION_CREATE_LINK,
    );
    assert_eq!(st, 0);
    let target = u16s_bytes(&w("\\Registry\\Machine\\Elsewhere"));
    assert_eq!(
        set(&mut r, PID, l, "SymbolicLinkValue", REG_LINK, &target),
        0
    );
    let (_, file) = save(&mut r, h, 0);
    let hv = read::parse(&file).unwrap();
    let lk = hv.open(HROOT, &w("Link")).unwrap();
    assert_ne!(hv.key(lk).flags & vmmate_regf::regf::KEY_SYM_LINK, 0);

    // a hive key with a class and its own descriptor keeps both
    let mut h2 = Hive::new();
    let (a, _) = h2
        .create(HROOT, &w("K"), Some(&w("MyClass")), None, false)
        .unwrap();
    let _ = a;
    let f2 = write::serialize(&h2, 5).unwrap();
    assert_eq!(load(&mut r, "\\Registry\\Machine\\Cls", &f2), 0);
    let (_, ck) = open_t(&mut r, "\\Registry\\Machine\\Cls\\K");
    let key = r.handle_key_for_test(PID, ck).unwrap();
    assert_eq!(r.k(key).class(), Some(&w("MyClass")));
    let sd = r
        .k(key)
        .sd()
        .cloned()
        .expect("the hive's descriptor is kept");
    assert!(sec::sd_is_valid(&sd));
    // and converts back to the hive's bytes
    let hv2 = read::parse(&f2).unwrap();
    let hk = hv2.open(HROOT, &w("K")).unwrap();
    assert_eq!(
        hivefile::sd_to_windows(&sd),
        Some(hv2.sds[hv2.key(hk).sd as usize].bytes.clone())
    );

    let t = token();
    let (_, d) = mkpath(&mut r, "\\Registry\\Machine\\Dst");
    assert_eq!(restore(&mut r, d, 0, &file, Some(&t)), 0);
    let dk = r.handle_key_for_test(PID, d).unwrap();
    let link = r.k(dk).subkeys[0];
    assert_ne!(r.k(link).flags & KEY_SYMLINK, 0);
}

#[test]
fn names_the_server_cannot_hold_are_skipped() {
    let mut r = new_reg();
    let mut h = Hive::new();
    let (a, _) = h.create(HROOT, &w("Good"), None, None, false).unwrap();
    let (b, _) = h.create(HROOT, &w("Bad"), None, None, false).unwrap();
    h.set_value(a, &w("v"), REG_DWORD, &1u32.to_le_bytes())
        .unwrap();
    h.keys[b as usize].name = w("Ba\\d"); // a name with a separator (a crafted file)
    let (_, k) = mkpath(&mut r, "\\Registry\\Machine\\Imp");
    let key = r.handle_key_for_test(PID, k).unwrap();
    let st = r.import_hive(key, &h, false, true);
    assert_eq!((st.keys, st.skipped_keys), (1, 1));
    assert!(exists(&mut r, "\\Registry\\Machine\\Imp\\Good"));
    assert!(!exists(&mut r, "\\Registry\\Machine\\Imp\\Ba"));
}

/// A key below the root of a new hive, saved to a file and loaded, keeps the rights it inherited
/// from `vmmate_regf::sd::default_root_sd`: Administrators write, Users only read, a token with
/// neither gets nothing. The root itself is not checked: a load leaves the server's own rights
/// on it and takes only the keys below it from the file (`import_hive`).
#[test]
fn a_new_hives_default_rights_hold_after_a_load() {
    const KEY_ALL_ACCESS: u32 = 0xf003f;
    const KEY_READ: u32 = 0x20019;
    const KEY_SET_VALUE: u32 = 2;
    const STATUS_ACCESS_DENIED: u32 = 0xc000_0022;
    let mut h = Hive::new();
    h.create(HROOT, &w("Child"), None, None, false).unwrap();
    let file = write::serialize(&h, 5).unwrap();
    let mut r = new_reg();
    assert_eq!(load(&mut r, "\\Registry\\Machine\\Fresh", &file), 0);
    let as_group = |rid| Token {
        user: sec::builtin_sid(rid),
        ..Token::default()
    };
    let (admin, user, other) = (as_group(544), as_group(545), as_group(546));
    let mut try_open = |t: &Token, access: u32| {
        call_tok(
            &mut r,
            OP_OPEN_KEY,
            &[(12, 0), (16, access), (20, OBJ_CASE_INSENSITIVE)],
            &u16s_bytes(&w("\\Registry\\Machine\\Fresh\\Child")),
            &[],
            Some(t),
        )
        .status
    };
    assert_eq!(try_open(&admin, KEY_ALL_ACCESS), 0);
    assert_eq!(try_open(&user, KEY_READ), 0);
    assert_eq!(try_open(&user, KEY_SET_VALUE), STATUS_ACCESS_DENIED);
    assert_eq!(try_open(&other, KEY_READ), STATUS_ACCESS_DENIED);
}

/// No mutated hive panics the server (it is shared by every process and built panic=abort):
/// load and restore of byte flips, truncations and length smashes of a real file.
#[test]
fn mutated_hives_never_panic_the_server() {
    let base = sample_hive(5);
    let old = sample_hive(3);
    let t = token();
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut r = new_reg();
    let (_, d) = mkpath(&mut r, "\\Registry\\Machine\\Fz");
    let mut accepted = 0;
    for i in 0..4000u32 {
        let src = if i % 2 == 0 { &base } else { &old };
        let mut f = src.clone();
        match next() % 4 {
            0 => {
                for _ in 0..(1 + next() % 8) {
                    let o = (next() as usize) % f.len();
                    f[o] ^= 1 << (next() % 8);
                }
            }
            1 => {
                let o = 4096 + (next() as usize) % (f.len() - 4096);
                let n = (f.len() - o).min(4);
                f[o..o + n].copy_from_slice(&[0xff, 0xff, 0xff, 0x7f][..n]);
            }
            2 => f.truncate((next() as usize) % f.len()),
            _ => {
                let o = 4096 + (next() as usize) % (f.len() - 4096);
                let v = (next() as u32).to_le_bytes();
                let n = (f.len() - o).min(4);
                f[o..o + n].copy_from_slice(&v[..n]);
            }
        }
        if restore(&mut r, d, REG_FORCE_RESTORE, &f, Some(&t)) == 0 {
            accepted += 1;
        }
        let _ = load(&mut r, &format!("\\Registry\\Machine\\FzL{}", i % 8), &f);
    }
    assert!(accepted > 0, "some mutations stay valid hives");
}
