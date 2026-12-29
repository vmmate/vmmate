//! Crate tests: round trips through the writer and the reader, hostile files, and the exports
//! themselves called as a C caller would (host build: same code).

use crate::hive::{Hive, ROOT};
use crate::{api, err, read, sd, write};
use core::ffi::c_void;

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn wz(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Deterministic pseudo-random numbers (xorshift64*).
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn big_hive() -> Hive {
    let mut h = Hive::new();
    let mut r = Rng(0x1234_5678);
    let (soft, _) = h
        .create(
            ROOT,
            &w("REGISTRY\\MACHINE\\Software\\Classes"),
            Some(&w("cls\u{263a}")),
            None,
            false,
        )
        .expect("create");
    // 1200 subkeys: more than one leaf (ri)
    for i in 0..1200 {
        let (k, _) = h
            .create(soft, &w(&format!("Key{i:05}-\u{e9}")), None, None, false)
            .expect("sub");
        if i % 97 == 0 {
            h.set_value(k, &w(&format!("v{i}")), 4, &(i as u32).to_le_bytes())
                .expect("v");
        }
    }
    // unicode, empty, inline, big data, many values
    let (k, _) = h
        .create(ROOT, &w("\u{4e2d}\u{6587}\\\u{1f600}"), None, None, true)
        .expect("unicode");
    h.set_value(k, &[], 1, &[]).expect("default empty");
    h.set_value(k, &w("one"), 3, &[7]).expect("inline");
    h.set_value(k, &w("four"), 4, &[1, 2, 3, 4])
        .expect("inline4");
    h.set_value(k, &w("five"), 3, &[1, 2, 3, 4, 5])
        .expect("cell");
    let big: Vec<u8> = (0..100_000).map(|_| r.next() as u8).collect();
    h.set_value(k, &w("big"), 3, &big).expect("big");
    let edge: Vec<u8> = vec![0xab; crate::regf::BIG_DATA_SEGMENT];
    h.set_value(k, &w("edge"), 3, &edge).expect("edge");
    let edge1: Vec<u8> = vec![0xcd; crate::regf::BIG_DATA_SEGMENT + 1];
    h.set_value(k, &w("edge+1"), 3, &edge1).expect("edge1");
    for i in 0..600 {
        h.set_value(
            soft,
            &w(&format!("val{i}")),
            1,
            &wz("x")
                .iter()
                .flat_map(|c| c.to_le_bytes())
                .collect::<Vec<_>>(),
        )
        .expect("many");
    }
    // a deleted key, a renamed key, a custom descriptor and virtual flags
    let (d, _) = h.create(ROOT, &w("gone"), None, None, false).expect("gone");
    h.delete(d).expect("delete");
    let (rn, _) = h.create(ROOT, &w("old"), None, None, false).expect("old");
    h.rename(rn, &w("New")).expect("rename");
    let mut p = sd::parse(&sd::default_root_sd()).expect("parts");
    p.dacl = Some(Vec::new());
    h.set_security(rn, sd::DACL_SECURITY_INFORMATION, &p)
        .expect("sd");
    h.set_virtual_flags(rn, 0x4).expect("virt");
    h
}

/// Every live key's path, class, flags, values and descriptor, sorted: two hives are the same
/// registry when these are equal.
fn dump(h: &Hive) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![(ROOT, String::new())];
    while let Some((k, path)) = stack.pop() {
        let key = h.key(k);
        let p = format!("{path}\\{}", String::from_utf16_lossy(&key.name));
        out.push(format!(
            "{p} class={:?} flags={:#x} virt={} user={} t={} sd={:02x?}",
            key.class.as_ref().map(|c| String::from_utf16_lossy(c)),
            key.flags,
            key.virt_flags,
            key.user_flags,
            key.last_write,
            h.sds[key.sd as usize].bytes
        ));
        for v in &key.values {
            out.push(format!(
                "{p} = {:?} {} {:02x?}",
                String::from_utf16_lossy(&v.name),
                v.ty,
                v.data
            ));
        }
        for &c in &key.children {
            stack.push((c, p.clone()));
        }
    }
    out.sort();
    out
}

#[test]
fn round_trip_all_versions() {
    let h = big_hive();
    for minor in [3, 4, 5, 6] {
        let b = write::serialize(&h, minor).expect("save");
        let back = read::parse(&b).expect("parse");
        assert_eq!(dump(&back), dump(&h), "version 1.{minor}");
        // sk refcounts in the file equal the number of keys using each descriptor
        assert_eq!(back.live_count(), h.live_count());
        // writing what we read gives the same file (apart from the serialisation time)
        let mut again = write::serialize(&back, minor).expect("save again");
        let mut first = b.clone();
        first[0x200..0x208].fill(0);
        again[0x200..0x208].fill(0);
        assert_eq!(again, first, "stable layout 1.{minor}");
    }
    let b5 = write::serialize(&h, 5).expect("save");
    let b3 = write::serialize(&h, 3).expect("save");
    assert_eq!((b5[24], b3[24]), (5, 3));
    // 1.3 has no big data: the 100,000-byte value is one cell, so the file is smaller than
    // 1.5's (which adds segment lists and per-segment cells)
    assert!(b3.len() <= b5.len());
}

fn fix_checksum(b: &mut [u8]) {
    let s = crate::regf::base_checksum(&b[..512]);
    b[508..512].copy_from_slice(&s.to_le_bytes());
}

