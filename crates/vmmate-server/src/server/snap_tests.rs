// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The hive snapshot (reg/snap.rs): it rebuilds exactly what the parse
//! builds, is used only for the hives it was made from, and refuses (never panics on) any
//! image that is not one the builder wrote.

use super::build_snapshot;
use super::reg::snap::{self, Sh, Snap};
use super::reg::*;

const T0: i64 = 133_000_000_000_000_000;

/// A lower-case table mapping A-Z to a-z (Wine's three-level layout), `shift` added to the
/// delta of 'Z' to make a different table.
fn casemap(shift: u16) -> Vec<u16> {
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
                m[l3 + lo] = 32 + if c == b'Z' as usize { shift } else { 0 };
            }
        }
        m[l2_0 + hi] = l3 as u16;
    }
    m
}

const SYSTEM: &str = "WINE REGISTRY Version 2\n\
;; All keys relative to \\\\Machine\n\
\n\
#arch=win64\n\
\n\
[Software\\\\Classes\\\\.txt] 1700000000\n\
#time=1d9c0c0c0c0c0c0\n\
@=\"txtfile\"\n\
\"Content Type\"=\"text/plain\"\n\
\n\
[Software\\\\Classes\\\\Wow6432Node\\\\CLSID] 1700000001\n\
#time=1d9c0c0c0c0c0c1\n\
\"bin\"=hex:00,01,02,03,04,05,06,07,08,09,0a,0b,0c,0d,0e,0f,10,11,\\\n\
  12,13\n\
\"dw\"=dword:deadbeef\n\
\"multi\"=str(7):\"a\\0bb\\0\"\n\
\"exp\"=str(2):\"%SystemRoot%\\\\x\"\n\
\"empty\"=hex:\n\
\"odd\"=hex(100):01,02,03\n\
\n\
[Software\\\\Klass] 1700000002\n\
#time=1d9c0c0c0c0c0c2\n\
#class=\"klass\"\n\
\"Content Type\"=\"text/plain\"\n\
\n\
[System\\\\ControlSet001\\\\Control] 1700000003\n\
#time=1d9c0c0c0c0c0c3\n\
\n\
[System\\\\CurrentControlSet] 1700000004\n\
#time=1d9c0c0c0c0c0c4\n\
#link\n\
\"SymbolicLinkValue\"=hex(6):5c,00,52,00\n\
";

const USERDEF: &str = "WINE REGISTRY Version 2\n\
;; All keys relative to \\\\User\\\\.Default\n\
\n\
#arch=win64\n\
\n\
[Control Panel\\\\Desktop] 1700000005\n\
#time=1d9c0c0c0c0c0c5\n\
\"Wallpaper\"=\"\"\n\
";

const USER: &str = "WINE REGISTRY Version 2\n\
;; All keys relative to \\\\User\\\\S-1-5-21-0-0-0-1000\n\
\n\
#arch=win64\n\
\n\
[Software\\\\Wine] 1700000006\n\
#time=1d9c0c0c0c0c0c6\n\
\"Version\"=\"win10\"\n\
\n\
[Software\\\\Wine\\\\Zeta] 1700000007\n\
#time=1d9c0c0c0c0c0c7\n\
\n\
[Software\\\\Wine\\\\alpha] 1700000008\n\
#time=1d9c0c0c0c0c0c8\n\
";

fn texts() -> [Option<&'static [u8]>; 3] {
    [
        Some(SYSTEM.as_bytes()),
        Some(USERDEF.as_bytes()),
        Some(USER.as_bytes()),
    ]
}

fn load(t: [Option<&[u8]>; 3], cm: &[u16], s: Option<&'static Snap>) -> (Reg, bool) {
    let mut r = Reg::new(cm.to_vec(), T0);
    let used = r.init_registry_from(
        &HiveSource::Texts(t),
        &w("User\\S-1-5-21-0-0-0-1000"),
        &[0x8664, 0x14c],
        PrefixType::B64,
        s,
        None,
    );
    (r, used)
}

fn leak(img: &[u8]) -> &'static [u8] {
    Box::leak(img.to_vec().into_boxed_slice())
}

fn open(img: &[u8]) -> Result<&'static Snap, String> {
    Snap::validate(leak(img)).map(|s| &*Box::leak(Box::new(s)))
}

