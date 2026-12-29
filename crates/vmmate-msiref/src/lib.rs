//! vmmate-msiref: whether Wine's msi may delete a file during RemoveFiles, asked by the msi glue
//! (engine/patches/0268, `VMMATE_MSIREF=1`) only for a file Wine has already decided to remove
//! (docs/designs/msi-refcount.md).
//!
//! Windows Installer keeps a file another product still uses through two reference counts. A
//! component GUID shared by several products is counted by its client registrations
//! (`Installer\UserData\<sid>\Components\<component>\<product>`), which Wine's msi already
//! honours (`num_clients`). A file shared under *different* component GUIDs is counted only by the
//! legacy SharedDLLs count of its path (`HKLM\...\CurrentVersion\SharedDLLs`): Windows removes the
//! file only when that count drops to zero. Wine computes the count (action.c `refcount_component`)
//! but RemoveFiles never reads it, so an older Visual C++ redistributable removed by a major upgrade
//! deletes the `vcruntime140.dll` a newer one (a different component GUID) just wrote
//! (The Alters).
//!
//! [`decide`] keeps the file when:
//! 1. another installed product has a component registered with this path as its key path (the
//!    owner the SharedDLLs count would have named had every installer kept it, as Windows' Visual C++
//!    runtimes rely on; a superset of Windows, which only fails safe: a file is left, never lost).
//!    Reported as [`Keep::SharedDlls`] when the count agrees, else [`Keep::OtherOwner`];
//! 2. its SharedDLLs count, after this package's own decrement (ProcessComponents runs before
//!    RemoveFiles), is still above zero (Windows' rule) **and** something corroborates it: the file
//!    on disk is not the version this package installed. Wine's `refcount_component` adds one on
//!    every ProcessComponents that installs a feature, repairs included (Windows counts only the
//!    first install), so after a repair the last owner's count never reaches zero; a bare count
//!    would keep that file forever. A count held by a non-MSI installer over a file of the same
//!    version is therefore not honoured (Wine never honoured any count);
//! 3. the file on disk is newer than the one this package installed (Wine's own guard in
//!    RemoveFiles, made independent of version.dll: the PE resource is read here, a few small reads).
//!
//! Everything else is deleted as before. The rules are pure over [`Facts`]; `win` reads them from
//! the registry and the file.

pub mod pe;

use std::collections::HashMap;

/// The ABI version the glue checks (`vmmate_msiref_version`).
pub const ABI_VERSION: u32 = 1;

/// Why a file is kept (the glue logs the number), or [`Keep::Delete`].
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    Delete = 0,
    SharedDlls = 1,
    OtherOwner = 2,
    NewerOnDisk = 3,
}

/// A squashed GUID (msi's registry form: 32 upper-case hex digits).
pub type Squashed = [u16; 32];

/// The permanent client a component gets for `msidbComponentAttributesPermanent` (always an owner).
pub const PERMANENT: Squashed = [b'0' as u16; 32];

/// msi's squash of `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}`: the first three groups reversed, the
/// last two byte-swapped pairwise. Upper case, as msi writes it. None for anything else.
#[must_use]
pub fn squash_guid(g: &[u16]) -> Option<Squashed> {
    let g = g.strip_suffix(&[0]).unwrap_or(g);
    if g.len() != 38 || g[0] != u16::from(b'{') || g[37] != u16::from(b'}') {
        return None;
    }
    for i in [9, 14, 19, 24] {
        if g[i] != u16::from(b'-') {
            return None;
        }
    }
    let hex = |c: u16| -> Option<u16> {
        let c = u8::try_from(c).ok()?;
        c.is_ascii_hexdigit()
            .then(|| u16::from(c.to_ascii_uppercase()))
    };
    let mut out = [0u16; 32];
    let mut n = 0;
    let mut put = |c: u16| -> Option<()> {
        out[n] = hex(c)?;
        n += 1;
        Some(())
    };
    for i in (1..9).rev() {
        put(g[i])?;
    }
    for i in (10..14).rev() {
        put(g[i])?;
    }
    for i in (15..19).rev() {
        put(g[i])?;
    }
    for start in [20, 22, 25, 27, 29, 31, 33, 35] {
        put(g[start + 1])?;
        put(g[start])?;
    }
    Some(out)
}