#[test]
fn hostile_files_never_panic() {
    let mut h = Hive::new();
    let (k, _) = h
        .create(ROOT, &w("a\\b\\c"), Some(&w("class")), None, false)
        .expect("k");
    h.set_value(k, &w("big"), 3, &vec![9u8; 40_000])
        .expect("big");
    for i in 0..40 {
        h.create(ROOT, &w(&format!("s{i}")), None, None, false)
            .expect("s");
    }
    let good = write::serialize(&h, 5).expect("save");
    assert!(read::parse(&good).is_ok());
    // every truncation
    for n in (0..good.len()).step_by(61) {
        assert!(read::parse(&good[..n]).is_err() || n >= good.len());
    }
    // random byte and dword corruption in the bins (checksum kept valid when the base block
    // is hit, so the deep paths run)
    let mut r = Rng(42);
    let mut accepted = 0;
    for _ in 0..6_000 {
        let mut b = good.clone();
        for _ in 0..1 + r.below(4) {
            let at = r.below(b.len());
            match r.below(3) {
                0 => b[at] ^= 1 << r.below(8),
                1 => b[at] = r.next() as u8,
                _ => {
                    let at = at & !3;
                    if at + 4 <= b.len() {
                        let v = [
                            0u32,
                            u32::MAX,
                            0x20,
                            0x7fff_ffff,
                            0x8000_0004,
                            r.next() as u32,
                        ][r.below(6)];
                        b[at..at + 4].copy_from_slice(&v.to_le_bytes());
                    }
                }
            }
            if at < 512 {
                fix_checksum(&mut b);
            }
        }
        if let Ok(hv) = read::parse(&b) {
            accepted += 1;
            // whatever parses also serialises and reparses
            let again = write::serialize(&hv, 5).expect("re-save");
            assert!(read::parse(&again).is_ok());
        }
    }
    assert!(accepted > 0);
}

#[test]
fn hostile_structures() {
    let mut h = Hive::new();
    h.create(ROOT, &w("child"), None, None, false)
        .expect("child");
    let good = write::serialize(&h, 5).expect("save");
    let find = |b: &[u8], sig: &[u8]| {
        (0x1000..b.len() - 2)
            .find(|&i| &b[i..i + 2] == sig)
            .expect("sig")
    };
    // a subkey list entry pointing back at the root: a cycle
    let mut b = good.clone();
    let lh = find(&b, b"lh");
    b[lh + 4..lh + 8].copy_from_slice(&0x20u32.to_le_bytes());
    assert_eq!(read::parse(&b).err(), Some(read::Bad::Key(0x20)));
    // a subkey count larger than the list
    let mut b = good.clone();
    let root_nk = 0x1000 + 0x20 + 4;
    b[root_nk + 0x14..root_nk + 0x18].copy_from_slice(&5u32.to_le_bytes());
    assert!(read::parse(&b).is_err());
    // a huge value count with no list
    let mut b = good.clone();
    b[root_nk + 0x24..root_nk + 0x28].copy_from_slice(&0x4000_0000u32.to_le_bytes());
    assert!(read::parse(&b).is_err());
    // a bad hbin size and a bad header checksum
    let mut b = good.clone();
    b[0x1008..0x100c].copy_from_slice(&0x10u32.to_le_bytes());
    assert_eq!(read::parse(&b).err(), Some(read::Bad::Bins));
    let mut b = good.clone();
    b[0x30] ^= 1;
    assert_eq!(read::parse(&b).err(), Some(read::Bad::Checksum));
    // a key nested deeper than 512 levels cannot be created, and a file that has one is refused
    let mut deep = Hive::new();
    let mut k = ROOT;
    for _ in 0..crate::regf::MAX_DEPTH {
        k = deep.create(k, &w("d"), None, None, false).expect("level").0;
    }
    assert!(deep.create(k, &w("d"), None, None, false).is_err());
    let file = write::serialize(&deep, 5).expect("deep save");
    assert!(read::parse(&file).is_ok());
}

// ---- the exports, called as C does ----

use crate::{
    ORCloseHive, ORCloseKey, ORCreateHive, ORCreateKey, ORDeleteKey, ORDeleteValue, OREnumKey,
    OREnumValue, ORGetKeySecurity, ORGetValue, ORGetVersion, ORGetVirtualFlags, OROpenHive,
    OROpenKey, ORQueryInfoKey, ORRenameKey, ORSaveHive, ORSetKeySecurity, ORSetValue,
    ORSetVirtualFlags,
};

