// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! INST1 part 1: the switch, the three answers, the counters, the parent note and the census line.

use super::*;
use crate::config::Config;

const ALL: u32 = INST_FILES | INST_REG;

fn cfg(vars: &'static [(&'static str, &'static str)]) -> Config {
    Config::from_env(&|k| {
        vars.iter()
            .find(|(n, _)| *n == k)
            .map(|(_, v)| v.as_bytes())
    })
}

fn note(dir: &[u8], dev: u64) {
    // SAFETY: a live slice and its own length.
    unsafe { vmm_inst_parent(dir.as_ptr().cast(), dir.len() as u32, dev) }
}

#[test]
fn the_value_names_the_pieces() {
    for (v, want) in [
        ("", 0),
        ("0", 0),
        (" 0 ", 0),
        ("off", 0),
        ("OFF", 0),
        ("1", ALL),
        (" 1\n", ALL),
        ("basic", INST_BASIC),
        ("chmod", INST_CHMOD),
        ("parent", INST_PARENT),
        ("case", INST_CASE),
        ("reg", INST_REG),
        ("files", INST_FILES),
        ("files,reg", ALL),
        ("basic,chmod", INST_BASIC | INST_CHMOD),
        ("basic chmod", INST_BASIC | INST_CHMOD),
        (" parent ,  case\t", INST_PARENT | INST_CASE),
        ("Basic,CASE", INST_BASIC | INST_CASE),
        ("basic,,chmod,", INST_BASIC | INST_CHMOD),
        ("basic,nonsense,7", INST_BASIC),
        ("nonsense", 0),
        ("true", 0),
        ("2", 0),
        ("basics", 0),
        ("1,basic", INST_BASIC),
        ("0,basic", INST_BASIC),
    ] {
        assert_eq!(parse(v.as_bytes()), want, "{v:?}");
    }
}

