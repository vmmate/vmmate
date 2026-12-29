//! The helper side of the contract's tests (docs/specs/font-metrics-helper.md section 8): the
//! response format, the files that answer in-process, and byte flips that never crash, hang or
//! break the format. The command line and the request errors are tests/protocol.rs.

use super::*;
use crate::fontindex::tests::{fon, font};

/// One face record of a response, as the index side reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Rec {
    pub ty: u32,
    pub declared: u32,
    pub sfnt: u32,
    pub metrics: Option<Vec<u8>>,
    pub payload: Vec<u8>,
}

fn u32_at(r: &[u8], at: usize) -> Result<u32, String> {
    r.get(at..at + 4)
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
        .ok_or_else(|| format!("short at {at}"))
}

/// The status and faces of one response, checked as strictly as IDX-6 and section 5 say; the
/// response must be exactly `r`.
pub(crate) fn check_response(r: &[u8]) -> Result<(u32, Vec<Rec>), String> {
    if r.get(..4) != Some(b"MFM1") {
        return Err("magic".into());
    }
    let status = u32_at(r, 4)?;
    let count = u32_at(r, 8)? as usize;
    match status {
        0 if count == 0 && r.len() == 12 => return Ok((0, Vec::new())),
        0 => return Err("status 0 with faces or trailing bytes".into()),
        1 if count <= 256 => {}
        _ => return Err(format!("status {status} count {count}")),
    }
    let mut at = 12;
    let mut out = Vec::new();
    for _ in 0..count {
        let len = u32_at(r, at)? as usize;
        if !len.is_multiple_of(4)
            || !(RECORD_FIXED..=MAX_RECORD).contains(&len)
            || at + len > r.len()
        {
            return Err(format!("record length {len}"));
        }
        let rec = &r[at..at + len];
        let ty = u32_at(rec, 4)?;
        let declared = u32_at(rec, 8)?;
        let sfnt = u32_at(rec, 12)?;
        let has = u32_at(rec, 16)?;
        let metrics = &rec[20..100];
        let plen = u32_at(rec, 100)? as usize;
        if !(1..=3).contains(&ty) || has > 1 {
            return Err(format!("type {ty} has metrics {has}"));
        }
        if (ty == 1) != (plen == 0) || plen > PAYLOAD_LIMIT || RECORD_FIXED + plen > len {
            return Err(format!("type {ty} payload {plen} in {len}"));
        }
        let pad = len - RECORD_FIXED - plen;
        if pad > 3 || rec[RECORD_FIXED + plen..].iter().any(|&b| b != 0) {
            return Err("padding".into());
        }
        if has == 0 && metrics.iter().any(|&b| b != 0) {
            return Err("metrics without has metrics".into());
        }
        if ty == 2 && sfnt != 0 {
            return Err("type 2 with an sfnt offset".into());
        }
        if declared == 0 || out.first().is_some_and(|f: &Rec| f.declared != declared) {
            return Err(format!("declared faces {declared}"));
        }
        out.push(Rec {
            ty,
            declared,
            sfnt,
            metrics: (has == 1).then(|| metrics.to_vec()),
            payload: rec[RECORD_FIXED..RECORD_FIXED + plen].to_vec(),
        });
        at += len;
    }
    if at != r.len() {
        return Err("trailing bytes".into());
    }
    if out.len() > out.first().map_or(0, |f| f.declared as usize) {
        return Err("more faces than declared".into());
    }
    Ok((1, out))
}

fn respond(d: &[u8]) -> Vec<u8> {
    fontindex::parse_bytes(d)
        .and_then(|faces| encode(d, &faces))
        .unwrap_or_else(in_process)
}

