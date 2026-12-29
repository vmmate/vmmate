// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The request thread's share of a background save (registry.md section 5.2): the snapshot is
//! a clone of the chunked arena and the clean is an epoch bump, so `begin_save` costs the same
//! with 10 or 5,000 dirty keys and grows with keys / 64 only. Plus the saver under concurrent
//! writes, crash safety of the file swap, and the pause microbench.

use super::reg::*;
use std::path::{Path, PathBuf};
use std::time::Instant;

const T0: i64 = 133_000_000_000_000_000;

fn casemap() -> Vec<u16> {
    let mut m = vec![256u16; 256];
    m.extend(std::iter::repeat_n(272u16, 16));
    m.extend(std::iter::repeat_n(0u16, 16));
    m
}

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("vmm-offloop-{}-{tag}", std::process::id()));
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

/// A deterministic xorshift (no rand dependency in this crate).
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// `n` keys under HKLM\Software in a two-level fan-out, one value each; returns their ids.
fn grow(r: &mut Reg, n: usize) -> Vec<KeyId> {
    let root = hklm(r);
    let sw = r.create_key_recursive(root, &w("Software"), T0).unwrap();
    let mut ids = Vec::with_capacity(n);
    for i in 0..n {
        let p = r
            .create_key_recursive(sw, &w(&format!("Vendor{}", i % 97)), T0)
            .unwrap();
        let k = r
            .create_key_recursive(p, &w(&format!("Key{i}")), T0)
            .unwrap();
        r.set_value(k, &w("v"), REG_DWORD, &(i as u32).to_le_bytes());
        ids.push(k);
    }
    ids
}

/// The ids of the keys [`grow`] made (opens them; makes none in a whole tree).
fn grow_lookup(r: &mut Reg, n: usize) -> Vec<KeyId> {
    let root = hklm(r);
    let sw = r.create_key_recursive(root, &w("Software"), T0).unwrap();
    (0..n)
        .map(|i| {
            let p = r
                .create_key_recursive(sw, &w(&format!("Vendor{}", i % 97)), T0)
                .unwrap();
            r.create_key_recursive(p, &w(&format!("Key{i}")), T0)
                .unwrap()
        })
        .collect()
}

fn value_v(r: &Reg, k: KeyId) -> u32 {
    let v = r
        .k(k)
        .values
        .iter()
        .find(|v| *v.name == w("v")[..])
        .expect("value v");
    let d = v.data.as_deref().expect("data");
    u32::from_le_bytes(d[..4].try_into().unwrap())
}

fn touch(r: &mut Reg, rng: &mut Rng, ids: &[KeyId], n: usize) {
    for _ in 0..n {
        let k = ids[rng.below(ids.len())];
        let v = rng.next() as u32;
        r.set_value(k, &w("v"), REG_DWORD, &v.to_le_bytes());
    }
}