/// A squashed GUID as written in the registry (32 hex digits, either case), upper-cased.
#[must_use]
pub fn parse_squashed(s: &[u16]) -> Option<Squashed> {
    let s = s.strip_suffix(&[0]).unwrap_or(s);
    if s.len() != 32 {
        return None;
    }
    let mut out = [0u16; 32];
    for (o, &c) in out.iter_mut().zip(s) {
        let b = u8::try_from(c).ok().filter(u8::is_ascii_hexdigit)?;
        *o = u16::from(b.to_ascii_uppercase());
    }
    Some(out)
}

/// A key path that names a file (`X:\...`; msi writes `X?\...` for some states), folded for
/// comparison: upper case (the registry's and the file system's case rule), `/` as `\`, `?` as
/// `:`, trailing NULs dropped. None for registry key paths (`01:\...`), assemblies (`<\...`)
/// and anything else.
#[must_use]
pub fn fold_path(p: &[u16]) -> Option<Vec<u16>> {
    let end = p.iter().position(|&c| c == 0).unwrap_or(p.len());
    let p = &p[..end];
    if p.len() < 4 {
        return None;
    }
    let drive = u8::try_from(p[0]).ok().filter(u8::is_ascii_alphabetic)?;
    if !matches!(p[1], 0x3a | 0x3f) || !matches!(p[2], 0x5c | 0x2f) {
        return None;
    }
    let mut out = Vec::with_capacity(p.len());
    out.push(u16::from(drive.to_ascii_uppercase()));
    out.push(u16::from(b':'));
    for &c in &p[2..] {
        out.push(match c {
            0x2f => 0x5c,
            c => upcase(c),
        });
    }
    Some(out)
}

fn upcase(c: u16) -> u16 {
    if c < 0x80 {
        return u16::from(u8::try_from(c).unwrap_or(0).to_ascii_uppercase());
    }
    let Some(ch) = char::from_u32(u32::from(c)) else {
        return c;
    };
    let mut up = ch.to_uppercase();
    match (up.next(), up.next()) {
        (Some(u), None) => u16::try_from(u32::from(u)).unwrap_or(c),
        _ => c,
    }
}

/// A File table version (`a.b.c.d`, one to four decimal fields, each at most 65535) as
/// `ms << 32 | ls` like VS_FIXEDFILEINFO. None for a companion file's key or anything not a version.
#[must_use]
pub fn parse_version(s: &[u16]) -> Option<u64> {
    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    let s = &s[..end];
    if s.is_empty() {
        return None;
    }
    let mut parts = [0u64; 4];
    for (n, field) in s.split(|&c| c == u16::from(b'.')).enumerate() {
        if n == 4 || field.is_empty() || field.len() > 5 {
            return None;
        }
        let mut v = 0u64;
        for &c in field {
            let d = u8::try_from(c).ok().filter(u8::is_ascii_digit)?;
            v = v * 10 + u64::from(d - b'0');
        }
        if v > 0xffff {
            return None;
        }
        parts[n] = v;
    }
    Some(parts[0] << 48 | parts[1] << 32 | parts[2] << 16 | parts[3])
}

/// The component registrations of every installed product (`UserData\<sid>\Components`), by
/// folded key path.
#[derive(Default, Debug)]
pub struct Registrations {
    by_path: HashMap<Vec<u16>, Vec<Owner>>,
}

/// One client of a component: the user (SID) it was installed for and its product.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Owner {
    pub sid: Vec<u16>,
    pub product: Squashed,
}

impl Registrations {
    /// One value of a component key: `product` (its name) registered `key_path` (its data). Values
    /// that are not a squashed product or not a file key path are skipped.
    pub fn add(&mut self, sid: &[u16], product: &[u16], key_path: &[u16]) {
        let (Some(product), Some(path)) = (parse_squashed(product), fold_path(key_path)) else {
            return;
        };
        let owner = Owner {
            sid: sid.to_vec(),
            product,
        };
        let v = self.by_path.entry(path).or_default();
        if !v.contains(&owner) {
            v.push(owner);
        }
    }