fn scratch(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("vmmate-offreg-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&d);
    d.join(name)
}

#[test]
fn exports_like_the_ortest_probe() {
    // SAFETY: every pointer below is a live local of the right type and size.
    unsafe {
        let mut h: *mut c_void = core::ptr::null_mut();
        assert_eq!(ORCreateHive(&mut h), 0);
        let (mut k, mut k2, mut disp) = (core::ptr::null_mut(), core::ptr::null_mut(), 0u32);
        let p = wz("REGISTRY\\MACHINE\\Software\\Test");
        assert_eq!(
            ORCreateKey(
                h,
                p.as_ptr(),
                core::ptr::null(),
                0,
                core::ptr::null(),
                &mut k,
                &mut disp
            ),
            0
        );
        assert_eq!(disp, 1);
        let v = 42u32.to_le_bytes();
        assert_eq!(ORSetValue(k, wz("val").as_ptr(), 4, v.as_ptr(), 4), 0);
        assert_eq!(
            ORCreateKey(
                k,
                wz("Sub").as_ptr(),
                wz("MyClass").as_ptr(),
                0,
                core::ptr::null(),
                &mut k2,
                &mut disp
            ),
            0
        );
        let file = scratch("t.dat");
        let _ = std::fs::remove_file(&file);
        let fw = wz(file.to_str().expect("utf8 path"));
        assert_eq!(ORSaveHive(h, fw.as_ptr(), 6, 1), 0);
        assert_eq!(ORSaveHive(h, fw.as_ptr(), 6, 1), err::ALREADY_EXISTS);
        assert_eq!(ORSaveHive(h, fw.as_ptr(), 0, 0), err::INVALID_PARAMETER);
        let mut h2 = core::ptr::null_mut();
        assert_eq!(OROpenHive(fw.as_ptr(), &mut h2), 0);
        let mut k3 = core::ptr::null_mut();
        assert_eq!(OROpenKey(h2, p.as_ptr(), &mut k3), 0);
        assert_eq!(
            OROpenKey(h2, wz("nope").as_ptr(), &mut k3),
            err::FILE_NOT_FOUND
        );
        assert_eq!(OROpenKey(h2, p.as_ptr(), &mut k3), 0);

        // ORGetValue: size query, exact read, short buffer
        let (mut ty, mut cb) = (0u32, 0u32);
        assert_eq!(
            ORGetValue(
                k3,
                core::ptr::null(),
                wz("VAL").as_ptr(),
                &mut ty,
                core::ptr::null_mut(),
                &mut cb
            ),
            0
        );
        assert_eq!((ty, cb), (4, 4));
        let mut out = [0u8; 4];
        assert_eq!(
            ORGetValue(
                h2,
                p.as_ptr(),
                wz("val").as_ptr(),
                &mut ty,
                out.as_mut_ptr().cast(),
                &mut cb
            ),
            0
        );
        assert_eq!(u32::from_le_bytes(out), 42);
        cb = 2;
        assert_eq!(
            ORGetValue(
                k3,
                core::ptr::null(),
                wz("val").as_ptr(),
                &mut ty,
                out.as_mut_ptr().cast(),
                &mut cb
            ),
            err::MORE_DATA
        );
        assert_eq!(cb, 4);

        // ORQueryInfoKey on the root: one subkey, the class of Sub on Test
        let (mut sk, mut vals, mut maxsub, mut sdl) = (0u32, 0u32, 0u32, 0u32);
        let n: *mut c_void = core::ptr::null_mut();
        assert_eq!(
            ORQueryInfoKey(
                h2,
                n.cast(),
                n.cast(),
                &mut sk,
                &mut maxsub,
                n.cast(),
                &mut vals,
                n.cast(),
                n.cast(),
                &mut sdl,
                n
            ),
            0
        );
        assert_eq!((sk, vals, maxsub), (1, 0, 8));
        assert_eq!(sdl as usize, sd::default_root_sd().len());

        // OREnumKey: MORE_DATA asks for the length with the terminator, then succeeds
        let mut name = [0u16; 8];
        let mut cch = 3u32;
        let (mut cls, mut ccls) = ([0u16; 16], 16u32);
        let mut ft = [0u32; 2];
        assert_eq!(
            OREnumKey(
                k3,
                0,
                name.as_mut_ptr(),
                &mut cch,
                cls.as_mut_ptr(),
                &mut ccls,
                ft.as_mut_ptr().cast()
            ),
            err::MORE_DATA
        );
        assert_eq!(cch, 4);
        assert_eq!(
            OREnumKey(
                k3,
                0,
                name.as_mut_ptr(),
                &mut cch,
                cls.as_mut_ptr(),
                &mut ccls,
                ft.as_mut_ptr().cast()
            ),
            0
        );
        assert_eq!((&name[..4], cch), (&w("Sub\0")[..], 3));
        assert_eq!((&cls[..7], ccls), (&w("MyClass")[..], 7));
        assert_ne!(ft, [0, 0]);
        cch = 8;
        assert_eq!(
            OREnumKey(k3, 1, name.as_mut_ptr(), &mut cch, n.cast(), n.cast(), n),
            err::NO_MORE_ITEMS
        );

        // OREnumValue
        let mut vn = [0u16; 8];
        let mut cvn = 8u32;
        let mut data = [0u8; 8];
        let mut cbd = 8u32;
        assert_eq!(
            OREnumValue(
                k3,
                0,
                vn.as_mut_ptr(),
                &mut cvn,
                &mut ty,
                data.as_mut_ptr(),
                &mut cbd
            ),
            0
        );
        assert_eq!((&vn[..3], cvn, ty, cbd), (&w("val")[..], 3, 4, 4));

        // security: size query, then the bytes; set an absolute descriptor (owner only)
        let mut cbs = 0u32;
        assert_eq!(
            ORGetKeySecurity(h2, 0xf, n, &mut cbs),
            err::INSUFFICIENT_BUFFER
        );
        let mut buf = vec![0u8; cbs as usize];
        assert_eq!(
            ORGetKeySecurity(h2, 0xf, buf.as_mut_ptr().cast(), &mut cbs),
            0
        );
        assert_eq!(buf, sd::default_root_sd());
        let system_sid: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0];
        #[repr(C)]
        struct Absolute {
            rev: u8,
            sbz: u8,
            control: u16,
            owner: *const u8,
            group: *const u8,
            sacl: *const u8,
            dacl: *const u8,
        }
        let abs = Absolute {
            rev: 1,
            sbz: 0,
            control: 0,
            owner: system_sid.as_ptr(),
            group: core::ptr::null(),
            sacl: core::ptr::null(),
            dacl: core::ptr::null(),
        };
        assert_eq!(ORSetKeySecurity(k3, 1, (&raw const abs).cast()), 0);
        let mut cbs = 256u32;
        let mut buf = vec![0u8; 256];
        assert_eq!(
            ORGetKeySecurity(k3, 1, buf.as_mut_ptr().cast(), &mut cbs),
            0
        );
        assert_eq!(
            sd::parse(&buf[..cbs as usize]).and_then(|p| p.owner),
            Some(system_sid.to_vec())
        );
        // a self-relative descriptor passed to ORCreateKey
        let mut k4 = core::ptr::null_mut();
        assert_eq!(
            ORCreateKey(
                h2,
                wz("withsd").as_ptr(),
                core::ptr::null(),
                0,
                sd::default_root_sd().as_ptr().cast(),
                &mut k4,
                &mut disp
            ),
            0
        );
        let bad = [2u8, 0, 0, 0x80];
        assert_eq!(
            ORSetKeySecurity(k4, 4, bad.as_ptr().cast()),
            err::INVALID_SECURITY_DESCR
        );

        // virtual flags, rename, delete
        let mut vf = 9u32;
        assert_eq!(ORSetVirtualFlags(k4, 0xa), 0);
        assert_eq!(ORGetVirtualFlags(k4, &mut vf), 0);
        assert_eq!(vf, 0xa);
        assert_eq!(ORRenameKey(k4, wz("renamed").as_ptr()), 0);
        assert_eq!(ORDeleteValue(k3, wz("val").as_ptr()), 0);
        assert_eq!(ORDeleteValue(k3, wz("val").as_ptr()), err::FILE_NOT_FOUND);
        assert_eq!(ORDeleteKey(k3, core::ptr::null()), err::ACCESS_DENIED); // has Sub
        assert_eq!(ORDeleteKey(k3, wz("sub").as_ptr()), 0);
        assert_eq!(ORDeleteKey(k3, core::ptr::null()), 0);
        assert_eq!(
            ORSetValue(k3, wz("x").as_ptr(), 4, v.as_ptr(), 4),
            err::KEY_DELETED
        );

        let (mut ma, mut mi) = (0u32, 9u32);
        ORGetVersion(&mut ma, &mut mi);
        assert_eq!((ma, mi), (1, 0));

        for x in [k, k2, k3, k4] {
            assert_eq!(ORCloseKey(x), 0);
        }
        assert_eq!(ORCloseHive(h), 0);
        assert_eq!(ORCloseHive(h2), 0);
        assert_eq!(ORCloseHive(h2), err::INVALID_HANDLE);
        let _ = std::fs::remove_file(&file);
    }
}

