// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! Background hive saves (saver.rs, registry.md section 5): the saved text is the tree as it
//! was when the save began, byte for byte what a save on the request thread writes; writes
//! during a save land in the next one; flushes are answered only once their changes are on
//! disk; failures retry; storms coalesce.

use super::reg::*;
use super::saver::Saver;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

const T0: i64 = 133_000_000_000_000_000;

fn casemap() -> Vec<u16> {
    // identity lower-case table (Wine's three-level layout, all deltas 0)
    let mut m = vec![256u16; 256];
    m.extend(std::iter::repeat_n(272u16, 16));
    m.extend(std::iter::repeat_n(0u16, 16));
    m
}

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("vmm-saver-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("empty")).unwrap();
    d
}

fn new_reg(d: &Path) -> Reg {
    let mut r = Reg::new(casemap(), T0);
    r.init_registry(
        &d.join("empty"),
        &w("User\\S-1-5-21-0-0-0-1000"),
        &[0x8664, 0x14c],
        PrefixType::B64,
    );
    r
}

fn hklm(r: &Reg) -> KeyId {
    r.branches[0].key
}

fn put(r: &mut Reg, path: &str, name: &str, v: u32) {
    let root = hklm(r);
    let now = r.now;
    let k = r.create_key_recursive(root, &w(path), now).unwrap();
    // (the request path's create_key touches the parent; create_key_recursive does not)
    let p = r.get_parent(k).unwrap();
    r.mark_dirty(p);
    r.set_value(k, &w(name), REG_DWORD, &v.to_le_bytes());
    r.now += 10_000_000;
}

fn counter() -> (Arc<AtomicU32>, Saver) {
    let n = Arc::new(AtomicU32::new(0));
    let n2 = n.clone();
    let s = Saver::new(
        false,
        Arc::new(move || {
            n2.fetch_add(1, Ordering::Release);
        }),
    );
    (n, s)
}

fn file(d: &Path, r: &Reg, i: usize) -> Vec<u8> {
    std::fs::read(d.join(&r.branches[i].filename)).unwrap_or_default()
}

#[test]
fn background_save_writes_the_snapshot_and_later_writes_go_to_the_next_save() {
    let d = dir("snap");
    let mut r = new_reg(&d);
    for i in 0..200 {
        put(&mut r, &format!("Software\\A{}\\B{}", i % 7, i), "v", i);
    }
    let expect = r.save_all_subkeys(hklm(&r));
    let (_, mut s) = counter();
    s.save(&mut r, &d);
    assert!(s.inflight());
    assert!(!r.any_dirty(), "branches clean once the snapshot is taken");
    // writes while the save runs: copy on write, not in this save's text
    put(&mut r, "Software\\A0\\B0", "v", 999);
    put(&mut r, "Software\\New", "n", 1);
    assert!(r.any_dirty());
    assert_eq!(s.wait(&mut r, &d), 0);
    assert_eq!(
        file(&d, &r, 0),
        expect,
        "the text as it was when the save began"
    );
    assert_eq!(r.stats.saves, 3, "all three branches were new");
    // the next save has the writes; it equals a save on the request thread
    s.save(&mut r, &d);
    s.wait(&mut r, &d);
    assert_eq!(file(&d, &r, 0), r.save_all_subkeys(hklm(&r)));
    assert_eq!(
        r.stats.saves, 4,
        "only HKLM changed (the others hash the same)"
    );
    let sync = dir("snap-sync");
    std::fs::copy(d.join("system.reg"), sync.join("system.reg")).unwrap();
    let mut r2 = Reg::new(casemap(), T0);
    r2.init_registry(
        &sync,
        &w("User\\S-1-5-21-0-0-0-1000"),
        &[0x8664, 0x14c],
        PrefixType::B64,
    );
    assert_eq!(
        r2.save_all_subkeys(r2.branches[0].key),
        file(&d, &r, 0),
        "round trip"
    );
    let _ = std::fs::remove_dir_all(&d);
    let _ = std::fs::remove_dir_all(&sync);
}