    /// The registrations at `path` (folded) of products other than `me`.
    pub fn others<'a>(&'a self, path: &[u16], me: &'a Squashed) -> impl Iterator<Item = &'a Owner> {
        self.by_path
            .get(path)
            .into_iter()
            .flatten()
            .filter(move |o| &o.product != me)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.by_path.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_path.is_empty()
    }
}

/// What [`decide`] needs to know about the machine. `folded` is a [`fold_path`] key and `me` the
/// squashed ProductCode of the package whose RemoveFiles asks (a live implementation may read the
/// registry once per package).
pub trait Facts {
    /// The SharedDLLs count of the file (the highest of the registry views; 0 when there is none).
    fn shared_count(&mut self, folded: &[u16], me: &Squashed) -> u32;
    /// Whether a product other than `me` that is still installed (or the permanent client) has a
    /// component registered with `folded` as its key path.
    fn other_owner(&mut self, folded: &[u16], me: &Squashed) -> bool;
    /// The file version of the file at `path` (`ms << 32 | ls`), None when unreadable.
    fn disk_version(&mut self, path: &[u16]) -> Option<u64>;
}

/// Whether the file at `path` that the package `product` installed with File table version
/// `version` stays (see the crate docs for the rules, checked cheapest first).
pub fn decide(f: &mut impl Facts, path: &[u16], version: Option<&[u16]>, product: &[u16]) -> Keep {
    let (Some(folded), Some(me)) = (fold_path(path), squash_guid(product)) else {
        return Keep::Delete;
    };
    let counted = f.shared_count(&folded, &me) > 0;
    if f.other_owner(&folded, &me) {
        return if counted {
            Keep::SharedDlls
        } else {
            Keep::OtherOwner
        };
    }
    let Some(mine) = version.and_then(parse_version) else {
        return Keep::Delete;
    };
    match f.disk_version(path) {
        Some(disk) if counted && disk != mine => Keep::SharedDlls,
        Some(disk) if disk > mine => Keep::NewerOnDisk,
        _ => Keep::Delete,
    }
}

#[cfg(windows)]
pub mod win;