/// With VMMATE_OFFREG_EMIT=<dir>: writes sample hives (1.3 and 1.5) and the expected dump for
/// the independent-parser oracle (scripts/offreg-oracle.py: regipy and python-registry).
#[test]
fn emit_samples_for_the_oracle() {
    let Some(dir) = std::env::var_os("VMMATE_OFFREG_EMIT") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    let h = big_hive();
    let mut lines = Vec::new();
    let mut stack = vec![(ROOT, String::new())];
    while let Some((k, path)) = stack.pop() {
        let key = h.key(k);
        // paths below the root, as the parsers print them (the root is "")
        let p = if k == ROOT {
            String::new()
        } else {
            format!("{path}\\{}", String::from_utf16_lossy(&key.name))
        };
        lines.push(format!("K\t{p}"));
        for v in &key.values {
            let hex: String = v.data.iter().map(|b| format!("{b:02x}")).collect();
            lines.push(format!(
                "V\t{p}\t{}\t{}\t{hex}",
                String::from_utf16_lossy(&v.name),
                v.ty
            ));
        }
        for &c in &key.children {
            stack.push((c, p.clone()));
        }
    }
    lines.sort();
    std::fs::write(dir.join("expected.txt"), lines.join("\n") + "\n").expect("expected");
    std::fs::write(
        dir.join("sample-1.5.dat"),
        write::serialize(&h, 5).expect("1.5"),
    )
    .expect("w");
    std::fs::write(
        dir.join("sample-1.3.dat"),
        write::serialize(&h, 3).expect("1.3"),
    )
    .expect("w");
    // small seeds for the fuzz corpus (under its 64 KB max_len): lh and lf, a class, a link,
    // inline/cell/big data, an ri (600 subkeys), a custom descriptor
    let mut s = Hive::new();
    let (k, _) = s
        .create(ROOT, &w("a\\b"), Some(&w("cls")), None, true)
        .expect("k");
    s.set_value(k, &w("dw"), 4, &[1, 2, 3, 4]).expect("v");
    s.set_value(k, &w("sz"), 1, &[b'x', 0, 0, 0, b'y', 0])
        .expect("v");
    s.set_value(k, &w("\u{e9}big"), 3, &vec![7u8; 20_000])
        .expect("v");
    s.set_virtual_flags(k, 8).expect("virt");
    let mut p = sd::parse(&sd::default_root_sd()).expect("parts");
    p.dacl = Some(Vec::new());
    s.set_security(k, sd::DACL_SECURITY_INFORMATION, &p)
        .expect("sd");
    for minor in [3, 5] {
        let b = write::serialize(&s, minor).expect("s");
        std::fs::write(dir.join(format!("seed-small-1.{minor}.dat")), b).expect("w");
    }
    let mut r = Hive::new();
    for i in 0..600 {
        r.create(ROOT, &w(&format!("{i}")), None, None, false)
            .expect("k");
    }
    std::fs::write(
        dir.join("seed-ri-1.5.dat"),
        write::serialize(&r, 5).expect("r"),
    )
    .expect("w");
}