#[test]
fn begin_save_cleans_by_epoch_and_later_writes_dirty_the_next_save() {
    let d = dir("epoch");
    let mut r = new_reg(&d);
    let ids = grow(&mut r, 300);
    assert!(r.any_dirty());
    let job = r.begin_save(&d).expect("dirty");
    assert!(!r.any_dirty(), "every saved branch clean after the bump");
    for &k in &ids {
        assert!(!r.is_dirty(k), "no key of a saved branch stays dirty");
    }
    // a write during the save marks its key and every ancestor up to the root
    r.set_value(ids[7], &w("v"), REG_DWORD, &777u32.to_le_bytes()); // (an equal value is no change)
    let mut cur = Some(ids[7]);
    while let Some(id) = cur {
        assert!(r.is_dirty(id));
        cur = r.get_parent(id);
    }
    assert!(r.is_dirty(hklm(&r)));
    assert!(!r.is_dirty(ids[8]), "siblings stay clean");
    r.finish_save(job.run());
    assert!(r.any_dirty(), "the write lands in the next save");
    r.flush(&d);
    assert!(!r.any_dirty());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_branch_whose_file_did_not_load_stays_dirty_and_a_failed_write_retries() {
    let d = dir("unloaded");
    let mut r = new_reg(&d);
    // empty dir: no branch loaded, all three dirty from the start
    assert!(r.branches.iter().all(|b| r.is_dirty(b.key)));
    // a save into a missing directory fails: every branch is dirty again
    let missing = d.join("missing");
    let job = r.begin_save(&missing).unwrap();
    assert!(!r.any_dirty());
    r.finish_save(job.run());
    assert!(r.branches.iter().all(|b| r.is_dirty(b.key)));
    r.flush(&d);
    assert!(!r.any_dirty());
    // a reload: the loaded branches start clean
    let r2 = {
        let mut r2 = Reg::new(casemap(), T0);
        r2.init_registry(
            &d,
            &w("User\\S-1-5-21-0-0-0-1000"),
            &[0x8664, 0x14c],
            PrefixType::B64,
        );
        r2
    };
    assert!(!r2.any_dirty());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn the_snapshot_is_isolated_while_the_saver_runs_on_another_thread_under_random_writes() {
    let d = dir("stress");
    let mut r = new_reg(&d);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut ids = grow(&mut r, 2_000);
    r.flush(&d);
    let root = hklm(&r);
    let sw = r.create_key_recursive(root, &w("Software"), T0).unwrap();
    // rounds in which a write copied a chunk the running save still shared
    let mut overlapped = 0;
    for round in 0..60 {
        touch(&mut r, &mut rng, &ids, 50);
        let expect = r.save_all_subkeys(root);
        let job = r.begin_save(&d).expect("dirty");
        let shared_at_begin = r.keys.shared_chunks();
        let go = std::sync::Arc::new(std::sync::Barrier::new(2));
        let go2 = go.clone();
        let saver = std::thread::spawn(move || {
            go2.wait();
            job.run()
        });
        go.wait();
        // the request thread keeps writing while the saver formats: values, new keys
        // (reusing freed ids), deletes, renames of whole subtrees' parents' values
        for i in 0..400 {
            match rng.below(4) {
                0 | 1 => touch(&mut r, &mut rng, &ids, 1),
                2 => {
                    let k = r
                        .create_key_recursive(sw, &w(&format!("R{round}x{i}")), T0)
                        .unwrap();
                    r.set_value(k, &w("n"), REG_SZ, &[b'a', 0, 0, 0]);
                    ids.push(k);
                }
                _ => {
                    // delete a leaf we created (never the Vendor parents)
                    let j = rng.below(ids.len());
                    let k = ids[j];
                    if r.k(k).subkeys.is_empty() {
                        let p = r.get_parent(k).unwrap();
                        r.unlink_for_test(k);
                        r.mark_dirty(p);
                        ids.swap_remove(j);
                    }
                }
            }
        }
        // (shared count first: if the saver is still running after it, its snapshot was
        // alive when it was read, so a drop means this round's writes copied chunks)
        let shared_now = r.keys.shared_chunks();
        if !saver.is_finished() && shared_now < shared_at_begin {
            overlapped += 1;
        }
        let done = saver.join().unwrap();
        r.finish_save(done);
        let got = std::fs::read(d.join(&r.branches[0].filename)).unwrap();
        assert!(
            got == expect,
            "round {round}: the file is the tree at begin_save"
        );
    }
    assert!(
        overlapped > 0,
        "no round wrote over a chunk the running save shared: the stress tested nothing"
    );
    eprintln!("stress: {overlapped} of 60 rounds copied shared chunks during the save");
    r.flush(&d);
    let got = std::fs::read(d.join(&r.branches[0].filename)).unwrap();
    assert!(got == r.save_all_subkeys(root), "last save = live tree");
    let _ = std::fs::remove_dir_all(&d);
}

/// Crash injection: a child process saves two different trees in turn into one directory as
/// fast as it can; the parent SIGKILLs it at random points (mid-format, mid-write, between
/// fsync and rename) and checks that the hive is always one of the two complete texts.
#[test]
fn a_kill_during_a_save_leaves_the_old_or_the_new_file_whole() {
    const ENV: &str = "VMM_OFFLOOP_CRASH_CHILD";
    if let Ok(path) = std::env::var(ENV) {
        let d = PathBuf::from(path);
        let mut r = new_reg(&d.join("x"));
        let ids = grow(&mut r, 3_000);
        let mut flip = 0u32;
        loop {
            for &k in &ids {
                r.set_value(k, &w("v"), REG_DWORD, &flip.to_le_bytes());
            }
            flip ^= 1;
            r.flush(&d);
            // tell the parent a save completed
            let _ = std::fs::write(d.join("progress"), b"1");
        }
    }
    let d = dir("crash");
    let exe = std::env::current_exe().unwrap();
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let hive = d.join("system.reg");
    for kill in 0..30 {
        let _ = std::fs::remove_file(d.join("progress"));
        let mut child = std::process::Command::new(&exe)
            .args([
                "--exact",
                "server::offloop_tests::a_kill_during_a_save_leaves_the_old_or_the_new_file_whole",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(ENV, &d)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // wait (bounded) for at least one complete save, then kill at a random point
        let t = Instant::now();
        while !d.join("progress").exists() && t.elapsed().as_secs() < 120 {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        std::thread::sleep(std::time::Duration::from_micros(rng.below(40_000) as u64));
        child.kill().unwrap(); // SIGKILL of our own child
        child.wait().unwrap();
        assert!(
            hive.exists(),
            "kill {kill}: the hive exists after the first save"
        );
        // it parses back whole: every key there, every value from the same save
        let mut r = Reg::new(casemap(), T0);
        r.init_registry(
            &d,
            &w("User\\S-1-5-21-0-0-0-1000"),
            &[0x8664, 0x14c],
            PrefixType::B64,
        );
        assert!(r.branches[0].loaded, "kill {kill}: system.reg loads");
        let before = r.key_count();
        let ids = grow_lookup(&mut r, 3_000);
        assert_eq!(r.key_count(), before, "kill {kill}: no key missing");
        let vals: Vec<u32> = ids.iter().map(|&k| value_v(&r, k)).collect();
        assert!(
            vals.iter().all(|&v| v == vals[0]),
            "kill {kill}: the values are one save's (no torn file)"
        );
    }
    // a kill between create and rename leaves the temporary file: the start removes it, and
    // only it (the hives and a look-alike symlink stay)
    let temps = |d: &Path| {
        std::fs::read_dir(d)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count()
    };
    std::fs::write(d.join("reg12340001.tmp"), b"Wine's name: not ours").unwrap();
    std::os::unix::fs::symlink(d.join("system.reg"), d.join("regabcdef-1.tmp")).unwrap();
    std::fs::write(d.join("regabcdef-2.tmp"), b"left by a kill").unwrap();
    std::fs::write(d.join("reg1-x.tmp"), b"not hex").unwrap();
    // our own pid: a dead process's whose pid was reused (we have not saved yet)
    let own = format!("reg{:x}-10000.tmp", std::process::id());
    std::fs::write(d.join(&own), b"reused pid").unwrap();
    // a live writer's file stays (the parent process: cargo or the shell)
    let live = format!("reg{:x}-7.tmp", std::os::unix::process::parent_id());
    std::fs::write(d.join(&live), b"being written").unwrap();
    let before = temps(&d);
    let removed = remove_stale_temps(&d);
    assert!(removed >= 1, "at least the planted one");
    assert_eq!(temps(&d), before - removed);
    assert!(d.join("reg12340001.tmp").exists() && d.join("regabcdef-1.tmp").exists());
    assert!(d.join("reg1-x.tmp").exists());
    assert!(!d.join("regabcdef-2.tmp").exists());
    assert!(
        !d.join(&own).exists(),
        "our own pid's file is a dead process's"
    );
    assert!(
        d.join(&live).exists(),
        "a live writer's temporary file stays"
    );
    assert!(d.join("system.reg").exists());
    assert!(removed >= 2, "the planted dead and own-pid files");
    eprintln!(
        "crash test: {} temporary file(s) a kill left behind",
        removed - 2
    );
    let _ = std::fs::remove_dir_all(&d);
}

/// The pause the request thread takes per save (`begin_save`: snapshot + clean), at 50,000
/// keys with 10 and 5,000 keys dirty. Release build:
/// `cargo test --release -p vmmate-server offloop_tests::pause -- --ignored --nocapture`.
#[test]
#[ignore]
fn pause_microbench() {
    let d = dir("bench");
    let mut r = new_reg(&d);
    let ids = grow(&mut r, 50_000);
    r.flush(&d);
    let mut rng = Rng(42);
    for dirty in [10usize, 5_000] {
        let mut us = Vec::new();
        for _ in 0..30 {
            touch(&mut r, &mut rng, &ids, dirty);
            let t = Instant::now();
            let job = r.begin_save(&d);
            us.push(t.elapsed().as_secs_f64() * 1e6);
            // writes during the save copy on write (the first write to a shared chunk/key)
            let t2 = Instant::now();
            touch(&mut r, &mut rng, &ids, 100);
            let cow = t2.elapsed().as_secs_f64() * 1e6;
            if let Some(job) = job {
                r.finish_save(job.run());
            }
            r.flush(&d);
            us.push(-cow); // (kept apart below)
        }
        let (mut pause, cow): (Vec<f64>, Vec<f64>) = us.iter().partition(|&&v| v >= 0.0);
        pause.sort_by(f64::total_cmp);
        let cow: f64 = cow.iter().map(|v| -v).sum::<f64>() / cow.len() as f64;
        println!(
            "keys {} dirty {dirty}: begin_save p50 {:.1} us p90 {:.1} us max {:.1} us; 100 writes during the save {:.1} us",
            r.key_count(),
            pause[pause.len() / 2],
            pause[pause.len() * 9 / 10],
            pause[pause.len() - 1],
            cow
        );
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn the_epoch_wraps_without_old_keys_reading_dirty() {
    let d = dir("wrap");
    let mut r = new_reg(&d);
    let ids = grow(&mut r, 100);
    r.flush(&d);
    // make one key dirty in the last epoch, then save across the wrap
    r.set_epoch_for_test(Epoch::MAX);
    r.set_value(ids[3], &w("v"), REG_DWORD, &12345u32.to_le_bytes());
    assert!(r.is_dirty(ids[3]));
    let job = r.begin_save(&d).unwrap(); // MAX -> 0: reset, 1
    assert!(!r.any_dirty());
    assert!(
        ids.iter().all(|&k| !r.is_dirty(k)),
        "no key of the old epoch reads dirty"
    );
    r.finish_save(job.run());
    r.set_value(ids[4], &w("v"), REG_DWORD, &54321u32.to_le_bytes());
    assert!(r.is_dirty(ids[4]) && r.any_dirty());
    r.flush(&d);
    assert!(!r.any_dirty());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn the_epoch_field_fits_in_the_key_padding() {
    // the 16-bit epoch sits in the padding beside `permanent`: 88 bytes as before
    assert_eq!(std::mem::size_of::<Key>(), 88);
}