/// Recompute an image's own sha256 after an edit (what an attacker with write access to the
/// file could do; the checksum only guards against accidents).
fn reseal(img: &mut [u8]) {
    img[88..120].fill(0);
    let h = snap::sha256(img);
    img[88..120].copy_from_slice(&h);
}

fn saved(r: &mut Reg) -> Vec<Vec<u8>> {
    r.branches
        .clone()
        .iter()
        .map(|b| r.save_all_subkeys(b.key))
        .collect()
}

#[test]
fn slices_stay_small() {
    assert_eq!(std::mem::size_of::<Sh<u16>>(), 16);
    assert_eq!(std::mem::size_of::<Option<Sh<u16>>>(), 16);
    assert_eq!(std::mem::size_of::<Value>(), 40);
    let a: Sh<u16> = w("abc").into();
    let b = a.clone();
    assert_eq!(&*b, &w("abc")[..]);
    assert!(!a.is_shared());
    static S: [u16; 2] = [1, 2];
    let s = Sh::shared(&S);
    assert!(s.is_shared() && s.clone().is_shared() && *s == [1, 2]);
    assert_eq!(&*Sh::<u8>::default(), &[] as &[u8]);
}

#[test]
fn snapshot_rebuilds_the_parse() {
    let cm = casemap(0);
    let img = build_snapshot(texts(), &cm).expect("snapshot");
    let s = open(&img).expect("valid");
    let (mut parsed, used0) = load(texts(), &cm, None);
    let (mut from, used) = load(texts(), &cm, Some(s));
    assert!(!used0 && used);
    from.same_as(&parsed).unwrap();
    assert_eq!(saved(&mut from), saved(&mut parsed));
    assert!(from.shared_slices() > 10);
    // the subkey order is the casemap's ("alpha" before "Zeta")
    let wine = from.branches[2].key;
    let wine = from.k(wine).subkeys[0];
    let wine = from.k(wine).subkeys[0];
    let names: Vec<String> = from
        .k(wine)
        .subkeys
        .iter()
        .map(|&k| String::from_utf16_lossy(from.k(k).name.as_deref().unwrap()))
        .collect();
    assert_eq!(names, ["alpha", "Zeta"]);
}

#[test]
fn snapshot_is_used_only_for_its_hives_and_casemap() {
    let cm = casemap(0);
    let img = build_snapshot(texts(), &cm).unwrap();
    let s = open(&img).unwrap();
    // one changed byte in user.reg (what a guest that wrote its hive gets): parsed instead
    let changed = USER.replace("win10", "win11");
    let t = [texts()[0], texts()[1], Some(changed.as_bytes())];
    let (from, used) = load(t, &cm, Some(s));
    let (parsed, _) = load(t, &cm, None);
    assert!(!used);
    assert_eq!(from.stats.snapshot_files, 0);
    from.same_as(&parsed).unwrap();
    // ... sharing the snapshot's copies of every name and datum the two have in common
    assert!(from.stats.interned > 10 && from.shared_slices() as u64 == from.stats.interned);
    let k = from.branches[2].key;
    let wine = from.k(from.k(k).subkeys[0]).subkeys[0];
    let v = &from.k(wine).values[0];
    assert!(v.name.is_shared() && !v.data.as_ref().unwrap().is_shared());
    // a file gone
    let (_, used) = load([texts()[0], None, texts()[2]], &cm, Some(s));
    assert!(!used);
    // another casemap
    let (_, used) = load(texts(), &casemap(1), Some(s));
    assert!(!used);
}

#[test]
fn writes_copy_out_of_the_snapshot() {
    let cm = casemap(0);
    let img = build_snapshot(texts(), &cm).unwrap();
    let s = open(&img).unwrap();
    let (mut r, used) = load(texts(), &cm, Some(s));
    assert!(used);
    let before = r.shared_slices();
    let k = r
        .create_key_recursive(r.branches[2].key, &w("Software\\Wine"), T0)
        .unwrap();
    assert!(r.k(k).values[0].data.as_ref().unwrap().is_shared());
    r.set_value(k, &w("Version"), REG_SZ, &u16s_bytes(&w("win7\0")));
    let v = &r.k(k).values[0];
    assert!(!v.data.as_ref().unwrap().is_shared() && v.name.is_shared());
    assert_eq!(r.shared_slices(), before - 1);
    // a new value next to shared ones, then the whole key saved
    r.set_value(k, &w("New"), REG_DWORD, &7u32.to_le_bytes());
    let text = String::from_utf8(r.save_all_subkeys(r.branches[2].key)).unwrap();
    assert!(text.contains("\"Version\"=\"win7\"") && text.contains("\"New\"=dword:00000007"));
}