/// A scratch directory under the real (link-free) temporary directory.
fn scratch(name: &str) -> std::path::PathBuf {
    let base = std::fs::canonicalize(std::env::temp_dir()).unwrap();
    let dir = base.join(format!("vmmate-fontmetrics-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// ttcf header for `n` faces all pointing at one sfnt that follows it.
fn collection(n: u32, sfnt: &[u8]) -> Vec<u8> {
    let at = 12 + 4 * n;
    let mut d = b"ttcf".to_vec();
    d.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    d.extend_from_slice(&n.to_be_bytes());
    for _ in 0..n {
        d.extend_from_slice(&at.to_be_bytes());
    }
    let mut s = sfnt.to_vec();
    let tables = u16::from_be_bytes([s[4], s[5]]) as usize;
    for i in 0..tables {
        let r = 12 + i * 16 + 8;
        let o = u32::from_be_bytes(s[r..r + 4].try_into().unwrap()) + at;
        s[r..r + 4].copy_from_slice(&o.to_be_bytes());
    }
    d.extend_from_slice(&s);
    d
}

/// A `name` table with Microsoft family and style names.
fn names() -> Vec<u8> {
    let mut name = vec![0, 0, 0, 2, 0, 30];
    for (id, off) in [(1u16, 0u16), (2, 6)] {
        for v in [3u16, 1, 0x409, id, 6, off] {
            name.extend_from_slice(&v.to_be_bytes());
        }
    }
    name.extend_from_slice(b"\0F\0a\0m\0R\0e\0g");
    name
}

/// A face win32u's reader refuses (embedded bitmaps) and FreeType loads: type 3.
fn ft_font() -> Vec<u8> {
    font(2048, &[(b"name", names()), (b"EBDT", vec![0; 4])])
}

/// The synthetic corpus: one font of every kind the helper answers.
fn samples() -> Vec<(&'static str, Vec<u8>)> {
    let mut post = vec![0u8; 32];
    post[12..16].copy_from_slice(&1u32.to_be_bytes());
    let sbix = vec![0, 1, 0, 1, 0, 0, 0, 1, 0, 0, 0, 12, 0, 16, 0, 72];
    vec![
        ("sfnt", font(2048, &[(b"post", post), (b"name", names())])),
        ("sbix", font(1000, &[(b"sbix", sbix), (b"name", names())])),
        ("fon", fon(b"MS Sans Serif", 700, 1, 0)),
        ("ft", ft_font()),
        ("ttc", collection(3, &font(2048, &[(b"name", names())]))),
    ]
}

#[test]
fn every_kind_of_face_is_answered() {
    let s = samples();
    let get = |n: &str| s.iter().find(|(k, _)| *k == n).unwrap().1.clone();
    // a Windows FNT face: type 2, its metrics and payload as fontindex computes them
    let d = get("fon");
    let (status, faces) = check_response(&respond(&d)).unwrap();
    assert_eq!((status, faces.len()), (1, 1));
    let b = &fontindex::fon_faces(&d).unwrap()[0];
    let mut m = Vec::new();
    b.metrics.encode(&mut m);
    assert_eq!(
        faces[0],
        Rec {
            ty: 2,
            declared: 1,
            sfnt: 0,
            metrics: Some(m),
            payload: fontindex::bitmap_payload(b).unwrap()
        }
    );
    // a FreeType face: type 3 with its payload
    let d = get("ft");
    let (_, faces) = check_response(&respond(&d)).unwrap();
    let f = fontindex::ft_sfnt_face(&d, 0).unwrap();
    assert_eq!((faces[0].ty, faces[0].sfnt), (3, 0));
    assert_eq!(faces[0].payload, fontindex::ft_payload(&f));
    assert_eq!(faces[0].metrics.is_some(), f.metrics.is_some());
    // sfnt faces: type 1, no payload; every face of a collection, at its own directory
    let (_, faces) = check_response(&respond(&get("ttc"))).unwrap();
    assert_eq!(faces.len(), 3);
    assert!(
        faces
            .iter()
            .all(|f| f.ty == 1 && f.declared == 3 && f.sfnt == 24 && f.payload.is_empty())
    );
    let (_, faces) = check_response(&respond(&get("sfnt"))).unwrap();
    assert_eq!((faces[0].ty, faces[0].sfnt), (1, 0));
    assert!(faces[0].metrics.is_some());
    // an sbix face: type 1, the first strike's metrics
    let (_, faces) = check_response(&respond(&get("sbix"))).unwrap();
    assert!(faces[0].ty == 1 && faces[0].metrics.is_some());
}

#[test]
fn files_that_answer_in_process() {
    let dir = scratch("files");
    let write = |n: &str, d: &[u8]| {
        let p = dir.join(n);
        std::fs::write(&p, d).unwrap();
        p.to_str().unwrap().to_string()
    };
    let in_proc = |p: &str| assert_eq!(response_for(p), in_process(), "{p}");
    let good = fon(b"MS Sans Serif", 400, 0, 0);
    let fine = write("good.fon", &good);
    assert_eq!(check_response(&response_for(&fine)).unwrap().0, 1);
    in_proc(&write("empty.ttf", b""));
    in_proc(&write("truncated.fon", &good[..good.len() / 2]));
    in_proc(&write("garbage.ttf", b"wOFF this is not a font"));
    // 257 faces: more than the index lists
    let face = font(2048, &[(b"name", names())]);
    in_proc(&write("many.ttc", &collection(257, &face)));
    let (status, faces) =
        check_response(&response_for(&write("max.ttc", &collection(256, &face)))).unwrap();
    assert_eq!((status, faces.len()), (1, 256));
    // larger than 256 MiB (sparse)
    let big = write("big.ttf", &font(2048, &[]));
    std::fs::OpenOptions::new()
        .write(true)
        .open(&big)
        .unwrap()
        .set_len((256 << 20) + 1)
        .unwrap();
    in_proc(&big);
    // links, directories, FIFOs, missing files and odd paths
    std::os::unix::fs::symlink(&fine, dir.join("link.fon")).unwrap();
    in_proc(dir.join("link.fon").to_str().unwrap());
    std::os::unix::fs::symlink(&dir, dir.join("dirlink")).unwrap();
    in_proc(dir.join("dirlink/good.fon").to_str().unwrap());
    in_proc(dir.to_str().unwrap());
    let fifo = CString::new(dir.join("fifo").to_str().unwrap()).unwrap();
    // SAFETY: a NUL-terminated path in our scratch directory.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    in_proc(dir.join("fifo").to_str().unwrap());
    in_proc(dir.join("missing.ttf").to_str().unwrap());
    in_proc(&format!("{}/./good.fon", dir.display()));
    in_proc(&format!(
        "{}/../{}/good.fon",
        dir.display(),
        dir.file_name().unwrap().to_str().unwrap()
    ));
    in_proc(&format!("{}//good.fon", dir.display()));
    in_proc("/");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_slow_parse_is_answered_in_process() {
    let mut abandoned = Vec::new();
    // a worker that never answers stands for a parse past the deadline
    let (tx, rx) = mpsc::sync_channel::<()>(0);
    for _ in 0..MAX_ABANDONED {
        let tx = tx.clone();
        abandoned.push(std::thread::spawn(move || {
            let _ = tx.send(());
        }));
    }
    let t = std::time::Instant::now();
    assert_eq!(
        answer("/nonexistent".into(), &mut abandoned),
        (in_process(), false)
    );
    assert!(t.elapsed() < PARSE_DEADLINE);
    // the stand-ins finish: files are parsed again
    for _ in 0..MAX_ABANDONED {
        rx.recv().unwrap();
    }
    for h in abandoned.drain(..) {
        h.join().unwrap();
    }
    let dir = scratch("slow");
    let p = dir.join("a.fon");
    std::fs::write(&p, fon(b"A", 400, 0, 0)).unwrap();
    assert_eq!(
        check_response(&answer(p.to_str().unwrap().into(), &mut abandoned).0)
            .unwrap()
            .0,
        1
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn oversized_payloads_answer_in_process() {
    // FreeType names beyond 64 KiB: the face could not be answered, so the file is in-process
    let big = vec![b'x'; 40000];
    let mut name = vec![0, 0, 0, 2, 0, 30];
    for (id, off) in [(1u16, 0u16), (2, 40000)] {
        for v in [3u16, 1, 0x409, id, 40000, off] {
            name.extend_from_slice(&v.to_be_bytes());
        }
    }
    name.extend_from_slice(&big);
    name.extend_from_slice(&big);
    let d = font(2048, &[(b"name", name), (b"EBDT", vec![0; 4])]);
    assert_eq!(respond(&d), in_process());
}

/// Fonts to flip: the synthetic samples, and the engine's data fonts when present
/// (VMMATE_FONTMETRICS_CORPUS: directories separated by ':'; default the Linux distribution's
/// Wine data fonts).
fn corpus() -> Vec<(String, Vec<u8>)> {
    let mut out: Vec<(String, Vec<u8>)> = samples()
        .into_iter()
        .map(|(n, d)| (n.to_string(), d))
        .collect();
    let dirs = std::env::var("VMMATE_FONTMETRICS_CORPUS")
        .unwrap_or_else(|_| "/usr/share/wine/fonts".into());
    for dir in dirs.split(':').filter(|d| !d.is_empty()) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut files: Vec<_> = rd.flatten().map(|e| e.path()).collect();
        files.sort();
        for p in files {
            if let Ok(d) = std::fs::read(&p)
                && !d.is_empty()
                && d.len() <= 64 << 20
            {
                out.push((p.display().to_string(), d));
            }
        }
    }
    out
}

/// 10,000 random byte flips of each font of the corpus: never a panic, never a parse near the
/// deadline, always a well-formed response (section 8).
#[test]
fn random_flips_never_break_the_format() {
    let flips: usize = std::env::var("VMMATE_FONTMETRICS_FLIPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10_000);
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let corpus = corpus();
    let mut answered = [0usize; 2];
    let mut slowest = (Duration::ZERO, String::new());
    for (name, mut d) in corpus.clone() {
        check_response(&respond(&d)).unwrap_or_else(|e| panic!("{name}: {e}"));
        for _ in 0..flips {
            let (at, x) = ((next() % d.len() as u64) as usize, (next() % 255 + 1) as u8);
            d[at] ^= x;
            let t = std::time::Instant::now();
            let r = respond(&d);
            let took = t.elapsed();
            if took > slowest.0 {
                slowest = (took, format!("{name} byte {at}"));
            }
            let (status, _) =
                check_response(&r).unwrap_or_else(|e| panic!("{name} byte {at} ^ {x:#x}: {e}"));
            answered[status as usize] += 1;
            d[at] ^= x;
        }
    }
    eprintln!(
        "{} fonts x {flips} flips: {} in-process, {} with faces; slowest {:?} ({})",
        corpus.len(),
        answered[0],
        answered[1],
        slowest.0,
        slowest.1
    );
    assert!(slowest.0 < PARSE_DEADLINE, "{slowest:?}");
}

/// A face whose `cmap` has 65,535 Unicode records sharing one valid format 4 subtable of
/// 32,767 segments: about 2 * 10^9 validation steps (the superlinear path of `charmaps`).
fn cmap_bomb() -> Vec<u8> {
    let mut d = font(2048, &[(b"name", names())]);
    let n = 65535usize;
    let segs = 32767usize;
    let mut cmap = vec![0, 0];
    cmap.extend_from_slice(&(n as u16).to_be_bytes());
    let sub = (4 + n * 8) as u32;
    for _ in 0..n {
        cmap.extend_from_slice(&[0, 3, 0, 1]);
        cmap.extend_from_slice(&sub.to_be_bytes());
    }
    let mut table = vec![0u8; 16 + segs * 8];
    table[0..2].copy_from_slice(&4u16.to_be_bytes());
    table[6..8].copy_from_slice(&((segs * 2) as u16).to_be_bytes());
    cmap.extend_from_slice(&table);
    // point the font's cmap record (the fourth) at the new table
    let r = 12 + 3 * 16;
    assert_eq!(&d[r..r + 4], b"cmap");
    let at = d.len() as u32;
    d[r + 8..r + 12].copy_from_slice(&at.to_be_bytes());
    d[r + 12..r + 16].copy_from_slice(&(cmap.len() as u32).to_be_bytes());
    d.extend_from_slice(&cmap);
    d
}

/// A collection of 256 faces sharing one table directory of 65,535 records (the duplicate-tag
/// check of `Tables::new` and every table lookup run over all of them, for every face).
fn table_bomb() -> Vec<u8> {
    let mut extra: Vec<([u8; 4], Vec<u8>)> = Vec::new();
    for i in 0..(65535 - 9) {
        extra.push(([b'x', (i >> 8) as u8, i as u8, b'z'], vec![1]));
    }
    let extra: Vec<(&[u8; 4], Vec<u8>)> = extra.iter().map(|(t, b)| (t, b.clone())).collect();
    let mut all = vec![(b"name", names())];
    all.extend(extra);
    collection(256, &font(2048, &all))
}

/// Answers one generated file through `answer` and checks the deadline holds: the answer comes
/// within the deadline, and a parse that missed it stops soon after (no thread left running).
fn within_deadline(name: &str, d: &[u8]) -> bool {
    let dir = scratch(name);
    let p = dir.join("bomb.ttf");
    std::fs::write(&p, d).unwrap();
    let mut abandoned = Vec::new();
    let t = std::time::Instant::now();
    let (r, in_time) = answer(p.to_str().unwrap().into(), &mut abandoned);
    let took = t.elapsed();
    check_response(&r).unwrap();
    assert!(
        took < PARSE_DEADLINE + Duration::from_millis(200),
        "{name}: {took:?}"
    );
    let stop = std::time::Instant::now();
    for h in abandoned.drain(..) {
        while !h.is_finished() {
            assert!(
                stop.elapsed() < Duration::from_millis(500),
                "{name}: parse still running"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        h.join().unwrap();
    }
    eprintln!(
        "{name}: answered in {took:?}, in time {in_time}, stopped {:?} later",
        stop.elapsed()
    );
    let _ = std::fs::remove_dir_all(&dir);
    in_time
}

#[test]
fn superlinear_fonts_stop_at_the_deadline() {
    within_deadline("cmap", &cmap_bomb());
    within_deadline("tables", &table_bomb());
}

#[test]
fn a_batch_with_a_late_file_exits_5() {
    let dir = scratch("late");
    let (bomb, good) = (dir.join("bomb.ttf"), dir.join("good.fon"));
    std::fs::write(&bomb, cmap_bomb()).unwrap();
    std::fs::write(&good, fon(b"A", 400, 0, 0)).unwrap();
    let request = |p: &std::path::Path| {
        let p = p.to_str().unwrap().as_bytes();
        [&(p.len() as u32).to_le_bytes()[..], p].concat()
    };
    let mut alone = Vec::new();
    assert_eq!(batch(&mut &request(&good)[..], &mut alone), 0);
    assert_eq!(check_response(&alone).unwrap().0, 1);
    // the cmap bomb takes far longer than the deadline in a test build: the batch still answers
    // the file after it, then exits 5. The bomb's own answer depends on timing (contract section
    // 2): in-process, or its one face without metrics, whichever the deadline gives first.
    let input = [request(&bomb), request(&good)].concat();
    let mut out = Vec::new();
    assert_eq!(batch(&mut &input[..], &mut out), EXIT_DEADLINE);
    let (late, rest) = out.split_at(out.len() - alone.len());
    assert_eq!(rest, alone.as_slice());
    let without_metrics = Rec {
        ty: 1,
        declared: 1,
        sfnt: 0,
        metrics: None,
        payload: Vec::new(),
    };
    assert!(
        late == in_process().as_slice() || check_response(late) == Ok((1, vec![without_metrics])),
        "{late:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A font file truncated while the helper has it mapped kills the helper with SIGBUS (no
/// handler: the index side sees a helper killed by a signal, IDX-6). Runs in a child process.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "macOS keeps a read-only private mapping's contents when the file is truncated: no SIGBUS"
)]
fn a_file_truncated_while_mapped_kills_with_sigbus() {
    use std::os::unix::process::ExitStatusExt;
    const CHILD: &str = "VMMATE_FONTMETRICS_SIGBUS_CHILD";
    if let Ok(path) = std::env::var(CHILD) {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let len = file.metadata().unwrap().len() as usize;
        let map = hostfaces::Mapped::new(&file, len).unwrap();
        file.set_len(0).unwrap();
        let _ = std::hint::black_box(fontindex::parse_bytes(map.bytes()));
        std::process::exit(0);
    }
    let dir = scratch("sigbus");
    let p = dir.join("cut.ttc");
    std::fs::write(&p, collection(256, &font(2048, &[(b"name", names())]))).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "tests::a_file_truncated_while_mapped_kills_with_sigbus",
            "--exact",
            "--test-threads=1",
        ])
        .env(CHILD, &p)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.signal(), Some(libc::SIGBUS), "{status:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bitmap_payloads_stop_at_the_limit() {
    let mut b = fontindex::fon_faces(&fon(b"A", 400, 0, 0))
        .unwrap()
        .remove(0);
    // 68 fixed bytes + 2 * (2 * family + 2 * style + 4 units): with "Regular", 104 + 4 * family
    b.family = "F".repeat(16358);
    assert_eq!(fontindex::bitmap_payload(&b).unwrap().len(), PAYLOAD_LIMIT);
    b.family.push('F');
    assert!(fontindex::bitmap_payload(&b).is_none());
}

/// A parse that reaches its deadline counts as late even when its (fallback) answer arrives
/// before the main thread's wait ends.
#[test]
fn a_parse_at_its_deadline_is_late() {
    let dir = scratch("n2");
    let p = dir.join("bomb.ttf");
    std::fs::write(&p, cmap_bomb()).unwrap();
    let path = p.to_str().unwrap().to_string();
    // the worker's own view: a parse that ran into its deadline reports it
    let late = std::thread::spawn(move || {
        fontindex::set_deadline(std::time::Instant::now());
        let r = response_for(&path);
        (r, !fontindex::expired())
    })
    .join()
    .unwrap();
    assert_eq!(late, (in_process(), false));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A parse thread that cannot be started answers in-process and counts as late.
#[test]
fn a_parse_thread_that_cannot_start_is_late() {
    let dir = scratch("n3");
    let p = dir.join("a.fon");
    std::fs::write(&p, fon(b"A", 400, 0, 0)).unwrap();
    let mut abandoned = Vec::new();
    let impossible = std::thread::Builder::new().stack_size(1 << 60);
    let (r, in_time) = answer_with(p.to_str().unwrap().into(), &mut abandoned, impossible);
    assert_eq!((r, in_time), (in_process(), false));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A face name without a NUL in the 64 KiB after its offset leaves the file to win32u, also when
/// the name ends with the font's frame (the old code and FreeType took the frame's end as its end).
/// A deliberate difference for malformed files only: the Windows FNT format's dfFace is a
/// NUL-terminated string, and no font of the 558-file corpus (Wine's data fonts, the host fonts)
/// has such a name (its answers are unchanged).
#[test]
fn a_fnt_name_without_nul_is_left_to_win32u() {
    let good = fon(b"Small Fonts", 400, 0, 0);
    assert!(fontindex::fon_faces(&good).is_some());
    let unterminated = good[..good.len() - 1].to_vec();
    // the header's file size still covers the NUL byte: shorten it too, so the name ends the frame
    let mut cut = unterminated.clone();
    let at = 256 + 2;
    let size = u32::from_le_bytes(cut[at..at + 4].try_into().unwrap()) - 1;
    cut[at..at + 4].copy_from_slice(&size.to_le_bytes());
    assert!(fontindex::fon_faces(&cut).is_none());
}