#[test]
fn review_fixes() {
    // an inherited ACL over 64 KB fails the create (never a descriptor without a DACL)
    let mut h = Hive::new();
    let ace = [
        0u8, 0x02, 20, 0, 0x19, 0, 2, 0, 1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0,
    ];
    let mut acl = vec![2u8, 0, 0, 0, 0, 0, 0, 0];
    let n = 3000usize; // 8 + 3000 * 20 = 60,008 bytes: fits alone
    for _ in 0..n {
        acl.extend_from_slice(&ace);
    }
    let len = acl.len() as u16;
    acl[2..4].copy_from_slice(&len.to_le_bytes());
    acl[4..6].copy_from_slice(&(n as u16).to_le_bytes());
    let parent = sd::Parts {
        dacl: Some(acl.clone()),
        ..sd::Parts::default()
    };
    h.set_security(ROOT, sd::DACL_SECURITY_INFORMATION, &parent)
        .expect("big parent dacl");
    // the creator's own 300 explicit ACEs plus 3000 inherited ones do not fit
    let mut own = vec![2u8, 0, 0, 0, 0, 0, 0, 0];
    for _ in 0..300 {
        own.extend_from_slice(&[
            0u8, 0, 20, 0, 0x19, 0, 2, 0, 1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0,
        ]);
    }
    let len = own.len() as u16;
    own[2..4].copy_from_slice(&len.to_le_bytes());
    own[4..6].copy_from_slice(&300u16.to_le_bytes());
    let creator = sd::Parts {
        dacl: Some(own),
        ..sd::Parts::default()
    };
    assert_eq!(
        h.create(ROOT, &w("k"), None, Some(&creator), false).err(),
        Some(err::INVALID_ACL)
    );
    assert!(h.create(ROOT, &w("k"), None, None, false).is_ok());

    // KEY_PREDEF_HANDLE keys are refused by the reader
    let small = write::serialize(&Hive::new(), 5).expect("save");
    let mut b = small.clone();
    let nk = 0x1000 + 0x20 + 4;
    b[nk + 2] |= 0x40;
    assert!(read::parse(&b).is_err());

    // an unaligned UTF-16 argument
    let hv = api::create_hive().expect("hive");
    let mut raw = vec![0u8; 1];
    raw.extend(wz("Odd").iter().flat_map(|c| c.to_le_bytes()));
    let v = 1u32.to_le_bytes();
    // SAFETY: an odd-aligned NUL-terminated UTF-16 string and 4 bytes of data, both live.
    let r = unsafe {
        crate::ORSetValue(
            hv as *mut c_void,
            raw.as_ptr().add(1).cast(),
            4,
            v.as_ptr(),
            4,
        )
    };
    assert_eq!(r, 0);
    assert_eq!(api::get_value(hv, &[], &w("odd")), Ok((4, v.to_vec())));
    assert_eq!(api::close_hive(hv), err::SUCCESS);
}