#[test]
fn snapshot_isolation_covers_deletes_and_reused_key_ids() {
    let d = dir("iso");
    let mut r = new_reg(&d);
    put(&mut r, "Software\\Gone\\Child", "v", 1);
    put(&mut r, "Software\\Stay", "v", 2);
    let expect = r.save_all_subkeys(hklm(&r));
    let (_, mut s) = counter();
    s.save(&mut r, &d);
    // delete through the request path: the snapshot keeps its keys alive
    let root = hklm(&r);
    let sw = r.create_key_recursive(root, &w("Software"), T0).unwrap();
    let gone = r.create_key_recursive(sw, &w("Gone"), T0).unwrap();
    let child = r.create_key_recursive(gone, &w("Child"), T0).unwrap();
    let before = r.key_count();
    r.unlink_for_test(child);
    r.unlink_for_test(gone);
    assert!(r.key_count() < before);
    for i in 0..50 {
        put(&mut r, &format!("Software\\Reuse{i}"), "v", i);
    }
    s.wait(&mut r, &d);
    assert_eq!(file(&d, &r, 0), expect);
    s.save(&mut r, &d);
    s.wait(&mut r, &d);
    assert_eq!(file(&d, &r, 0), r.save_all_subkeys(hklm(&r)));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn flush_is_answered_after_its_changes_are_on_disk() {
    let d = dir("flush");
    let mut r = new_reg(&d);
    let (_, mut s) = counter();
    // nothing dirty: answered at once
    s.save(&mut r, &d);
    s.wait(&mut r, &d);
    assert_eq!(s.flush(&mut r, &d), 1);
    // dirty: answered by the save it starts
    put(&mut r, "Software\\X", "v", 1);
    assert_eq!(s.flush(&mut r, &d), 0);
    assert_eq!(s.wait(&mut r, &d), 1);
    assert_eq!(file(&d, &r, 0), r.save_all_subkeys(hklm(&r)));
    // a flush during a save waits for the next one, which has its change
    put(&mut r, "Software\\X", "v", 2);
    s.save(&mut r, &d);
    put(&mut r, "Software\\X", "v", 3);
    assert_eq!(s.flush(&mut r, &d), 0);
    assert_eq!(
        s.wait(&mut r, &d),
        1,
        "answered once, after the pending save"
    );
    assert!(!r.any_dirty());
    let text = String::from_utf8(file(&d, &r, 0)).unwrap();
    assert!(text.contains("\"v\"=dword:00000003"), "{text}");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_write_storm_coalesces_into_one_pending_save() {
    let d = dir("storm");
    let mut r = new_reg(&d);
    let (_, mut s) = counter();
    s.save(&mut r, &d);
    s.wait(&mut r, &d);
    let saves = r.stats.saves;
    put(&mut r, "Software\\S", "v", 0);
    s.save(&mut r, &d);
    for i in 1..2000 {
        put(&mut r, "Software\\S", "v", i);
        s.save(&mut r, &d); // timer or flush storms: only one pending save
    }
    s.wait(&mut r, &d);
    assert_eq!(
        r.stats.saves - saves,
        2,
        "the one in flight and one pending"
    );
    let text = String::from_utf8(file(&d, &r, 0)).unwrap();
    assert!(text.contains("\"v\"=dword:000007cf"));
    assert!(!r.any_dirty());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_failed_write_leaves_the_branch_dirty_and_the_next_save_retries() {
    let d = dir("fail");
    let mut r = new_reg(&d);
    put(&mut r, "Software\\F", "v", 1);
    let (_, mut s) = counter();
    let missing = d.join("no-such-dir");
    s.save(&mut r, &missing);
    s.wait(&mut r, &missing);
    assert!(r.any_dirty(), "the failed branches are dirty again");
    assert_eq!(r.stats.saves, 0);
    s.save(&mut r, &d);
    s.wait(&mut r, &d);
    assert!(!r.any_dirty());
    assert_eq!(file(&d, &r, 0), r.save_all_subkeys(hklm(&r)));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn the_saver_thread_wakes_the_loop_and_done_takes_the_result() {
    let d = dir("wake");
    let mut r = new_reg(&d);
    put(&mut r, "Software\\W", "v", 1);
    let (n, mut s) = counter();
    assert_eq!(s.flush(&mut r, &d), 0);
    let t = std::time::Instant::now();
    while n.load(Ordering::Acquire) == 0 {
        assert!(t.elapsed().as_secs() < 30, "no wake-up");
        std::thread::yield_now();
    }
    assert_eq!(s.done(&mut r, &d), 1, "the flush is answered by done()");
    assert!(!s.inflight());
    assert_eq!(s.done(&mut r, &d), 0, "nothing more");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn shutdown_waits_for_the_save_in_flight_then_saves_the_rest() {
    let d = dir("shut");
    let mut r = new_reg(&d);
    put(&mut r, "Software\\Q", "v", 1);
    let (_, mut s) = counter();
    s.save(&mut r, &d);
    put(&mut r, "Software\\Q", "v", 2);
    s.shutdown(&mut r, &d);
    assert!(!s.inflight());
    assert!(!r.any_dirty());
    assert_eq!(file(&d, &r, 0), r.save_all_subkeys(hklm(&r)));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn sync_mode_saves_on_the_calling_thread() {
    let d = dir("sync");
    let mut r = new_reg(&d);
    put(&mut r, "Software\\Y", "v", 1);
    let mut s = Saver::new(true, Arc::new(|| {}));
    assert_eq!(s.flush(&mut r, &d), 1, "done before the answer");
    assert!(!s.inflight());
    assert_eq!(file(&d, &r, 0), r.save_all_subkeys(hklm(&r)));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_lost_saver_thread_saves_everything_inline_and_answers_the_flushes() {
    let d = dir("lost");
    let mut r = new_reg(&d);
    put(&mut r, "Software\\L", "v", 1);
    let (_, mut s) = counter();
    assert_eq!(s.flush(&mut r, &d), 0);
    s.save(&mut r, &d); // pending
    assert_eq!(s.flush(&mut r, &d), 0);
    put(&mut r, "Software\\L", "v", 2);
    s.lose_worker_for_test();
    assert_eq!(s.done(&mut r, &d), 2, "both flushes answered");
    assert!(!s.inflight());
    assert!(!r.any_dirty());
    assert_eq!(file(&d, &r, 0), r.save_all_subkeys(hklm(&r)));
    // a new saver thread starts with the next save
    put(&mut r, "Software\\L", "v", 3);
    s.save(&mut r, &d);
    assert!(s.inflight());
    s.wait(&mut r, &d);
    assert_eq!(file(&d, &r, 0), r.save_all_subkeys(hklm(&r)));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_handle_or_reference_change_during_a_save_copies_no_lists() {
    let d = dir("nocopy");
    let mut r = new_reg(&d);
    for i in 0..300 {
        put(&mut r, &format!("Software\\Classes\\K{i}"), "v", i);
    }
    let classes = {
        let root = hklm(&r);
        r.create_key_recursive(root, &w("Software\\Classes"), T0)
            .unwrap()
    };
    let k0 = r.k(classes).subkeys[0];
    let job = r.begin_save(&d).expect("dirty");
    let snap = job.keys_for_test();
    let (subs, vals) = (
        snap[classes as usize].clone().unwrap(),
        snap[k0 as usize].clone().unwrap(),
    );
    // runtime fields of a big key and a value-holding key, as an open/close does
    r.km(classes).handle_count += 1;
    r.km(classes).extra_refs += 1;
    r.km(k0).handle_count += 1;
    assert!(
        Arc::ptr_eq(&r.k(classes).subkeys, &subs.subkeys),
        "subkey list not copied"
    );
    assert!(
        Arc::ptr_eq(&r.k(k0).values, &vals.values),
        "value list not copied"
    );
    r.km(classes).handle_count -= 1;
    r.km(classes).extra_refs -= 1;
    r.km(k0).handle_count -= 1;
    let expect = r.save_all_subkeys(hklm(&r));
    drop((subs, vals));
    r.finish_save(job.run());
    assert_eq!(file(&d, &r, 0), expect);
    let _ = std::fs::remove_dir_all(&d);
}