#[test]
fn keys_without_a_time_are_not_snapshotted() {
    let user = USER.replace(
        "[Software\\\\Wine\\\\alpha] 1700000008\n#time=1d9c0c0c0c0c0c8\n",
        "[Software\\\\Wine\\\\alpha]\n",
    );
    assert_ne!(user, USER);
    let t = [texts()[0], texts()[1], Some(user.as_bytes())];
    let e = build_snapshot(t, &casemap(0)).unwrap_err();
    assert!(e.contains("time"), "{e}");
}

#[test]
fn malformed_hives_are_not_snapshotted() {
    let user = format!("{USER}garbage line\n");
    let t = [texts()[0], texts()[1], Some(user.as_bytes())];
    assert!(build_snapshot(t, &casemap(0)).is_err());
    let t = [texts()[0], None, texts()[2]];
    assert!(build_snapshot(t, &casemap(0)).is_err());
    let t = [Some(&b"not a registry"[..]), texts()[1], texts()[2]];
    assert!(build_snapshot(t, &casemap(0)).is_err());
}

#[test]
fn damaged_images_are_refused() {
    let cm = casemap(0);
    let img = build_snapshot(texts(), &cm).unwrap();
    // truncated, or any byte changed without resealing: the checksum or the bounds refuse it
    for n in [0, 10, 191, 223, 224, img.len() - 1] {
        assert!(open(&img[..n]).is_err(), "truncated to {n}");
    }
    let mut longer = img.clone();
    longer.push(0);
    assert!(open(&longer).is_err());
    for i in (0..img.len()).step_by(7) {
        let mut b = img.clone();
        b[i] ^= 0x40;
        assert!(open(&b).is_err(), "byte {i}");
    }
}

#[test]
fn forged_images_never_panic() {
    // Resealed edits (as someone able to write the cache could make): validation either
    // refuses them or yields a snapshot the loader rebuilds without panicking.
    let cm = casemap(0);
    let img = build_snapshot(texts(), &cm).unwrap();
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut rnd = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut accepted = 0;
    let changed = USER.replace("win10", "win11");
    let other = [texts()[0], texts()[1], Some(changed.as_bytes())];
    let (plain, _) = load(other, &cm, None);
    for round in 0..4000 {
        let mut b = img.clone();
        let edits = 1 + (round % 3);
        for _ in 0..edits {
            // past the magic and version, and mostly into the record areas
            let i = 8 + (rnd() as usize) % (b.len() - 8);
            let v = rnd();
            match v % 4 {
                0 => b[i] = (v >> 8) as u8,
                1 => b[i] ^= 1 << ((v >> 8) % 8),
                2 if i + 4 <= b.len() => b[i..i + 4].copy_from_slice(&u32::MAX.to_le_bytes()),
                _ if i + 4 <= b.len() => {
                    b[i..i + 4].copy_from_slice(&((v >> 16) as u32 % 64).to_le_bytes())
                }
                _ => {}
            }
        }
        reseal(&mut b);
        if let Ok(s) = open(&b) {
            accepted += 1;
            // other hives are parsed: whatever the image holds, the result is the parse's
            let (r, _) = load(other, &cm, Some(s));
            r.same_as(&plain).unwrap();
            let (r, _) = load(texts(), &cm, Some(s));
            // whatever it loaded is a consistent tree: every child's parent lists it
            for (id, k) in r.keys.iter().enumerate() {
                let Some(k) = k else { continue };
                for &c in k.subkeys.iter() {
                    assert_eq!(r.k(c).parent, Some(id as KeyId));
                }
            }
        }
    }
    // some edits (string bytes, times, value data) are content, not structure
    assert!(accepted > 0);
}