#[test]
fn review2_fixes() {
    // a create whose last component fails leaves none of the keys it made
    let mut h = Hive::new();
    let ace = [
        0u8, 0x02, 20, 0, 0x19, 0, 2, 0, 1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0,
    ];
    let mut acl = vec![2u8, 0, 0, 0, 0, 0, 0, 0];
    for _ in 0..3000 {
        acl.extend_from_slice(&ace);
    }
    let len = acl.len() as u16;
    acl[2..4].copy_from_slice(&len.to_le_bytes());
    acl[4..6].copy_from_slice(&3000u16.to_le_bytes());
    h.set_security(
        ROOT,
        sd::DACL_SECURITY_INFORMATION,
        &sd::Parts {
            dacl: Some(acl),
            ..sd::Parts::default()
        },
    )
    .expect("big parent dacl");
    let mut own = vec![2u8, 0, 0, 0, 0, 0, 0, 0];
    for _ in 0..300 {
        own.extend_from_slice(&[
            0u8, 0, 20, 0, 0x19, 0, 2, 0, 1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0,
        ]);
    }
    let len = own.len() as u16;
    own[2..4].copy_from_slice(&len.to_le_bytes());
    own[4..6].copy_from_slice(&300u16.to_le_bytes());
    let creator = sd::Parts {
        dacl: Some(own),
        ..sd::Parts::default()
    };
    assert_eq!(
        h.create(ROOT, &w("a\\b\\k"), None, Some(&creator), false)
            .err(),
        Some(err::INVALID_ACL)
    );
    assert_eq!(h.open(ROOT, &w("a")).err(), Some(err::FILE_NOT_FOUND));
    assert_eq!(h.info(ROOT).map(|i| i.subkeys), Ok(0));

    // deleted keys give their arena slots back: create/delete loops stay bounded
    let mut h = Hive::new();
    for i in 0..1000 {
        let (k, _) = h
            .create(ROOT, &w(&format!("t{i}")), None, None, false)
            .expect("create");
        h.delete(k).expect("delete");
    }
    assert!(h.keys.len() <= 2, "{} arena entries", h.keys.len());

    // ... but never while a handle still names the deleted key
    let hv = api::create_hive().expect("hive");
    let (k, _) = api::create_key(hv, &w("gone"), None, 0, None).expect("key");
    api::delete_key(k, None).expect("delete");
    let (k2, _) = api::create_key(hv, &w("next"), None, 0, None).expect("key2");
    assert_eq!(
        api::set_value(k, &w("v"), 4, &[0; 4]),
        Err(err::KEY_DELETED)
    );
    api::set_value(k2, &w("v"), 4, &[1, 0, 0, 0]).expect("k2 value");
    assert_eq!(api::close_key(k), err::SUCCESS);
    let (k3, _) = api::create_key(hv, &w("third"), None, 0, None).expect("key3");
    assert_eq!(
        api::get_value(hv, &w("next"), &w("v")),
        Ok((4, vec![1, 0, 0, 0]))
    );
    assert_eq!(api::query_info(hv).map(|(_, i)| i.subkeys), Ok(2));
    assert_eq!(api::close_key(k2), err::SUCCESS);
    assert_eq!(api::close_key(k3), err::SUCCESS);
    assert_eq!(api::close_hive(hv), err::SUCCESS);

    // a key name with a backslash is refused by the reader
    let mut h = Hive::new();
    h.create(ROOT, &w("ab"), None, None, false).expect("ab");
    let mut b = write::serialize(&h, 5).expect("save");
    assert!(read::parse(&b).is_ok());
    let at = (0x1000..b.len() - 2)
        .find(|&i| &b[i..i + 2] == b"ab")
        .expect("name");
    b[at + 1] = b'\\';
    assert!(read::parse(&b).is_err());

    // a file past the largest hive is refused before it is read (a sparse file)
    let p = scratch("huge.dat");
    let _ = std::fs::remove_file(&p);
    let f = std::fs::File::create(&p).expect("create");
    f.set_len(crate::imp::MAX_HIVE_FILE + 1).expect("sparse");
    let f = std::fs::File::open(&p).expect("open");
    assert_eq!(crate::imp::read_hive_file(&f).err(), Some(err::BADDB));
    drop(f);
    let _ = std::fs::remove_file(&p);
    let p = scratch("small.dat");
    let _ = std::fs::remove_file(&p);
    std::fs::write(&p, write::serialize(&Hive::new(), 5).expect("save")).expect("write");
    let f = std::fs::File::open(&p).expect("open");
    assert!(crate::imp::read_hive_file(&f).is_ok_and(|b| read::parse(&b).is_ok()));
    let _ = std::fs::remove_file(&p);
}

// ---- ORSaveHive's target versions, and the test file in testdata ----

/// Every Windows version ORSaveHive takes.
const TARGETS: [(u32, u32); 7] = [(5, 1), (5, 2), (6, 0), (6, 1), (6, 2), (6, 3), (10, 0)];

#[test]
fn save_hive_takes_the_listed_versions_only() {
    let h = api::open_hive_bytes(TEST_FILE).expect("open");
    let save = |file: &std::path::Path, (major, minor): (u32, u32)| {
        let p = wz(file.to_str().expect("utf8 path"));
        // SAFETY: an open handle and a live NUL-terminated path.
        unsafe { ORSaveHive(h as *mut c_void, p.as_ptr(), major, minor) }
    };
    for os in TARGETS {
        let file = scratch(&format!("target-{}.{}.dat", os.0, os.1));
        let _ = std::fs::remove_file(&file);
        assert_eq!(save(&file, os), err::SUCCESS, "{os:?}");
        let bytes = std::fs::read(&file).expect("saved");
        check_test_file(&bytes);
        assert_eq!(save(&file, os), err::ALREADY_EXISTS, "{os:?}");
        assert_eq!(save(&file, (7, 0)), err::INVALID_PARAMETER);
        assert_eq!(std::fs::read(&file).expect("kept"), bytes, "{os:?}");
        let _ = std::fs::remove_file(&file);
    }
    let file = scratch("target-unlisted.dat");
    let _ = std::fs::remove_file(&file);
    let grid = (0..=12).flat_map(|major| (0..=12).map(move |minor| (major, minor)));
    for os in grid.chain([(u32::MAX, u32::MAX), (10, u32::MAX), (0x1_0006, 1)]) {
        if TARGETS.contains(&os) {
            continue;
        }
        assert_eq!(save(&file, os), err::INVALID_PARAMETER, "{os:?}");
        assert!(!file.exists(), "{os:?} left a file");
    }
    assert_eq!(api::close_hive(h), err::SUCCESS);
}

/// ORSaveHive's file for every accepted version, opened again with OROpenHive, is the same
/// registry: keys, classes, flags, values (big data included) and descriptors.
#[test]
fn saved_hives_open_again() {
    let want = big_hive();
    for (major, minor) in TARGETS {
        let source = write::serialize(&want, 5).expect("source");
        let h = api::open_hive_bytes(&source).expect("open");
        let file = scratch(&format!("again-{major}.{minor}.dat"));
        let _ = std::fs::remove_file(&file);
        let p = wz(file.to_str().expect("utf8 path"));
        let mut again: *mut c_void = core::ptr::null_mut();
        // SAFETY: open handles, a live NUL-terminated path and a valid out pointer.
        unsafe {
            assert_eq!(ORSaveHive(h as *mut c_void, p.as_ptr(), major, minor), 0);
            assert_eq!(OROpenHive(p.as_ptr(), &mut again), 0);
        }
        // what the reopened hive holds
        let held = api::save_hive(again as usize, 10, 0).expect("held");
        let back = read::parse(&held).expect("parse");
        assert_eq!(dump(&back), dump(&want), "Windows {major}.{minor}");
        assert_eq!(api::close_hive(again as usize), err::SUCCESS);
        assert_eq!(api::close_hive(h), err::SUCCESS);
        let _ = std::fs::remove_file(&file);
    }
}