#[test]
fn the_features_follow_the_configuration() {
    let cases: &[(&'static [(&'static str, &'static str)], u32)] = &[
        (&[], INST_FILES),
        (&[("VMMATE_NT_FILE", "0")], 0),
        (&[("VMMATE_INSTALL_FAST", "1")], ALL),
        (&[("VMMATE_INSTALL_FAST", " 1")], ALL),
        (&[("VMMATE_INSTALL_FAST", "0")], 0),
        (&[("VMMATE_INSTALL_FAST", "off")], 0),
        (&[("VMMATE_INSTALL_FAST", "")], 0),
        (
            &[("VMMATE_INSTALL_FAST", "basic,case")],
            INST_BASIC | INST_CASE,
        ),
        (&[("VMMATE_INSTALL_FAST", "files")], INST_FILES),
        (&[("VMMATE_INSTALL_FAST", "reg")], INST_REG),
        (&[("VMMATE_INSTALL_FAST", "nonsense")], 0),
        (&[("VMMATE_INSTALL_FAST", "1"), ("VMMATE_NT", "0")], 0),
        (
            &[("VMMATE_INSTALL_FAST", "1"), ("VMMATE_NT_FILE", "0")],
            INST_REG,
        ),
        (
            &[("VMMATE_INSTALL_FAST", "files"), ("VMMATE_NT_FILE", "0")],
            0,
        ),
        (&[("VMMATE_TOKEN_FAST", "1")], INST_FILES),
        // the census, asked for by name: the hooks count (an A/B's off arm counts what the on
        // arm would change)
        (
            &[("VMMATE_INSTALL_FAST", "files,census")],
            INST_FILES | INST_COUNT,
        ),
        (&[("VMMATE_INSTALL_FAST", "census")], INST_COUNT),
        (
            &[("VMMATE_INSTALL_FAST", "census"), ("VMMATE_NT", "0")],
            INST_COUNT,
        ),
    ];
    for &(vars, want) in cases {
        assert_eq!(decide(&cfg(vars)), want, "{vars:?}");
    }
    // no counting unless the census was asked for
    let mut c = Config::default();
    c.install_fast = INST_BASIC;
    assert_eq!(decide(&c), INST_BASIC);
    c.install_census = true;
    assert_eq!(decide(&c), INST_BASIC | INST_COUNT);
}

const ATTRS: [u32; 5] = [0, 0x80, 1, 2, 6];
const MODES: [(u32, u32); 6] = [
    (0o100644, 0o100644),
    (0o100444, 0o100644),
    (0o100644, 0o100444),
    (0o644, 0o100644),
    (0o104644, 0o100644),
    (0o40755, 0o40755),
];

/// Unset, set to 0, and with every other piece on: each hook answers "as today".
#[test]
fn a_piece_that_is_off_answers_as_today() {
    for f in [0, INST_COUNT, INST_COUNT | (ALL & !INST_BASIC)] {
        let _s = set_features_for_tests(f);
        for a in ATTRS {
            assert_eq!(vmm_inst_basic(a), 0, "{f:#x} attrs {a:#x}");
        }
    }
    for f in [0, INST_COUNT, INST_COUNT | (ALL & !INST_CHMOD)] {
        let _s = set_features_for_tests(f);
        for (old, new) in MODES {
            assert_eq!(vmm_inst_chmod(old, new), 1, "{f:#x} {old:o} {new:o}");
        }
    }
    for f in [0, INST_COUNT, INST_COUNT | (ALL & !INST_CASE)] {
        let _s = set_features_for_tests(f);
        for cached in [-1, 0, 1] {
            assert_eq!(
                vmm_inst_case_dev(0x0100_0004, cached),
                -1,
                "{f:#x} {cached}"
            );
        }
    }
}

#[test]
fn only_zero_attributes_leave_the_attributes_alone() {
    let _s = set_features_for_tests(INST_COUNT | INST_BASIC);
    assert_eq!(vmm_inst_basic(0), 1);
    for a in [0x80, 1, 2, 6, 0x20, u32::MAX] {
        assert_eq!(vmm_inst_basic(a), 0, "attrs {a:#x}");
    }
    assert_eq!(counter(ctr::BASIC), 7);
    assert_eq!(counter(ctr::BASIC_ZERO), 1);
    assert_eq!(counter(ctr::BASIC_SKIP), 1);
}

#[test]
fn an_unchanged_mode_skips_the_fchmod() {
    let _s = set_features_for_tests(INST_COUNT | INST_CHMOD);
    // the low 12 bits decide: the file type bits of st_mode do not
    assert_eq!(vmm_inst_chmod(0o100644, 0o100644), 0);
    assert_eq!(vmm_inst_chmod(0o644, 0o100644), 0);
    assert_eq!(vmm_inst_chmod(0o40755, 0o40755), 0);
    assert_eq!(vmm_inst_chmod(0o100444, 0o100644), 1);
    assert_eq!(vmm_inst_chmod(0o100644, 0o100444), 1);
    assert_eq!(vmm_inst_chmod(0o104644, 0o100644), 1, "setuid differs");
    assert_eq!(vmm_inst_chmod(0o101644, 0o100644), 1, "sticky differs");
    assert_eq!(counter(ctr::CHMOD), 7);
    assert_eq!(counter(ctr::CHMOD_SAME), 3);
    assert_eq!(counter(ctr::CHMOD_SKIP), 3);
}

#[test]
fn a_cached_volume_answers_the_case_question() {
    let _s = set_features_for_tests(INST_COUNT | INST_CASE);
    // a device not known to be a local disk is never answered from the cache (its number may
    // belong to a volume mounted after the cached one)
    assert!(!super::super::open::known_local(0x0200_0008));
    assert_eq!(vmm_inst_case_dev(0x0200_0008, 0), -1);
    assert_eq!(vmm_inst_case_dev(0x0200_0008, 1), -1);
    super::super::open::know_local_for_tests(0x0100_0004);
    // a local disk whose case this process has not read is not answered either
    volwatch::watch_for_tests(true);
    assert_eq!(vmm_inst_case_dev(0x0100_0004, 0), -1);
    volwatch::record(0x0100_0004, false, volwatch::generation());
    assert_eq!(vmm_inst_case_dev(0x0100_0004, 0), 0);
    // the cache disagrees with the volume: a stale entry, so the volume is asked
    assert_eq!(vmm_inst_case_dev(0x0100_0004, 1), -1);
    assert_eq!(vmm_inst_case_dev(0x0100_0004, -1), -1);
    assert_eq!(vmm_inst_case_dev(0x0100_0004, 2), -1);
    assert_eq!(vmm_inst_case_dev(0x0100_0004, i32::MIN), -1);
    // device 0 is fs_cache's empty entry: its "insensitive" is no answer
    assert_eq!(vmm_inst_case_dev(0, 0), -1);
    // no watcher, no answer (a change could go unseen)
    volwatch::watch_for_tests(false);
    assert_eq!(vmm_inst_case_dev(0x0100_0004, 0), -1);
    assert_eq!(counter(ctr::CASE), 10);
    assert_eq!(counter(ctr::CASE_DEV), 1);
}

/// L5: a lookup the note cannot describe (relative, overlong) drops the old one, and so
/// does a volume change (the noted directory may now be on another volume).
#[test]
fn the_note_does_not_outlive_its_lookup() {
    let _s = set_features_for_tests(INST_COUNT | INST_PARENT);
    note(b"/a/b", 5);
    // SAFETY: a readable relative path.
    unsafe { vmm_inst_parent(b"a/b".as_ptr().cast(), 3, 6) };
    assert_eq!(parent_note(b"/a/b/x"), None);
    note(b"/a/b", 5);
    let long = vec![b'/'; super::super::share::UNIX_MAX + 1];
    // SAFETY: a readable path of the given length.
    unsafe { vmm_inst_parent(long.as_ptr().cast(), long.len() as u32, 6) };
    assert_eq!(parent_note(b"/a/b/x"), None);
    note(b"/a/b", 5);
    volwatch::volumes_changed();
    assert_eq!(parent_note(b"/a/b/x"), None);
    note(b"/a/b", 5);
    assert_eq!(parent_note(b"/a/b/x"), Some(5));
}

/// M3: a device number another volume takes over after an unmount is never answered
/// from what was found for the old volume, nor from a finding made across the change.
#[test]
fn a_reused_device_number_is_not_answered_from_the_old_volume() {
    let _s = set_features_for_tests(INST_COUNT | INST_CASE);
    volwatch::watch_for_tests(true);
    let dev = 0x0100_0009;
    super::super::open::know_local_for_tests(dev);
    volwatch::record(dev, false, volwatch::generation());
    assert_eq!(vmm_inst_case_dev(dev, 0), 0);
    // the volume is unmounted and a case-sensitive one is mounted with the same number; Wine's
    // cache still says "insensitive" for the number
    volwatch::volumes_changed();
    assert!(!super::super::open::known_local(dev));
    assert_eq!(volwatch::case_of(dev), None);
    assert_eq!(vmm_inst_case_dev(dev, 0), -1);
    // a creation finds the new volume local again, but its case is not read yet
    super::super::open::know_local_for_tests(dev);
    assert_eq!(vmm_inst_case_dev(dev, 0), -1);
    // the case read from the new volume: the stale cache is refused, a refreshed one answered
    volwatch::record(dev, true, volwatch::generation());
    assert_eq!(vmm_inst_case_dev(dev, 0), -1);
    assert_eq!(vmm_inst_case_dev(dev, 1), 1);
    // a case read before a change and recorded after it is dropped
    let g = volwatch::generation();
    volwatch::volumes_changed();
    volwatch::record(dev, false, g);
    assert_eq!(volwatch::case_of(dev), None);
    super::super::open::know_local_for_tests(dev);
    assert_eq!(vmm_inst_case_dev(dev, 0), -1);
    volwatch::watch_for_tests(false);
    volwatch::volumes_changed();
}

/// The off arm of an A/B (the variable set to 0) counts what the on arm would change; an unset
/// variable counts nothing.
#[test]
fn the_hooks_count_only_while_the_variable_is_set() {
    {
        let _s = set_features_for_tests(INST_COUNT);
        assert_eq!(vmm_inst_basic(0), 0);
        assert_eq!(vmm_inst_basic(0x80), 0);
        assert_eq!(vmm_inst_chmod(0o644, 0o644), 1);
        assert_eq!(vmm_inst_chmod(0o444, 0o644), 1);
        assert_eq!(vmm_inst_case_dev(5, 1), -1);
        note(b"/a/b", 5);
        let got: Vec<u64> = (0..ctr::N).map(counter).collect();
        assert_eq!(got, [2, 1, 0, 2, 1, 0, 1, 0, 0, 1, 0]);
    }
    let _s = set_features_for_tests(0);
    assert_eq!(vmm_inst_basic(0), 0);
    assert_eq!(vmm_inst_chmod(0o644, 0o644), 1);
    assert_eq!(vmm_inst_case_dev(5, 1), -1);
    note(b"/a/b", 5);
    assert_eq!(parent_note(b"/a/b/x"), None);
    assert!((0..ctr::N).all(|i| counter(i) == 0));
    bump(INST_COUNT, ctr::N);
    assert_eq!(counter(ctr::N), 0);
}

#[test]
fn a_note_is_taken_once_by_the_right_child() {
    let _s = set_features_for_tests(INST_COUNT | INST_PARENT);
    note(b"/a/b", 7);
    assert_eq!(counter(ctr::PARENT), 1);
    // another parent, another length, a sibling whose name starts alike, no slash at all
    assert_eq!(parent_note(b"/a/c/x.txt"), None);
    assert_eq!(parent_note(b"/a/b/c/x.txt"), None);
    assert_eq!(parent_note(b"/a/x.txt"), None);
    assert_eq!(parent_note(b"/a/bc/x.txt"), None);
    assert_eq!(parent_note(b"/a/bc"), None);
    assert_eq!(parent_note(b"x.txt"), None);
    assert_eq!(parent_note(b""), None);
    // none of those used it up
    assert_eq!(parent_note(b"/a/b/x.txt"), Some(7));
    assert_eq!(parent_note(b"/a/b/x.txt"), None);
    // a newer note replaces an older one
    note(b"/a/b", 7);
    note(b"/a/bc", 8);
    assert_eq!(parent_note(b"/a/b/x.txt"), None);
    assert_eq!(parent_note(b"/a/bc/x.txt"), Some(8));
    // a name directly under the root: its parent is "/" (as parent_local_disk cuts it)
    note(b"/", 9);
    assert_eq!(parent_note(b"/x.txt"), Some(9));
    // the device is kept as open.rs keeps it: its low 32 bits (a sign-extended macOS dev_t)
    note(b"/a/b", 0xffff_ffff_8100_0004);
    assert_eq!(parent_note(b"/a/b/x.txt"), Some(0x8100_0004));
}

#[test]
fn a_bad_directory_stores_nothing() {
    let _s = set_features_for_tests(INST_COUNT | INST_PARENT);
    // SAFETY: a null pointer is refused before it is read.
    unsafe { vmm_inst_parent(core::ptr::null(), 4, 7) };
    let long = vec![b'/'; crate::file::share::UNIX_MAX + 1];
    // SAFETY: live slices; the lengths are within them.
    unsafe {
        vmm_inst_parent(b"/a/b".as_ptr().cast(), 0, 7);
        vmm_inst_parent(long.as_ptr().cast(), long.len() as u32, 7);
        vmm_inst_parent(b"a/b".as_ptr().cast(), 3, 7);
        vmm_inst_parent(b"./a".as_ptr().cast(), 3, 7);
    }
    assert_eq!(counter(ctr::PARENT), 0);
    assert_eq!(parent_note(b"/a/b/x"), None);
    assert_eq!(parent_note(b"a/b/x"), None);
    // the longest path that is kept
    let dir = &long[..crate::file::share::UNIX_MAX];
    note(dir, 7);
    assert_eq!(counter(ctr::PARENT), 1);
    let mut child = dir.to_vec();
    child.extend_from_slice(b"/x");
    assert_eq!(parent_note(&child), Some(7));
}

#[test]
fn another_thread_cannot_take_a_note() {
    let _s = set_features_for_tests(INST_COUNT | INST_PARENT);
    note(b"/a/b", 7);
    let other = std::thread::spawn(|| parent_note(b"/a/b/x.txt"))
        .join()
        .unwrap();
    assert_eq!(other, None);
    // and its try left the note for its owner
    assert_eq!(parent_note(b"/a/b/x.txt"), Some(7));
    // a note made on another thread is not this thread's
    std::thread::spawn(|| note(b"/a/b", 8)).join().unwrap();
    assert_eq!(parent_note(b"/a/b/x.txt"), None);
}

/// The two interleavings of two writers that a pair of plain stores would get wrong, replayed
/// step by step (the second writer stands in as another directory: its key differs as another
/// thread's would).
#[test]
fn a_writer_caught_between_its_two_steps_gives_nobody_its_device() {
    let _s = set_features_for_tests(INST_COUNT | INST_PARENT);
    // writer B has stored its device and not yet its key: A's note is gone, B's is not there yet
    note(b"/a", 1);
    let word = NOTE_DEV.load(Ordering::Relaxed);
    let seq = (word >> 32) + 1;
    NOTE_DEV.store(seq << 32 | 2, Ordering::Relaxed);
    assert_eq!(parent_note(b"/a/x"), None);
    assert_eq!(parent_note(b"/b/x"), None);
    NOTE_KEY.store(note_key(dir_hash(b"/b"), seq), Ordering::Relaxed);
    assert_eq!(parent_note(b"/a/x"), None);
    assert_eq!(parent_note(b"/b/x"), Some(2));
    // writer B stored its device, then A noted completely, then B's key store came late: B's key
    // names a sequence that is gone, so neither take gets anything (never A's device for B)
    let word = NOTE_DEV.load(Ordering::Relaxed);
    let seq_b = (word >> 32) + 1;
    NOTE_DEV.store(seq_b << 32 | 2, Ordering::Relaxed);
    note(b"/a", 1);
    NOTE_KEY.store(note_key(dir_hash(b"/b"), seq_b), Ordering::Relaxed);
    assert_eq!(parent_note(b"/b/x"), None);
    assert_eq!(parent_note(b"/a/x"), None);
}

/// Threads noting and taking at once: a take only ever returns the device its own thread noted.
#[test]
fn concurrent_notes_never_cross_threads() {
    let _s = set_features_for_tests(INST_COUNT | INST_PARENT);
    const THREADS: u64 = 8;
    const ROUNDS: u32 = 20_000;
    let start = std::sync::Barrier::new(THREADS as usize);
    let hits: u64 = std::thread::scope(|s| {
        let workers: Vec<_> = (0..THREADS)
            .map(|t| {
                let start = &start;
                s.spawn(move || {
                    // half of the threads share one directory: only the thread tells them apart
                    let dir = format!("/inst1/dir{}", t / 2).into_bytes();
                    let mut child = dir.clone();
                    child.extend_from_slice(b"/file.bin");
                    let dev = 1000 + t;
                    let mut hits = 0u64;
                    start.wait();
                    for _ in 0..ROUNDS {
                        note(&dir, dev);
                        if let Some(got) = parent_note(&child) {
                            assert_eq!(got, dev, "thread {t} took another thread's device");
                            hits += 1;
                        }
                    }
                    hits
                })
            })
            .collect();
        workers.into_iter().map(|w| w.join().unwrap()).sum()
    });
    assert!(hits > 0, "no note survived");
    assert!(hits <= counter(ctr::PARENT));
    // alone, every note is taken
    note(b"/inst1/alone", 5);
    assert_eq!(parent_note(b"/inst1/alone/x"), Some(5));
}

/// The census line fits PIPE_BUF with every counter and the mask at their largest, ends in a
/// newline and names every counter.
#[test]
fn census_line_fits_one_atomic_pipe_write() {
    let _s = set_features_for_tests(!DECIDED);
    for c in &COUNTERS.0 {
        c.store(u64::MAX, Ordering::Relaxed);
    }
    let b = census_line();
    let line = core::str::from_utf8(b.as_bytes()).unwrap();
    assert!(
        line.len() <= 512 && line.ends_with('\n'),
        "{} bytes",
        line.len()
    );
    assert_eq!(line.matches('\n').count(), 1);
    assert!(line.starts_with("vmmate-nt: inst1 pid "), "{line}");
    assert!(
        line.contains(&format!(": switch {} basic ", !DECIDED & !INST_COUNT)),
        "{line}"
    );
    for n in ctr::NAMES {
        assert!(
            line.contains(&format!(" {n} {}", u64::MAX)),
            "{n} in {line}"
        );
    }
    drop(_s);
    let _s = set_features_for_tests(INST_COUNT | ALL);
    let b = census_line();
    let line = core::str::from_utf8(b.as_bytes()).unwrap();
    let want = "switch 31 basic 0 basic-zero 0 basic-skip 0 chmod 0 chmod-same 0 chmod-skip 0 \
                parent 0 parent-dev 0 parent-miss 0 case 0 case-dev 0\n";
    assert!(line.ends_with(want), "{line}");
}

/// The registry line fits PIPE_BUF with every counter at its largest, ends in a newline and names
/// every counter; the counts it reads are the registry client's own.
#[test]
fn registry_line_fits_one_atomic_pipe_write() {
    let b = reg_line(&[u64::MAX; 17]);
    let line = core::str::from_utf8(b.as_bytes()).unwrap();
    assert!(
        line.len() <= 512 && line.ends_with('\n'),
        "{} bytes",
        line.len()
    );
    assert_eq!(line.matches('\n').count(), 1);
    assert!(line.starts_with("vmmate-nt: inst1 pid "), "{line}");
    for n in REG_NAMES {
        assert!(
            line.contains(&format!(" {n} {}", u64::MAX)),
            "{n} in {line}"
        );
    }
    let b = reg_line(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17]);
    let line = core::str::from_utf8(b.as_bytes()).unwrap();
    assert!(
        line.ends_with(
            ": reg calls 1 sleep 2 open 3 create 4 set 5 close 6 other 7 lopen 8 lomiss 9 lclose 10 lcmiss 11 adopt 12 dclose 13 dflush 14 dsync 15 dinval 16 dnoslot 17\n"
        ),
        "{line}"
    );
    // nothing sent in this test process: the operations sum to what the ring counted at most
    let c = reg_counts();
    assert!(c[2] + c[3] + c[4] + c[5] + c[6] <= c[0], "{c:?}");
    // and nothing deferred: no ring is open here, so part 2's counters are all zero
    assert_eq!(c[12..], [0; 5], "{c:?}");
}