#[test]
fn open_refuses_links_and_shared_writable_files() {
    use std::os::unix::fs::PermissionsExt;
    let cm = casemap(0);
    let img = build_snapshot(texts(), &cm).unwrap();
    let d = std::env::temp_dir().join(format!("vmm-snap-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let f = d.join("a.snap");
    std::fs::write(&f, &img).unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o444)).unwrap();
    let s = Snap::open(&f).expect("opens");
    // the same file again: the same mapping
    assert!(std::ptr::eq(s, Snap::open(&f).unwrap()));
    let l = d.join("link.snap");
    std::os::unix::fs::symlink(&f, &l).unwrap();
    assert!(Snap::open(&l).is_err());
    let g = d.join("g.snap");
    std::fs::write(&g, &img).unwrap();
    std::fs::set_permissions(&g, std::fs::Permissions::from_mode(0o666)).unwrap();
    assert!(Snap::open(&g).is_err());
    assert!(Snap::open(&d).is_err());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn hive_key_of_a_directory_matches_the_texts() {
    let d = std::env::temp_dir().join(format!("vmm-snap-key-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("system.reg"), SYSTEM).unwrap();
    std::fs::write(d.join("user.reg"), USER).unwrap();
    let t = [texts()[0], None, texts()[2]];
    assert_eq!(snap::hive_key_of_dir(&d, None), Some(snap::hive_key(t)));
    let lens = [SYSTEM.len() as u64, snap::ABSENT, USER.len() as u64];
    assert_eq!(
        snap::hive_key_of_dir(&d, Some(lens)),
        Some(snap::hive_key(t))
    );
    let other = [SYSTEM.len() as u64, snap::ABSENT, USER.len() as u64 + 1];
    assert_eq!(snap::hive_key_of_dir(&d, Some(other)), None);
    assert_ne!(snap::hive_key(t), snap::hive_key(texts()));
    // the key the controller computes (crates/vmmate hivesnap.rs) is pinned here
    let empty = snap::hive_key([None, None, None]);
    let mut h = snap::Sha256::new();
    h.update(b"vmmate hive key v1\0");
    h.update(&[0, 0, 0]);
    assert_eq!(empty, h.finish());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn mutated_hives_build_a_faithful_snapshot_or_none() {
    // Hive files are guest-writable: thousands of mutated texts either give no snapshot or one
    // that rebuilds exactly their parse (build_snapshot checks that itself, and so does this
    // test), and the original hives' snapshot shared into their parse changes nothing. Never
    // a panic.
    let cm = casemap(0);
    let base = build_snapshot(texts(), &cm).unwrap();
    let s = open(&base).unwrap();
    let mut x: u64 = 0x2545_f491_4f6c_dd1d;
    let mut rnd = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    const BYTES: &[u8] = b"[]\\\"@=#:,\n\r\0;abZz09-hex(2)dword:str(7)time=class=link ";
    let (mut built, mut refused) = (0, 0);
    for round in 0..3000 {
        let f = round % 3;
        let mut t: Vec<Vec<u8>> = texts().iter().map(|t| t.unwrap().to_vec()).collect();
        for _ in 0..1 + rnd() % 4 {
            let b = &mut t[f];
            let i = (rnd() as usize) % (b.len() + 1);
            match rnd() % 3 {
                0 if i < b.len() => b[i] = BYTES[(rnd() as usize) % BYTES.len()],
                1 if i < b.len() => {
                    b.remove(i);
                }
                _ => b.insert(i, BYTES[(rnd() as usize) % BYTES.len()]),
            }
        }
        let m = [Some(&t[0][..]), Some(&t[1][..]), Some(&t[2][..])];
        match build_snapshot(m, &cm) {
            Ok(img) => {
                built += 1;
                let s2 = open(&img).expect("a built image validates");
                let (a, used) = load(m, &cm, Some(s2));
                let (b, _) = load(m, &cm, None);
                assert!(used);
                a.same_as(&b).unwrap();
            }
            Err(_) => refused += 1,
        }
        let (a, _) = load(m, &cm, Some(s));
        let (b, _) = load(m, &cm, None);
        a.same_as(&b).unwrap();
    }
    assert!(built > 0 && refused > 0, "{built} built, {refused} refused");
}