/// Written by our own writer: VMMATE_OFFREG_EMIT=<dir> cargo test -p vmmate-offreg emit_test_file.
const TEST_FILE: &[u8] = include_bytes!("../testdata/test-hive.dat");
/// 2026-01-01 00:00:00 UTC as a FILETIME.
const TEST_TIME: u64 = 134_116_992_000_000_000;
/// KEY_HIVE_ENTRY | KEY_NO_DELETE (format specification, section "Key node", "Flags").
const TEST_ROOT_FLAGS: u16 = 0x0004 | 0x0008;

const SID_SYSTEM: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0];
const SID_ADMINS: [u8; 16] = [1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 0x20, 2, 0, 0];
const SID_USERS: [u8; 16] = [1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 0x21, 2, 0, 0];

/// An ACL with one entry that allows `mask` to `sid`, inherited by subkeys.
fn one_ace_acl(mask: u32, sid: &[u8]) -> Vec<u8> {
    let ace = 8 + sid.len() as u16;
    let mut a = vec![2, 0];
    a.extend_from_slice(&(8 + ace).to_le_bytes());
    a.extend_from_slice(&[1, 0, 0, 0]);
    a.extend_from_slice(&[0, 2]);
    a.extend_from_slice(&ace.to_le_bytes());
    a.extend_from_slice(&mask.to_le_bytes());
    a.extend_from_slice(sid);
    a
}

/// Owner, group and DACL of the test file's root (full access for SYSTEM) and of its subkey (read
/// access for users).
fn test_security() -> [[Vec<u8>; 3]; 2] {
    [
        [
            SID_ADMINS.to_vec(),
            SID_SYSTEM.to_vec(),
            one_ace_acl(0x000f_003f, &SID_SYSTEM),
        ],
        [
            SID_SYSTEM.to_vec(),
            SID_SYSTEM.to_vec(),
            one_ace_acl(0x0002_0019, &SID_USERS),
        ],
    ]
}

/// A self-relative descriptor (SE_SELF_RELATIVE | SE_DACL_PRESENT) of these three parts.
fn descriptor(parts: &[Vec<u8>; 3]) -> Vec<u8> {
    let [owner, group, dacl] = parts;
    let group_at = 20 + owner.len();
    let mut d = vec![1, 0, 0x04, 0x80];
    for at in [20, group_at, 0, group_at + group.len()] {
        d.extend_from_slice(&(at as u32).to_le_bytes());
    }
    d.extend([owner, group, dacl].into_iter().flatten());
    d
}

fn make_test_file() -> Vec<u8> {
    let [root, empty] = test_security();
    let mut h = Hive::new();
    h.set_root(&w("TestRoot"), None, TEST_TIME, Some(&descriptor(&root)))
        .expect("root");
    h.keys[ROOT as usize].flags |= TEST_ROOT_FLAGS;
    h.add_key(
        ROOT,
        &w("Empty"),
        None,
        TEST_TIME,
        0,
        Some(&descriptor(&empty)),
    )
    .expect("subkey");
    let minor = crate::regf::hive_minor_for_os(10, 0).expect("version");
    let mut b = write::serialize(&h, minor).expect("save");
    // the time of saving, which the checksum doesn't cover
    b[0x200..0x208].copy_from_slice(&TEST_TIME.to_le_bytes());
    b
}