/// Part 2's switch has one grammar: the native server's reading of `VMMATE_INSTALL_FAST` for its
/// deferred closes (vmmate-server dclose.rs `names_reg`) names the registry piece exactly when [`parse`]
/// does, on every value; and with the piece off, or in a process whose registry ring is not
/// open, nothing is deferred and no request is answered here.
#[test]
fn the_registry_piece_is_one_switch_on_both_sides() {
    use vmmate_server::{client, dclose};
    for v in [
        "",
        "0",
        " 0 ",
        "off",
        "OFF",
        "Off",
        "1",
        " 1\n",
        "basic",
        "reg",
        "REG",
        " reg ",
        "files",
        "files,reg",
        "reg,files",
        "basic chmod",
        "basic\treg",
        "reg,,",
        ",reg",
        "regs",
        "re,g",
        "nonsense",
        "true",
        "2",
        "11",
        "1,basic",
        "0,basic",
        "0,reg",
        "off,reg",
        "1 reg",
        "reg 0",
    ] {
        assert_eq!(
            parse(v.as_bytes()) & INST_REG != 0,
            dclose::names_reg(v.as_bytes()),
            "{v:?}"
        );
    }
    // the piece decides, and only with VMMATE_NT enabled
    let reg = |vars: &'static [(&'static str, &'static str)]| decide(&cfg(vars)) & INST_REG != 0;
    assert!(!reg(&[]));
    assert!(!reg(&[("VMMATE_INSTALL_FAST", "0")]));
    assert!(!reg(&[("VMMATE_INSTALL_FAST", "off")]));
    assert!(!reg(&[("VMMATE_INSTALL_FAST", "files")]));
    assert!(!reg(&[("VMMATE_INSTALL_FAST", "1"), ("VMMATE_NT", "0")]));
    assert!(reg(&[("VMMATE_INSTALL_FAST", "1")]));
    assert!(reg(&[("VMMATE_INSTALL_FAST", "reg")]));
    assert!(reg(&[
        ("VMMATE_INSTALL_FAST", "reg"),
        ("VMMATE_NT_FILE", "0")
    ]));
    // this process never opened a registry ring: asking for deferral turns nothing on
    client::dq_want();
    assert!(client::dq_wanted() && !client::DQ.on() && !client::dq_queued(0x1000_0004));
    assert!(!client::dq_idle_flush());
}
