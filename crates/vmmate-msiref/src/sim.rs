//! A model of Wine's msi (CrossOver 26.3 dlls/msi: action.c `refcount_component`, `ProcessComponents`,
//! `msi_get_component_action`'s client count; files.c `ACTION_RemoveFiles`) over synthetic component
//! tables, run with and without the guard. The Alters' sequence is the first case.

use std::collections::{BTreeMap, BTreeSet};

use crate::{Facts, Keep, Squashed, decide, fold_path, parse_version, squash_guid};

const SHARED_DLL_REF_COUNT: u32 = 0x8;
const PERMANENT: u32 = 0x10;

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

#[derive(Clone)]
struct Comp {
    guid: &'static str,
    attrs: u32,
    path: &'static str,
    version: &'static str,
}

#[derive(Clone)]
struct Package {
    product: &'static str,
    comps: Vec<Comp>,
}

#[derive(Default)]
struct Machine {
    /// SharedDLLs, by folded path
    shared: BTreeMap<Vec<u16>, i64>,
    /// component GUID -> product (squashed) -> key path
    clients: BTreeMap<&'static str, BTreeMap<Squashed, &'static str>>,
    installed: BTreeSet<Squashed>,
    /// folded path -> (version, product that wrote it)
    files: BTreeMap<Vec<u16>, (u64, &'static str)>,
    /// whether Wine's own version read (version.dll on the target) works; in The Alters' run it
    /// did not stop the deletion, so the AL1 cases model it failing
    wine_version_read: bool,
    /// the RefCount lines ProcessComponents traced (component, RefCount as %u)
    trace: Vec<(&'static str, u32)>,
}

impl Facts for Machine {
    fn shared_count(&mut self, folded: &[u16], _: &Squashed) -> u32 {
        let n = self.shared.get(folded).copied().unwrap_or(0);
        u32::try_from(n.max(0)).unwrap_or(0)
    }
    fn disk_version(&mut self, path: &[u16]) -> Option<u64> {
        self.files.get(&fold_path(path)?).map(|f| f.0)
    }
    fn other_owner(&mut self, folded: &[u16], me: &Squashed) -> bool {
        self.clients.values().flatten().any(|(product, path)| {
            product != me
                && fold_path(&w(path)).as_deref() == Some(folded)
                && (*product == crate::PERMANENT || self.installed.contains(product))
        })
    }
}

fn sq(product: &str) -> Squashed {
    squash_guid(&w(product)).unwrap()
}

fn ver(s: &str) -> u64 {
    parse_version(&w(s)).unwrap()
}

impl Machine {
    /// Wine's refcount_component for one component: the SharedDLLs count, plus one per feature
    /// installed locally, minus one per feature removed; written only when a count existed or the
    /// component asks for one (the value is deleted at 0 or below).
    fn refcount(&mut self, c: &Comp, delta: i64) -> i64 {
        let p = fold_path(&w(c.path)).unwrap();
        let had = self.shared.get(&p).copied().unwrap_or(0);
        let write = had > 0 || c.attrs & SHARED_DLL_REF_COUNT != 0;
        let count = had + delta;
        if write {
            if count > 0 {
                self.shared.insert(p, count);
            } else {
                self.shared.remove(&p);
            }
        }
        count + i64::from(c.attrs & PERMANENT != 0)
    }

    fn install(&mut self, pkg: &Package) {
        let me = sq(pkg.product);
        for c in &pkg.comps {
            self.refcount(c, 1);
            self.clients.entry(c.guid).or_default().insert(me, c.path);
            let p = fold_path(&w(c.path)).unwrap();
            let v = ver(c.version);
            // InstallFiles: a file on disk of the same or a newer version stays
            if self.files.get(&p).is_none_or(|f| f.0 < v) {
                self.files.insert(p, (v, pkg.product));
            }
        }
        self.installed.insert(me);
    }

    /// The uninstall of `pkg` (every feature absent); with `guard` RemoveFiles asks `decide` for
    /// each file Wine would delete. Returns the paths deleted.
    fn uninstall(&mut self, pkg: &Package, guard: bool) -> Vec<&'static str> {
        let me = sq(pkg.product);
        let mut absent = vec![];
        // CostFinalize: num_clients from the registrations, minus this product's
        for c in &pkg.comps {
            let clients = self.clients.get(c.guid).map_or(0, BTreeMap::len);
            absent.push(clients.saturating_sub(1) == 0);
        }
        // ProcessComponents
        for c in &pkg.comps {
            let rc = self.refcount(c, -1);
            self.trace.push((c.guid, rc as u32));
            if let Some(m) = self.clients.get_mut(c.guid) {
                m.remove(&me);
            }
        }
        // RemoveFiles
        let mut deleted = vec![];
        for (c, absent) in pkg.comps.iter().zip(absent) {
            if !absent || c.attrs & PERMANENT != 0 {
                continue;
            }
            let p = fold_path(&w(c.path)).unwrap();
            let Some(&(disk, _)) = self.files.get(&p) else {
                continue;
            };
            if self.wine_version_read && disk > ver(c.version) {
                continue;
            }
            if guard
                && decide(self, &w(c.path), Some(&w(c.version)), &w(pkg.product)) != Keep::Delete
            {
                continue;
            }
            self.files.remove(&p);
            deleted.push(c.path);
        }
        self.installed.remove(&me);
        deleted
    }

    fn has(&self, path: &str) -> Option<&'static str> {
        self.files.get(&fold_path(&w(path)).unwrap()).map(|f| f.1)
    }
}

