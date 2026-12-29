//! The index side's tests with a fake helper (docs/specs/font-metrics-helper.md section 8, HB-1 to
//! HB-12): the fake (src/bin/fake_fontmetrics.rs) is copied into a directory of its own per test
//! and answers from the files the test writes there.

use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use vmmate_fontidx::synth::*;
use vmmate_fontidx::*;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("vmmate-fontidx-hb-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn all(_: &Path) -> bool {
    true
}

fn wait_until_it_starts(helper: &Path) {
    // a child another test thread forks while the copy is open for writing holds that
    // descriptor until it execs, and the copy cannot start meanwhile (ETXTBSY): wait for it
    let t = std::time::Instant::now();
    while !matches!(helper::probe(helper), helper::Probe::Ready(_)) {
        assert!(
            t.elapsed() < std::time::Duration::from_secs(10),
            "the fake helper does not start"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// A test bed: an engine root with four data files (a.ttf accepted by FONT-6, b.ttf with an
/// EBLC table, c.fon an MZ file, d.dat neither) and a fake helper beside its control files.
struct Bed {
    root: PathBuf,
    helper_dir: PathBuf,
    helper: PathBuf,
}

impl Bed {
    fn new(name: &str) -> Bed {
        let root = tmp(name);
        let fonts = root.join("share/wine/fonts");
        std::fs::create_dir_all(&fonts).unwrap();
        std::fs::write(fonts.join("a.ttf"), sfnt(&ft_e1_tables(false))).unwrap();
        let mut t = ft_e1_tables(false);
        t.push((*b"EBLC", vec![0; 8]));
        std::fs::write(fonts.join("b.ttf"), sfnt(&t)).unwrap();
        std::fs::write(fonts.join("c.fon"), b"MZ\x90\0fon").unwrap();
        std::fs::write(fonts.join("d.dat"), b"true\0\0\0\0").unwrap();
        let helper_dir = root.join("helper");
        std::fs::create_dir_all(&helper_dir).unwrap();
        let helper = helper_dir.join("vmmate-fontmetrics");
        std::fs::copy(env!("CARGO_BIN_EXE_vmmate-fake-fontmetrics"), &helper).unwrap();
        wait_until_it_starts(&helper);
        std::fs::remove_file(helper_dir.join("runs.log")).unwrap();
        Bed {
            root,
            helper_dir,
            helper,
        }
    }

    fn put(&self, name: &str, b: &[u8]) {
        std::fs::write(self.helper_dir.join(name), b).unwrap();
    }

    fn log(&self, name: &str) -> Vec<String> {
        std::fs::read_to_string(self.helper_dir.join(name))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Build with the helper; the data records and whether the build is degraded.
    fn build(&self) -> (Vec<ReadRecord>, bool) {
        self.build_with(Some(&self.helper))
    }

    fn build_with(&self, h: Option<&Path>) -> (Vec<ReadRecord>, bool) {
        let data = data_files(&self.root).unwrap();
        let b = build_index(data.as_ref(), b"", all, h);
        let (_, recs, host) = read_index(&b.bytes.unwrap());
        assert!(host.is_empty());
        (recs, b.degraded)
    }
}

impl Drop for Bed {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn kinds(recs: &[ReadRecord]) -> Vec<(u32, usize)> {
    recs.iter().map(|r| (r.kind, r.entries.len())).collect()
}

fn metrics(v: u8) -> [u8; 80] {
    let mut m = [0u8; 80];
    for (i, x) in m.iter_mut().enumerate() {
        *x = v.wrapping_add(i as u8);
    }
    m
}

fn faces(f: &[FaceSpec]) -> Vec<u8> {
    response(Some(f))
}

#[test]
fn hb1_status_0_everywhere() {
    let bed = Bed::new("hb1");
    let (recs, degraded) = bed.build();
    assert_eq!(kinds(&recs), [(0, 0); 4]);
    assert!(!degraded);
    // IDX-1: every file that passed FONT-1, in index order, by its canonical path
    let fonts = std::fs::canonicalize(bed.root.join("share/wine/fonts")).unwrap();
    let want: Vec<String> = ["a.ttf", "b.ttf", "c.fon", "d.dat"]
        .iter()
        .map(|n| fonts.join(n).to_string_lossy().into_owned())
        .collect();
    assert_eq!(bed.log("requests.log"), want);
}

#[test]
fn hb2_status_1_no_faces() {
    let bed = Bed::new("hb2");
    bed.put("resp-default.bin", &faces(&[]));
    let (recs, degraded) = bed.build();
    assert!(!degraded, "healthy helper build was degraded");
    assert_eq!(kinds(&recs), [(1, 0); 4]);
}

#[test]
fn hb3_hb4_type_1_faces() {
    let bed = Bed::new("hb3");
    bed.put("resp-0.bin", &faces(&[(1, 1, 0, Some(metrics(3)), vec![])]));
    bed.put("resp-1.bin", &faces(&[(1, 1, 0, Some(metrics(4)), vec![])]));
    let (recs, degraded) = bed.build();
    assert!(!degraded);
    assert_eq!(kinds(&recs), [(1, 1), (0, 0), (0, 0), (0, 0)]);
    let e = &recs[0].entries[0];
    assert_eq!((e.face_type, e.declared), (1, 1));
    assert_eq!(e.metrics.as_deref(), Some(metrics(3).as_slice()));
    let (_, blobs) = sfnt::file_faces(
        &sfnt(&ft_e1_tables(false)).as_slice(),
        &sfnt::Budget::new(u64::MAX),
    )
    .unwrap();
    assert_eq!(e.payload, blobs[0]);
    // without metrics; a wrong sfnt offset; more faces than declared; declared values that differ
    for (resp, kind) in [
        (faces(&[(1, 1, 0, None, vec![])]), 1),
        (faces(&[(1, 1, 12, None, vec![])]), 0),
        (
            faces(&[(1, 1, 0, None, vec![]), (1, 1, 0, None, vec![])]),
            0,
        ),
        (faces(&[(1, 2, 0, None, vec![])]), 0),
        (faces(&[(3, 1, 4, None, vec![1])]), 0),
    ] {
        bed.put("resp-0.bin", &resp);
        let (recs, degraded) = bed.build();
        assert!(!degraded, "degraded for {resp:?}");
        assert_eq!(recs[0].kind, kind, "{resp:?}");
        if kind == 1 {
            assert_eq!(recs[0].entries[0].metrics, None);
        }
    }
}

#[test]
fn hb5_hb6_types_2_and_3() {
    let bed = Bed::new("hb5");
    let p100: Vec<u8> = (0..100).collect();
    bed.put(
        "resp-3.bin",
        &faces(&[(3, 1, 0, Some(metrics(9)), p100.clone())]),
    );
    bed.put(
        "resp-2.bin",
        &faces(&[
            (2, 2, 0, None, vec![5; 7]),
            (2, 2, 0, Some(metrics(1)), vec![6; 9]),
        ]),
    );
    let (recs, degraded) = bed.build();
    assert!(!degraded, "healthy helper build was degraded");
    assert_eq!(kinds(&recs), [(0, 0), (0, 0), (1, 2), (1, 1)]);
    assert_eq!(recs[3].entries[0].payload, p100);
    assert_eq!(recs[3].entries[0].face_type, 3);
    assert_eq!(
        recs[3].entries[0].metrics.as_deref(),
        Some(metrics(9).as_slice())
    );
    assert_eq!(
        (
            recs[2].entries[0].payload.clone(),
            recs[2].entries[1].payload.clone()
        ),
        (vec![5; 7], vec![6; 9])
    );
    assert_eq!(recs[2].entries[1].declared, 2);
    // a type 2 face in a file without MZ, a type 3 face in one with it: in-process
    bed.put("resp-0.bin", &faces(&[(2, 1, 0, None, vec![1])]));
    bed.put("resp-2.bin", &faces(&[(3, 1, 0, None, vec![1])]));
    let (recs, degraded) = bed.build();
    assert!(!degraded, "healthy helper build was degraded");
    assert_eq!(kinds(&recs), [(0, 0), (0, 0), (0, 0), (1, 1)]);
}

/// A response with one face record whose bytes `f` changes.
fn broken(f: impl Fn(&mut Vec<u8>)) -> Vec<u8> {
    let mut r = faces(&[(3, 1, 0, None, vec![1, 2, 3, 4])]);
    f(&mut r);
    r
}

#[test]
fn hb7_malformed_responses() {
    let set = |r: &mut Vec<u8>, at: usize, v: u32| r[at..at + 4].copy_from_slice(&v.to_le_bytes());
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("bad magic", broken(|r| r[0] = b'X')),
        ("status 2", broken(|r| set(r, 4, 2))),
        ("count 257", broken(|r| set(r, 8, 257))),
        ("length 6", broken(|r| set(r, 12, 6))),
        ("length 70,000", broken(|r| set(r, 12, 70_000))),
        ("type 4", broken(|r| set(r, 16, 4))),
        ("has metrics 2", broken(|r| set(r, 28, 2))),
        ("type 1 with a payload", broken(|r| set(r, 16, 1))),
        ("payload past its record", broken(|r| set(r, 112, 9))),
        (
            "type 2 with an sfnt offset",
            broken(|r| {
                set(r, 16, 2);
                set(r, 24, 4);
            }),
        ),
        ("metrics without has metrics", broken(|r| r[40] = 1)),
        (
            "status 0 with a count",
            response(None)
                .into_iter()
                .chain([])
                .collect::<Vec<u8>>()
                .iter()
                .enumerate()
                .map(|(i, &b)| if i == 8 { 1 } else { b })
                .collect(),
        ),
        // the stream ends inside the record (a response carries no length of its own, so a short
        // record is only seen where the stream ends)
        ("truncated", broken(|r| r.truncate(r.len() - 4))),
    ];
    for (what, resp) in cases {
        let bed = Bed::new(&format!("hb7-{}", what.replace([' ', ','], "")));
        bed.put("resp-default.bin", &faces(&[]));
        if what == "truncated" {
            bed.put("exit-after", b"2 0");
        }
        bed.put("resp-0.bin", &faces(&[(1, 1, 0, Some(metrics(1)), vec![])]));
        bed.put("resp-1.bin", &resp);
        let (recs, degraded) = bed.build();
        assert!(degraded, "{what}");
        assert_eq!(kinds(&recs), [(1, 1), (0, 0), (0, 0), (0, 0)], "{what}");
    }
}

#[test]
fn hb8_helper_failures() {
    // exits 1 after the second response
    let bed = Bed::new("hb8-exit");
    bed.put("resp-default.bin", &faces(&[]));
    bed.put("exit-after", b"2 1");
    let (recs, degraded) = bed.build();
    assert!(degraded);
    assert_eq!(kinds(&recs), [(1, 0), (1, 0), (0, 0), (0, 0)]);
    // exits 3 after the second response
    bed.put("exit-after", b"2 3");
    let (recs, degraded) = bed.build();
    assert!(degraded);
    assert_eq!(kinds(&recs), [(1, 0), (1, 0), (0, 0), (0, 0)]);
    // answers everything, then exits 1
    bed.put("exit-after", b"4 1");
    let (recs, degraded) = bed.build();
    assert!(degraded);
    assert_eq!(kinds(&recs), [(1, 0); 4]);
    // kills itself with SIGKILL after the first response
    bed.put("exit-after", b"1 kill");
    let (recs, degraded) = bed.build();
    assert!(degraded);
    assert_eq!(kinds(&recs), [(1, 0), (0, 0), (0, 0), (0, 0)]);
    // writes half of the second response and exits 0: never salvaged
    let bed = Bed::new("hb8-half");
    bed.put("resp-default.bin", &faces(&[]));
    bed.put("resp-0.bin", &faces(&[(1, 1, 0, Some(metrics(1)), vec![])]));
    bed.put(
        "resp-1.bin",
        &faces(&[(3, 1, 0, Some(metrics(2)), vec![7; 64])]),
    );
    bed.put("half-1", b"");
    let (recs, degraded) = bed.build();
    assert!(degraded);
    assert_eq!(kinds(&recs), [(1, 1), (0, 0), (0, 0), (0, 0)]);
    // sleeps 5 s before its second answer: killed after 2 s
    let bed = Bed::new("hb8-sleep");
    bed.put("resp-default.bin", &faces(&[]));
    bed.put("sleep-1", b"5000");
    let t = std::time::Instant::now();
    let (recs, degraded) = bed.build();
    assert!(degraded);
    assert!(
        t.elapsed() < std::time::Duration::from_millis(4500),
        "{:?}",
        t.elapsed()
    );
    assert_eq!(kinds(&recs), [(1, 0), (0, 0), (0, 0), (0, 0)]);
    // missing, or protocol 2: the no-helper index (own type 1 entries without metrics, the rest
    // in-process), not degraded
    let bed = Bed::new("hb8-none");
    let missing = bed.helper_dir.join("nothing-here");
    assert_eq!(helper::probe(&missing), helper::Probe::Missing);
    let (recs, degraded) = bed.build_with(Some(&missing));
    assert!(!degraded);
    assert_eq!(kinds(&recs), [(1, 1), (0, 0), (0, 0), (0, 0)]);
    assert_eq!(recs[0].entries[0].metrics, None);
    bed.put("version.txt", b"vmmate-fontmetrics 2 7");
    assert_eq!(helper::probe(&bed.helper), helper::Probe::OtherProtocol);
    let (recs, degraded) = bed.build();
    assert!(!degraded);
    assert_eq!(kinds(&recs), [(1, 1), (0, 0), (0, 0), (0, 0)]);
    assert!(!bed.log("runs.log").contains(&"batch".to_string()));
    // a line not of section 2's form: a failure that may be temporary
    for v in [
        "vmmate-fontmetrics 1",
        "other 1 7",
        "vmmate-fontmetrics 1 7 x",
        "vmmate-fontmetrics 1 x",
        "vmmate-fontmetrics x 7",
        "",
    ] {
        bed.put("version.txt", v.as_bytes());
        assert_eq!(helper::probe(&bed.helper), helper::Probe::Failed, "{v}");
    }
    assert_eq!(helper::locate(Some("relative/path".as_ref()), None), None);
    assert_eq!(
        helper::locate(None, Some(Path::new("/app/MacOS"))),
        Some(PathBuf::from("/app/MacOS/vmmate-fontmetrics"))
    );
    assert_eq!(
        helper::locate(Some("/x/h".as_ref()), Some(Path::new("/app"))),
        Some(PathBuf::from("/x/h"))
    );
}

#[test]
fn hb9_the_helper_runs_only_when_the_index_is_built() {
    let bed = Bed::new("hb9");
    let home = bed.root.join("home");
    bed.put("resp-0.bin", &faces(&[(1, 1, 0, Some(metrics(7)), vec![])]));
    let far = || std::time::Instant::now() + std::time::Duration::from_secs(120);
    let run = || {
        current_index(
            &home,
            &bed.root,
            5,
            || Some(Vec::new()),
            all,
            Some(&bed.helper),
            far(),
            |_| {},
        )
    };
    let one = run();
    assert!(one.built && one.helper_ran && !one.degraded);
    assert_eq!(one.version.as_deref(), Some("vmmate-fontmetrics 1 7"));
    let two = run();
    assert!(!two.built);
    assert_eq!(two.path, one.path);
    // CACHE-2: no helper process at all for a valid index, --version included
    assert_eq!(bed.log("runs.log"), ["version", "batch"]);
    // a helper file with another size or modification time: a new index, the helper runs again
    // (replaced via a fresh copy and rename, as an update does, not modified in place: macOS
    // sometimes SIGKILLs an executable edited in place for a stale cached code signature;
    // wait_until_it_starts probes the copy in `next` before renaming it into place)
    let touch = |secs: u64| {
        let next_dir = bed.root.join("next");
        std::fs::create_dir_all(&next_dir).unwrap();
        let next = next_dir.join("vmmate-fontmetrics");
        let _ = std::fs::remove_file(&next);
        std::fs::copy(env!("CARGO_BIN_EXE_vmmate-fake-fontmetrics"), &next).unwrap();
        let f = std::fs::File::options().write(true).open(&next).unwrap();
        f.set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs))
            .unwrap();
        drop(f);
        wait_until_it_starts(&next);
        std::fs::rename(&next, &bed.helper).unwrap();
    };
    touch(2_000_000);
    let three = run();
    assert!(three.built && three.helper_ran);
    assert!(!three.degraded, "rebuilt index was degraded");
    assert_ne!(three.path, one.path);
    assert_eq!(
        bed.log("runs.log"),
        ["version", "batch", "version", "batch"]
    );
    // the version line alone is not in the fingerprint
    bed.put("version.txt", b"vmmate-fontmetrics 1 8");
    assert!(!run().built);
    // CACHE-3: a degraded build is reused in the same hour, under its own name
    bed.put("resp-default.bin", b"garbage!");
    touch(3_000_000);
    let four = run();
    assert!(four.built && four.degraded);
    let five = run();
    assert!(!five.built);
    assert_eq!(five.path, four.path);
    assert_eq!(
        bed.log("runs.log").iter().filter(|l| *l == "batch").count(),
        3
    );
}

#[test]
fn hb10_largest_payload() {
    let bed = Bed::new("hb10");
    let p: Vec<u8> = (0..65_536u32).map(|i| (i % 251) as u8).collect();
    bed.put(
        "resp-3.bin",
        &faces(&[(3, 1, 0, Some(metrics(5)), p.clone())]),
    );
    let (recs, degraded) = bed.build();
    assert!(!degraded);
    assert_eq!(recs[3].kind, 1);
    assert_eq!(recs[3].entries[0].payload, p);
}

#[test]
fn hb11_exit_5_keeps_every_answer_degraded() {
    let bed = Bed::new("hb11");
    bed.put("resp-default.bin", &faces(&[]));
    bed.put("resp-0.bin", &faces(&[(1, 1, 0, Some(metrics(1)), vec![])]));
    bed.put("exit-after", b"4 5");
    let (recs, degraded) = bed.build();
    assert!(degraded);
    assert_eq!(kinds(&recs), [(1, 1), (1, 0), (1, 0), (1, 0)]);
    assert_eq!(
        recs[0].entries[0].metrics.as_deref(),
        Some(metrics(1).as_slice())
    );
    // status 5 before every answer: as IDX-6
    bed.put("exit-after", b"2 5");
    let (recs, degraded) = bed.build();
    assert!(degraded);
    assert_eq!(kinds(&recs), [(1, 1), (1, 0), (0, 0), (0, 0)]);
}

#[test]
fn hb12_an_existing_helper_that_cannot_be_used_is_degraded() {
    let no_helper = [(1, 1), (0, 0), (0, 0), (0, 0)];
    // --version exits 1
    let bed = Bed::new("hb12-exit");
    bed.put("version-exit", b"1");
    let (recs, degraded) = bed.build();
    assert!(degraded);
    assert_eq!(kinds(&recs), no_helper);
    assert_eq!(recs[0].entries[0].metrics, None);
    // --version sleeps 5 s: given up after 2 s
    let bed = Bed::new("hb12-sleep");
    bed.put("version-sleep", b"5000");
    let t = std::time::Instant::now();
    let (recs, degraded) = bed.build();
    assert!(degraded);
    assert!(t.elapsed() < std::time::Duration::from_millis(4000));
    assert_eq!(kinds(&recs), no_helper);
    // --version answers, then the file is gone when --batch 1 is started
    let bed = Bed::new("hb12-gone");
    bed.put("version-remove", b"");
    let (recs, degraded) = bed.build();
    assert!(degraded);
    assert_eq!(kinds(&recs), no_helper);
    assert!(!bed.helper.exists());
    // the file exists but is not executable
    let bed = Bed::new("hb12-noexec");
    std::fs::write(&bed.helper, b"not a program").unwrap();
    assert_eq!(helper::probe(&bed.helper), helper::Probe::Failed);
    let (recs, degraded) = bed.build();
    assert!(degraded);
    assert_eq!(kinds(&recs), no_helper);
}

#[test]
fn hb12_the_version_line_counts_when_another_process_holds_the_pipe() {
    let bed = Bed::new("hb12-hold");
    bed.put("version-hold", b"3000");
    assert!(matches!(
        helper::probe(&bed.helper),
        helper::Probe::Ready(_)
    ));
    let (recs, degraded) = bed.build();
    assert!(!degraded);
    assert_eq!(kinds(&recs), [(0, 0); 4]);
}

#[test]
fn idx7_empty_environment_and_no_inherited_descriptors() {
    let bed = Bed::new("idx7");
    // a descriptor of the test process without close-on-exec, at a high number
    // SAFETY: duplicating standard input; the result is closed below.
    let fd = unsafe { libc::fcntl(0, libc::F_DUPFD, 200) };
    assert!(fd >= 200);
    let (_, degraded) = bed.build();
    // SAFETY: fd is ours.
    unsafe { libc::close(fd) };
    assert!(!degraded, "healthy helper build was degraded");
    let line = bed.log("inherited.log").join("");
    let (env, fds) = line.split_once(' ').unwrap();
    assert_eq!(env, "env=0");
    let fds: Vec<u32> = fds
        .trim_start_matches("fds=")
        .split(',')
        .map(|s| s.parse().unwrap())
        .collect();
    // standard streams and the descriptor the fake lists /dev/fd with
    assert!(fds.len() >= 3, "{fds:?}");
    assert!(fds.iter().all(|&f| f <= 3), "{fds:?}");
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "APFS refuses a file name that is not UTF-8 (EILSEQ), so the unsendable path cannot exist there"
)]
fn host_files_go_after_data_files_and_unsendable_paths_stay_in_process() {
    let bed = Bed::new("order");
    let host = bed.root.join("host");
    std::fs::create_dir_all(&host).unwrap();
    std::fs::write(host.join("h.ttf"), sfnt(&ft_e1_tables(true))).unwrap();
    let odd = host.join(std::ffi::OsStr::from_bytes(b"odd\xff.ttf"));
    std::fs::write(&odd, sfnt(&ft_e1_tables(true))).unwrap();
    let list = [
        host.join("h.ttf").as_os_str().as_bytes(),
        odd.as_os_str().as_bytes(),
        b"",
    ]
    .join(&0u8);
    bed.put("resp-default.bin", &faces(&[(1, 1, 0, None, vec![])]));
    let data = data_files(&bed.root).unwrap();
    let b = build_index(data.as_ref(), &list, all, Some(&bed.helper));
    assert!(!b.degraded, "healthy helper build was degraded");
    let (_, _, hosts) = read_index(&b.bytes.unwrap());
    assert_eq!(kinds(&hosts), [(1, 1), (0, 0)]);
    let reqs = bed.log("requests.log");
    assert_eq!(reqs.len(), 5);
    assert!(reqs[4].ends_with("/host/h.ttf"), "{reqs:?}");
}