/// The test file's fields, read at the offsets of the format specification and not with our reader.
fn check_test_file(b: &[u8]) {
    let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
    let u32_at = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    let u64_at = |o: usize| u64::from(u32_at(o)) | u64::from(u32_at(o + 4)) << 32;
    // the content of an allocated cell, by its offset in the file
    let cell = |off: u32| {
        let at = 4096 + off as usize;
        assert!((u32_at(at) as i32) < 0, "cell {off:#x} is allocated");
        at + 4
    };

    assert_eq!(&b[..4], b"regf");
    assert_eq!(u32_at(4), u32_at(8), "sequence numbers");
    assert_eq!((u32_at(20), u32_at(24)), (1, 5), "format version");
    assert_eq!((u32_at(28), u32_at(32)), (0, 1), "file type and format");
    assert_eq!(u32_at(36), 0x20, "root position");
    assert_eq!(u32_at(40) as usize, b.len() - 4096, "hive bins size");
    let sum = (0..127).fold(0, |x, i| x ^ u32_at(i * 4));
    assert!(sum != 0 && sum != u32::MAX);
    assert_eq!(u32_at(508), sum, "checksum");
    assert_eq!(&b[4096..4100], b"hbin");

    let root = cell(0x20);
    let list = cell(u32_at(root + 28));
    assert_eq!(&b[list..list + 2], b"lh");
    assert_eq!(u16_at(list + 2), 1);
    let sub_off = u32_at(list + 4);
    let hash = b"EMPTY"
        .iter()
        .fold(0u32, |h, &c| h.wrapping_mul(37).wrapping_add(u32::from(c)));
    assert_eq!(u32_at(list + 8), hash, "name hash");
    let sub = cell(sub_off);

    let compressed_name = 0x0020;
    let keys = [
        (root, "TestRoot", TEST_ROOT_FLAGS, u32::MAX, 1),
        (sub, "Empty", 0, 0x20, 0),
    ];
    let sks = keys.map(|(nk, ..)| u32_at(nk + 44));
    assert_ne!(sks[0], sks[1], "each key has its own descriptor");
    for (i, (nk, name, flags, parent, subkeys)) in keys.into_iter().enumerate() {
        assert_eq!(&b[nk..nk + 2], b"nk", "{name}");
        assert_eq!(u16_at(nk + 2), flags | compressed_name, "{name} flags");
        assert_eq!(u64_at(nk + 4), TEST_TIME, "{name} time");
        assert_eq!(u32_at(nk + 16), parent, "{name} parent");
        assert_eq!((u32_at(nk + 20), u32_at(nk + 24)), (subkeys, 0), "{name}");
        assert_eq!((u32_at(nk + 36), u32_at(nk + 40)), (0, u32::MAX), "{name}");
        assert_eq!(u32_at(nk + 48), u32::MAX, "{name} class");
        assert_eq!(usize::from(u16_at(nk + 72)), name.len());
        assert_eq!(&b[nk + 76..nk + 76 + name.len()], name.as_bytes());

        let sk = cell(sks[i]);
        assert_eq!(&b[sk..sk + 2], b"sk", "{name}");
        let other = sks[1 - i];
        assert_eq!((u32_at(sk + 4), u32_at(sk + 8)), (other, other), "{name}");
        assert_eq!(u32_at(sk + 12), 1, "{name} descriptor references");
        let d = &b[sk + 20..sk + 20 + u32_at(sk + 16) as usize];
        assert_eq!((d[0], d[2], d[3]), (1, 0x04, 0x80), "{name} control");
        assert_eq!(d[12..16], [0; 4], "{name} has no SACL");
        for (field, want) in [4, 8, 16].into_iter().zip(&test_security()[i]) {
            let at = u32_at(sk + 20 + field) as usize;
            assert_eq!(&d[at..at + want.len()], want, "{name} part {field}");
        }
    }
    assert_eq!(u32_at(sub + 28), u32::MAX, "Empty has no subkey list");
}

#[test]
fn test_file_fields() {
    check_test_file(TEST_FILE);
    check_test_file(&make_test_file());
    let h = read::parse(TEST_FILE).expect("our reader");
    assert_eq!(h.live_count(), 2);
    let root = h.key(ROOT);
    assert_eq!((&root.name, root.flags), (&w("TestRoot"), TEST_ROOT_FLAGS));
    let sub = h.key(h.open(ROOT, &w("empty")).expect("subkey"));
    assert_eq!((&sub.name, sub.flags), (&w("Empty"), 0));
    assert!(sub.children.is_empty() && sub.values.is_empty() && root.values.is_empty());
}

/// With VMMATE_OFFREG_EMIT=<dir>: writes the test file, and that hive saved for every accepted
/// Windows version, for scripts/offreg-reader-check.py.
#[test]
fn emit_test_file() {
    let Some(dir) = std::env::var_os("VMMATE_OFFREG_EMIT") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    let b = make_test_file();
    std::fs::write(dir.join("test-hive.dat"), &b).expect("write");
    let h = api::open_hive_bytes(&b).expect("open");
    for (major, minor) in TARGETS {
        let b = api::save_hive(h, major, minor).expect("save");
        std::fs::write(dir.join(format!("saved-for-{major}.{minor}.dat")), b).expect("write");
    }
    assert_eq!(api::close_hive(h), err::SUCCESS);
}

/// The hive that vmmate-server's test `a_hive_of_the_offline_library_loads` reads. Written by
/// VMMATE_OFFREG_EMIT=<dir> cargo test -p vmmate-offreg the_servers_test_hive_is_ours.
#[test]
fn the_servers_test_hive_is_ours() {
    const REG_SZ: u32 = 1;
    let offline = api::create_hive().expect("hive");
    let (tool, _) = api::create_key(offline, &w("Soft\\Tool"), None, 0, None).expect("key");
    let ours: Vec<u8> = wz("ours").iter().flat_map(|c| c.to_le_bytes()).collect();
    api::set_value(tool, &w("Name"), REG_SZ, &ours).expect("value");
    let saved = api::save_hive(offline, 10, 0).expect("save");
    assert_eq!(api::close_hive(offline), err::SUCCESS);
    // the same file with fixed times
    let mut h = read::parse(&saved).expect("parse");
    for k in &mut h.keys {
        k.last_write = TEST_TIME;
    }
    let minor = crate::regf::hive_minor_for_os(10, 0).expect("version");
    let mut b = write::serialize(&h, minor).expect("save");
    b[0x200..0x208].copy_from_slice(&TEST_TIME.to_le_bytes());
    if let Some(dir) = std::env::var_os("VMMATE_OFFREG_EMIT") {
        let dir = std::path::Path::new(&dir);
        std::fs::write(dir.join("offline-hive.dat"), &b).expect("write");
    }
    let kept = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../vmmate-server/testdata/offline-hive.dat"
    ))
    .expect("vmmate-server/testdata/offline-hive.dat");
    assert!(b == kept, "the server's test hive is not what we save");
}