#[cfg(test)]
mod sim;

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn squash_is_msis_registry_form() {
        let s = squash_guid(&w("{12345678-90AB-CDEF-1234-567890ABCDEF}")).unwrap();
        assert_eq!(
            String::from_utf16(&s).unwrap(),
            "87654321BA09FEDC2143658709BADCFE"
        );
        let lower = squash_guid(&w("{12345678-90ab-cdef-1234-567890abcdef}")).unwrap();
        assert_eq!(s, lower);
        let mut z = w("{12345678-90AB-CDEF-1234-567890ABCDEF}");
        z.push(0);
        assert_eq!(squash_guid(&z), Some(s));
        for bad in [
            "",
            "12345678-90AB-CDEF-1234-567890ABCDEF",
            "{12345678-90AB-CDEF-1234-567890ABCDEG}",
            "{12345678+90AB-CDEF-1234-567890ABCDEF}",
            "{12345678-90AB-CDEF-1234-567890ABCDEF}x",
        ] {
            assert_eq!(squash_guid(&w(bad)), None, "{bad}");
        }
        assert_eq!(
            parse_squashed(&w("87654321ba09fedc2143658709badcfe")),
            Some(s)
        );
        assert_eq!(parse_squashed(&w("87654321ba09fedc2143658709badcf")), None);
        assert_eq!(parse_squashed(&w("87654321ba09fedc2143658709badcfg")), None);
        assert_eq!(parse_squashed(&PERMANENT), Some(PERMANENT));
    }

    #[test]
    fn fold_keeps_file_key_paths_only() {
        let f = |s: &str| fold_path(&w(s)).map(|v| String::from_utf16(&v).unwrap());
        assert_eq!(
            f("c:\\windows\\System32\\vcruntime140.dll").as_deref(),
            Some("C:\\WINDOWS\\SYSTEM32\\VCRUNTIME140.DLL")
        );
        assert_eq!(f("C?\\a\\b.dll").as_deref(), Some("C:\\A\\B.DLL"));
        assert_eq!(f("C:/a/b.dll").as_deref(), Some("C:\\A\\B.DLL"));
        assert_eq!(
            f("C:\\Ünïcode\\ß.dll").as_deref(),
            Some("C:\\ÜNÏCODE\\ß.DLL")
        );
        for not_a_file in [
            "01:\\Software\\x",
            "02:\\Software\\x",
            "<\\assembly",
            "C:",
            "",
            "\\\\srv\\s\\x",
        ] {
            assert_eq!(f(not_a_file), None, "{not_a_file}");
        }
        let mut nul = w("C:\\x.dll");
        nul.extend([0, 0]);
        assert_eq!(fold_path(&nul), fold_path(&w("c:\\X.DLL")));
    }

    #[test]
    fn versions_are_file_table_versions() {
        let v = |s: &str| parse_version(&w(s));
        assert_eq!(v("14.28.29334.0"), Some(14 << 48 | 28 << 32 | 29334 << 16));
        assert_eq!(v("14.51.36247.0"), Some(14 << 48 | 51 << 32 | 36247 << 16));
        assert_eq!(v("1"), Some(1 << 48));
        assert_eq!(v("1.2"), Some(1 << 48 | 2 << 32));
        assert_eq!(v("65535.65535.65535.65535"), Some(u64::MAX));
        for bad in [
            "",
            "vcruntime140.dll",
            "1..2",
            "1.2.3.4.5",
            "65536",
            "1.2.",
            "-1",
            "1.2.3.400000",
        ] {
            assert_eq!(v(bad), None, "{bad}");
        }
        assert!(v("14.51.36247.0") > v("14.28.29334.0"));
        assert!(v("10.0.0.0") > v("9.65535.65535.65535"));
    }

    #[test]
    fn registrations_skip_my_product_and_non_files() {
        let mut r = Registrations::default();
        let a = w("BF6986A2000000000000000000000000");
        let b = w("0000000000000000000000000000000B");
        let sys = w("S-1-5-18");
        r.add(&sys, &a, &w("C:\\Windows\\system32\\vcruntime140.dll"));
        r.add(&sys, &a, &w("c:\\windows\\SYSTEM32\\vcruntime140.dll"));
        r.add(&sys, &b, &w("C:\\windows\\system32\\VCRUNTIME140.dll"));
        r.add(&sys, &b, &w("01:\\Software\\Microsoft\\x"));
        r.add(&sys, &w("not-a-product"), &w("C:\\x.dll"));
        assert_eq!(r.len(), 1);
        let path = fold_path(&w("C:\\WINDOWS\\SYSTEM32\\vcruntime140.dll")).unwrap();
        let me_a = parse_squashed(&a).unwrap();
        let me_b = parse_squashed(&b).unwrap();
        assert_eq!(
            r.others(&path, &me_a)
                .map(|o| o.product)
                .collect::<Vec<_>>(),
            [me_b]
        );
        assert_eq!(
            r.others(&path, &me_b)
                .map(|o| o.product)
                .collect::<Vec<_>>(),
            [me_a]
        );
        assert_eq!(
            r.others(&fold_path(&w("C:\\y.dll")).unwrap(), &me_a)
                .count(),
            0
        );
    }

    /// Facts from fixed answers, counting what was asked (the cheap rules run first).
    #[derive(Default)]
    pub(crate) struct Fixed {
        pub shared: u32,
        pub disk: Option<u64>,
        pub owner: bool,
        pub asked: Vec<&'static str>,
    }

    impl Facts for Fixed {
        fn shared_count(&mut self, _: &[u16], _: &Squashed) -> u32 {
            self.asked.push("shared");
            self.shared
        }
        fn other_owner(&mut self, _: &[u16], _: &Squashed) -> bool {
            self.asked.push("owner");
            self.owner
        }
        fn disk_version(&mut self, _: &[u16]) -> Option<u64> {
            self.asked.push("disk");
            self.disk
        }
    }

    const P: &str = "{A26896FB-0000-0000-0000-000000000001}";
    const F: &str = "C:\\windows\\system32\\vcruntime140.dll";

    #[test]
    fn decide_rules_in_order() {
        let v1428 = w("14.28.29334.0");
        let d1451 = parse_version(&w("14.51.36247.0"));
        let run = |mut f: Fixed, ver: Option<&[u16]>| (decide(&mut f, &w(F), ver, &w(P)), f.asked);

        assert_eq!(
            run(Fixed::default(), Some(&v1428)),
            (Keep::Delete, vec!["shared", "owner", "disk"])
        );
        // a bare count (the same version on disk, or none readable, or unversioned): Wine's repair
        // drift, deleted
        let same = parse_version(&v1428);
        for (disk, ver) in [(same, Some(&v1428)), (None, Some(&v1428)), (d1451, None)] {
            let f = Fixed {
                shared: 1,
                disk,
                ..Fixed::default()
            };
            assert_eq!(
                run(f, ver.map(Vec::as_slice)).0,
                Keep::Delete,
                "{disk:?} {ver:?}"
            );
        }
        // a count corroborated by another owner, or by a different file on disk (older or newer)
        let shared = |owner, disk| Fixed {
            shared: 2,
            owner,
            disk,
            ..Fixed::default()
        };
        assert_eq!(
            run(shared(true, same), Some(&v1428)),
            (Keep::SharedDlls, vec!["shared", "owner"])
        );
        assert_eq!(run(shared(false, d1451), Some(&v1428)).0, Keep::SharedDlls);
        assert_eq!(
            run(shared(false, parse_version(&w("14.0.0.0"))), Some(&v1428)).0,
            Keep::SharedDlls
        );
        assert_eq!(
            run(
                Fixed {
                    disk: d1451,
                    ..Fixed::default()
                },
                Some(&v1428)
            ),
            (Keep::NewerOnDisk, vec!["shared", "owner", "disk"])
        );
        assert_eq!(
            run(
                Fixed {
                    owner: true,
                    disk: d1451,
                    ..Fixed::default()
                },
                Some(&v1428)
            ),
            (Keep::OtherOwner, vec!["shared", "owner"])
        );
        // the same version on disk (another architecture's build of it) is not newer: the owner decides
        let same = parse_version(&v1428);
        assert_eq!(
            run(
                Fixed {
                    disk: same,
                    ..Fixed::default()
                },
                Some(&v1428)
            )
            .0,
            Keep::Delete
        );
        assert_eq!(
            run(
                Fixed {
                    disk: same,
                    owner: true,
                    ..Fixed::default()
                },
                Some(&v1428)
            )
            .0,
            Keep::OtherOwner
        );
        // an older file on disk with another owner: still that owner's
        let old = parse_version(&w("14.0.0.0"));
        assert_eq!(
            run(
                Fixed {
                    disk: old,
                    owner: true,
                    ..Fixed::default()
                },
                Some(&v1428)
            )
            .0,
            Keep::OtherOwner
        );
        // unversioned (or a companion file's key): no version rule, no disk read
        assert_eq!(
            run(
                Fixed {
                    disk: d1451,
                    ..Fixed::default()
                },
                None
            ),
            (Keep::Delete, vec!["shared", "owner"])
        );
        assert_eq!(
            run(
                Fixed {
                    disk: d1451,
                    ..Fixed::default()
                },
                Some(&w("vcruntime140_1.dll"))
            )
            .0,
            Keep::Delete
        );
        // unreadable disk version
        assert_eq!(run(Fixed::default(), Some(&v1428)).0, Keep::Delete);
    }

    #[test]
    fn decide_deletes_what_is_not_a_file_or_has_no_product() {
        let mut f = Fixed {
            shared: 5,
            owner: true,
            ..Fixed::default()
        };
        assert_eq!(
            decide(&mut f, &w("01:\\Software\\x"), None, &w(P)),
            Keep::Delete
        );
        assert!(f.asked.is_empty());
        let mut f = Fixed {
            owner: true,
            ..Fixed::default()
        };
        assert_eq!(decide(&mut f, &w(F), None, &w("not a guid")), Keep::Delete);
        assert!(f.asked.is_empty());
    }
}