const SYS: [&str; 4] = [
    "C:\\windows\\system32\\vcruntime140.dll",
    "C:\\windows\\system32\\concrt140.dll",
    "C:\\windows\\system32\\msvcp140_1.dll",
    "C:\\windows\\system32\\vcomp140.dll",
];
const VC1428_X64: &str = "{A26896FB-0000-4000-8000-000000001428}";
const VC1451_ARM64: &str = "{5D5C3F51-0000-4000-8000-000000001451}";
const VC1451_X64: &str = "{6E6D4062-0000-4000-8000-000000001451}";

fn redist(
    product: &'static str,
    guids: [&'static str; 4],
    attrs: u32,
    version: &'static str,
) -> Package {
    Package {
        product,
        comps: SYS
            .iter()
            .zip(guids)
            .map(|(path, guid)| Comp {
                guid,
                attrs,
                path,
                version,
            })
            .collect(),
    }
}

fn vc1428_x64(attrs: u32) -> Package {
    redist(
        VC1428_X64,
        ["vcrt_amd64", "concrt_amd64", "msvcp1_amd64", "vcomp_amd64"],
        attrs,
        "14.28.29334.0",
    )
}

fn vc1451_arm64(attrs: u32) -> Package {
    redist(
        VC1451_ARM64,
        ["vcrt_arm64", "concrt_arm64", "msvcp1_arm64", "vcomp_arm64"],
        attrs,
        "14.51.36247.0",
    )
}

/// The Alters' first launch: 14.28 x64, then 14.51's ARM64 package over its files, then Burn's major
/// upgrade removes 14.28 (the redists' components carry no SharedDllRefCount; Wine's version read did
/// not stop the deletion).
fn alters(guard: bool) -> (Machine, Vec<&'static str>) {
    let mut m = Machine::default();
    m.install(&vc1428_x64(0));
    m.install(&vc1451_arm64(0));
    assert_eq!(m.has(SYS[0]), Some(VC1451_ARM64));
    let deleted = m.uninstall(&vc1428_x64(0), guard);
    (m, deleted)
}

#[test]
fn alters_without_the_guard_reproduces_the_trace() {
    let (m, deleted) = alters(false);
    assert_eq!(deleted, SYS);
    // 'vcruntime140.dll_system_amd64 ... RefCount=4294967295 Clients=0'
    assert_eq!(m.trace[0], ("vcrt_amd64", u32::MAX));
    assert_eq!(m.has(SYS[0]), None);
}

#[test]
fn alters_with_the_guard_keeps_the_newer_runtime() {
    let (m, deleted) = alters(true);
    assert!(deleted.is_empty(), "{deleted:?}");
    for p in SYS {
        assert_eq!(m.has(p), Some(VC1451_ARM64), "{p}");
    }
    // the guard's reasons: the ARM64 product's components at the same key paths, and with those gone
    // its own read of the newer file
    let mut m2 = Machine::default();
    m2.install(&vc1428_x64(0));
    m2.install(&vc1451_arm64(0));
    let me = sq(VC1428_X64);
    m2.clients.values_mut().for_each(|c| {
        c.remove(&me);
    });
    let v1428 = w("14.28.29334.0");
    assert_eq!(
        decide(&mut m2, &w(SYS[0]), Some(&v1428), &w(VC1428_X64)),
        Keep::OtherOwner
    );
    m2.installed.remove(&sq(VC1451_ARM64));
    assert_eq!(
        decide(&mut m2, &w(SYS[0]), Some(&v1428), &w(VC1428_X64)),
        Keep::NewerOnDisk
    );
    assert_eq!(
        decide(&mut m2, &w(SYS[0]), None, &w(VC1428_X64)),
        Keep::Delete
    );
}

#[test]
fn a_working_version_read_alone_already_keeps_it_in_wine() {
    let mut m = Machine {
        wine_version_read: true,
        ..Machine::default()
    };
    m.install(&vc1428_x64(0));
    m.install(&vc1451_arm64(0));
    assert!(m.uninstall(&vc1428_x64(0), false).is_empty());
}

#[test]
fn shared_dll_counts_wine_computes_but_does_not_honour() {
    for guard in [false, true] {
        let mut m = Machine::default();
        m.install(&vc1428_x64(SHARED_DLL_REF_COUNT));
        m.install(&vc1451_arm64(SHARED_DLL_REF_COUNT));
        assert_eq!(
            m.shared_count(&fold_path(&w(SYS[0])).unwrap(), &sq(VC1428_X64)),
            2
        );
        let deleted = m.uninstall(&vc1428_x64(SHARED_DLL_REF_COUNT), guard);
        assert_eq!(m.trace[0].1, 1, "RefCount 1 after the decrement");
        if guard {
            assert!(deleted.is_empty());
            // with the owner's registration gone the count alone needs a different file on disk
            let mut bare = Machine {
                shared: m.shared.clone(),
                ..Machine::default()
            };
            assert_eq!(
                decide(&mut bare, &w(SYS[0]), None, &w(VC1428_X64)),
                Keep::Delete
            );
            bare.files = m.files.clone();
            assert_eq!(
                decide(
                    &mut bare,
                    &w(SYS[0]),
                    Some(&w("14.28.29334.0")),
                    &w(VC1428_X64)
                ),
                Keep::SharedDlls
            );
        } else {
            assert_eq!(deleted, SYS, "Wine ignores RefCount in RemoveFiles");
        }
    }
}

/// Wine's refcount_component adds one on every ProcessComponents that installs a feature, a repair
/// included; Windows counts the first install only. A bare count must not keep the last owner's file.
#[test]
fn a_repair_inflates_wines_count_and_the_last_owner_still_deletes() {
    let pkg = vc1428_x64(SHARED_DLL_REF_COUNT);
    let mut m = Machine::default();
    m.install(&pkg);
    m.install(&pkg);
    let path = fold_path(&w(SYS[0])).unwrap();
    assert_eq!(m.shared.get(&path), Some(&2), "Wine counted the repair");
    assert_eq!(
        m.uninstall(&pkg, true),
        SYS,
        "sole owner, same file on disk: deleted"
    );
    assert_eq!(
        m.shared.get(&path),
        Some(&1),
        "the drift Wine leaves behind"
    );
    assert!(m.files.is_empty());

    // two counted owners, the older one repaired twice: removing it keeps the file (the newer owner),
    // removing the newer one deletes it although the inflated count is still above zero
    let (old, new) = (
        vc1428_x64(SHARED_DLL_REF_COUNT),
        vc1451_arm64(SHARED_DLL_REF_COUNT),
    );
    let mut m = Machine::default();
    m.install(&old);
    m.install(&new);
    m.install(&old);
    m.install(&old);
    assert!(m.uninstall(&old, true).is_empty());
    assert!(m.shared.get(&path).is_some_and(|&n| n > 1));
    assert_eq!(m.uninstall(&new, true), SYS);
    assert!(m.files.is_empty());
}

#[test]
fn the_last_owner_still_deletes_and_nothing_leaks() {
    let (mut m, _) = alters(true);
    let deleted = m.uninstall(&vc1451_arm64(0), true);
    assert_eq!(deleted, SYS);
    assert!(m.files.is_empty() && m.shared.is_empty() && m.installed.is_empty());
    assert!(m.clients.values().all(BTreeMap::is_empty));
    // with counts too
    let mut m = Machine::default();
    for p in [vc1428_x64(8), vc1451_arm64(8)] {
        m.install(&p);
    }
    assert!(m.uninstall(&vc1428_x64(8), true).is_empty());
    assert_eq!(m.uninstall(&vc1451_arm64(8), true), SYS);
    assert!(m.files.is_empty() && m.shared.is_empty());
}

#[test]
fn a_sole_owner_uninstall_is_unchanged() {
    for attrs in [0, SHARED_DLL_REF_COUNT] {
        let mut m = Machine::default();
        m.install(&vc1428_x64(attrs));
        assert_eq!(m.uninstall(&vc1428_x64(attrs), true), SYS);
        assert!(m.files.is_empty());
    }
}

#[test]
fn a_shared_component_guid_is_wines_client_count() {
    let mut m = Machine::default();
    let a = vc1428_x64(0);
    let b = Package {
        product: VC1451_X64,
        comps: a.comps.clone(),
    };
    m.install(&a);
    m.install(&b);
    // the other client keeps it before the guard is asked
    assert!(m.uninstall(&a, false).is_empty());
    assert_eq!(m.uninstall(&b, true), SYS);
}

#[test]
fn a_stale_registration_does_not_keep_a_file() {
    let mut m = Machine::default();
    m.install(&vc1428_x64(0));
    // a registration whose product is not installed (left by a failed uninstall)
    m.clients
        .entry("vcrt_ghost")
        .or_default()
        .insert(sq(VC1451_ARM64), SYS[0]);
    let deleted = m.uninstall(&vc1428_x64(0), true);
    assert_eq!(deleted, SYS);
}

#[test]
fn the_permanent_client_keeps_a_file() {
    let mut m = Machine::default();
    m.install(&vc1428_x64(0));
    m.clients
        .entry("vcrt_perm")
        .or_default()
        .insert(crate::PERMANENT, SYS[0]);
    let deleted = m.uninstall(&vc1428_x64(0), true);
    assert_eq!(deleted, &SYS[1..]);
}

#[test]
fn newer_first_then_older_installed_and_removed() {
    let mut m = Machine::default();
    m.install(&vc1451_arm64(0));
    m.install(&vc1428_x64(0));
    assert_eq!(
        m.has(SYS[0]),
        Some(VC1451_ARM64),
        "the older package does not overwrite"
    );
    assert!(m.uninstall(&vc1428_x64(0), true).is_empty());
    assert_eq!(m.has(SYS[0]), Some(VC1451_ARM64));
}

#[test]
fn the_same_version_of_another_machine_is_kept_by_its_owner() {
    // 14.51 x64 removed while 14.51 ARM64 (same version, ARM64X file) owns the path
    let mut m = Machine::default();
    let x64 = redist(VC1451_X64, ["a", "b", "c", "d"], 0, "14.51.36247.0");
    m.install(&x64);
    m.install(&vc1451_arm64(0));
    assert_eq!(
        m.uninstall(&x64.clone(), false),
        SYS,
        "Wine's guard does not see a newer file"
    );
    let mut m = Machine::default();
    m.install(&x64);
    m.install(&vc1451_arm64(0));
    assert!(m.uninstall(&x64, true).is_empty());
}
