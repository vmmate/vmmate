// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-cabinet/LICENSE)
//! Host-level tests of the FDI engine: notification order, error and ERF codes, GetLastError,
//! skips, folder resets, and identical output with and without workers.

use crate::cab::checksum;
use crate::fdi::*;
use std::collections::HashMap;
use std::ffi::c_void;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Ev {
    Alloc(u32),
    Free,
    Open(String),
    Close(isize),
    Notify(i32, String, i32),
    Error(i32, u32),
    LastError(u32),
}

struct Mock {
    cabs: HashMap<String, Vec<u8>>,
    pos: usize,
    data: Vec<u8>,
    next_hf: isize,
    out: HashMap<String, Vec<u8>>,
    hf_name: HashMap<isize, String>,
    ev: Vec<Ev>,
    /// COPY_FILE answers by file name: 0 skips, -1 aborts; others open.
    answer: HashMap<String, isize>,
    fail_alloc: bool,
    allocs: Vec<Box<[u8]>>,
    writes: usize,
    /// The write call (1-based) that writes one byte less than it is given.
    short_write: usize,
}

impl Mock {
    fn new(name: &str, cab: Vec<u8>) -> Self {
        let mut cabs = HashMap::new();
        cabs.insert(name.to_string(), cab);
        Mock {
            cabs,
            pos: 0,
            data: Vec::new(),
            next_hf: 100,
            out: HashMap::new(),
            hf_name: HashMap::new(),
            ev: Vec::new(),
            answer: HashMap::new(),
            fail_alloc: false,
            allocs: Vec::new(),
            writes: 0,
            short_write: 0,
        }
    }
}

fn cstr(p: *mut u8) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut v = Vec::new();
    let mut i = 0;
    loop {
        // SAFETY: the engine passes NUL-terminated strings that outlive the callback.
        let c = unsafe { *p.add(i) };
        if c == 0 {
            break;
        }
        v.push(c);
        i += 1;
    }
    String::from_utf8_lossy(&v).into_owned()
}

impl Host for Mock {
    fn alloc(&mut self, cb: u32) -> *mut c_void {
        self.ev.push(Ev::Alloc(cb));
        if self.fail_alloc {
            return std::ptr::null_mut();
        }
        let mut b = vec![0u8; cb as usize].into_boxed_slice();
        let p = b.as_mut_ptr().cast();
        self.allocs.push(b);
        p
    }
    fn free(&mut self, _p: *mut c_void) {
        self.ev.push(Ev::Free);
    }
    fn open(&mut self, name: &mut [u8], _oflag: i32, _pmode: i32) -> isize {
        let n = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        let s = String::from_utf8_lossy(&name[..n]).into_owned();
        self.ev.push(Ev::Open(s.clone()));
        match self.cabs.get(&s) {
            Some(d) => {
                self.data = d.clone();
                self.pos = 0;
                1
            }
            None => -1,
        }
    }
    fn read(&mut self, _hf: isize, buf: &mut [u8]) -> u32 {
        let k = buf.len().min(self.data.len().saturating_sub(self.pos));
        buf[..k].copy_from_slice(&self.data[self.pos..self.pos + k]);
        self.pos += k;
        k as u32
    }
    fn write(&mut self, hf: isize, buf: &[u8]) -> u32 {
        self.writes += 1;
        let k = buf.len() - usize::from(self.writes == self.short_write);
        let name = self.hf_name[&hf].clone();
        self.out
            .entry(name)
            .or_default()
            .extend_from_slice(&buf[..k]);
        k as u32
    }
    fn close(&mut self, hf: isize) -> i32 {
        self.ev.push(Ev::Close(hf));
        0
    }
    fn seek(&mut self, _hf: isize, dist: i32, kind: i32) -> i32 {
        let p = match kind {
            SEEK_SET => dist as i64,
            SEEK_CUR => self.pos as i64 + i64::from(dist),
            _ => self.data.len() as i64 + i64::from(dist),
        };
        if p < 0 {
            return -1;
        }
        self.pos = p as usize;
        p as i32
    }
    fn notify(&mut self, kind: i32, n: &mut Notification) -> isize {
        let name = cstr(n.psz1);
        self.ev.push(Ev::Notify(kind, name.clone(), n.cb));
        match kind {
            FDINT_COPY_FILE => {
                let a = self.answer.get(&name).copied().unwrap_or(1);
                if a != 1 {
                    return a;
                }
                let hf = self.next_hf;
                self.next_hf += 1;
                self.hf_name.insert(hf, name.clone());
                self.out.insert(name, Vec::new());
                hf
            }
            FDINT_CLOSE_FILE_INFO => {
                self.ev.push(Ev::Close(n.hf));
                1
            }
            _ => 0,
        }
    }
    fn set_error(&mut self, oper: i32, err: u32) {
        self.ev.push(Ev::Error(oper, err));
    }
    fn set_last_error(&mut self, err: u32) {
        self.ev.push(Ev::LastError(err));
    }
}

struct F {
    name: &'static str,
    folder: u16,
    offset: u32,
    len: u32,
}

/// Builds a single cabinet. folders: (compression type, the folder's uncompressed stream split
/// into frames). Type 0 is stored, 1 is MSZIP with stored deflate blocks.
fn build(folders: &[(u16, Vec<Vec<u8>>)], files: &[F], flags: u16) -> Vec<u8> {
    let mut hdr = Vec::new();
    let mut names = Vec::new();
    for f in files {
        let mut e = Vec::new();
        e.extend_from_slice(&f.len.to_le_bytes());
        e.extend_from_slice(&f.offset.to_le_bytes());
        e.extend_from_slice(&f.folder.to_le_bytes());
        e.extend_from_slice(&0x5a21u16.to_le_bytes());
        e.extend_from_slice(&0x1234u16.to_le_bytes());
        e.extend_from_slice(&0x20u16.to_le_bytes());
        e.extend_from_slice(f.name.as_bytes());
        e.push(0);
        names.push(e);
    }
    let mut extra = Vec::new();
    if flags & 1 != 0 {
        extra.extend_from_slice(b"prev.cab\0disk1\0");
    }
    if flags & 2 != 0 {
        extra.extend_from_slice(b"next.cab\0disk2\0");
    }
    let files_len: usize = names.iter().map(Vec::len).sum();
    let head_len = 36 + extra.len() + 8 * folders.len() + files_len;
    let mut data = Vec::new();
    let mut folder_recs = Vec::new();
    for (comp, frames) in folders {
        folder_recs.push(((head_len + data.len()) as u32, frames.len() as u16, *comp));
        for fr in frames {
            let payload = if *comp == 1 {
                let mut p = b"CK".to_vec();
                p.push(1);
                p.extend_from_slice(&(fr.len() as u16).to_le_bytes());
                p.extend_from_slice(&(!(fr.len() as u16)).to_le_bytes());
                p.extend_from_slice(fr);
                p
            } else {
                fr.clone()
            };
            let mut sizes = Vec::new();
            sizes.extend_from_slice(&(payload.len() as u16).to_le_bytes());
            sizes.extend_from_slice(&(fr.len() as u16).to_le_bytes());
            let csum = checksum(&sizes, checksum(&payload, 0));
            data.extend_from_slice(&csum.to_le_bytes());
            data.extend_from_slice(&sizes);
            data.extend_from_slice(&payload);
        }
    }
    let total = head_len + data.len();
    hdr.extend_from_slice(b"MSCF");
    hdr.extend_from_slice(&0u32.to_le_bytes());
    hdr.extend_from_slice(&(total as u32).to_le_bytes());
    hdr.extend_from_slice(&0u32.to_le_bytes());
    hdr.extend_from_slice(&((36 + extra.len() + 8 * folders.len()) as u32).to_le_bytes());
    hdr.extend_from_slice(&0u32.to_le_bytes());
    hdr.push(3);
    hdr.push(1);
    hdr.extend_from_slice(&(folders.len() as u16).to_le_bytes());
    hdr.extend_from_slice(&(files.len() as u16).to_le_bytes());
    hdr.extend_from_slice(&flags.to_le_bytes());
    hdr.extend_from_slice(&0x0777u16.to_le_bytes());
    hdr.extend_from_slice(&0u16.to_le_bytes());
    hdr.extend_from_slice(&extra);
    for (off, n, comp) in folder_recs {
        hdr.extend_from_slice(&off.to_le_bytes());
        hdr.extend_from_slice(&n.to_le_bytes());
        hdr.extend_from_slice(&comp.to_le_bytes());
    }
    for n in names {
        hdr.extend_from_slice(&n);
    }
    hdr.extend_from_slice(&data);
    hdr
}

fn stream(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

fn frames(s: &[u8]) -> Vec<Vec<u8>> {
    s.chunks(32768).map(<[u8]>::to_vec).collect()
}

fn cfg(threads: usize) -> Config {
    Config {
        threads,
        write_max: 32768,
        read_chunk: 4096,
        job_out_cap: 65536,
        job_in_cap: 65536,
        inline_below: 0,
    }
}

fn run(m: &mut Mock, threads: usize) -> CopyResult {
    copy(
        m,
        Some(b"t.cab"),
        Some(b""),
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        cfg(threads),
    )
}

fn two_folders() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let s0 = stream(1, 100_000);
    let s1 = stream(7, 70_000);
    let cab = build(
        &[(0, frames(&s0)), (1, frames(&s1))],
        &[
            F {
                name: "a",
                folder: 0,
                offset: 0,
                len: 40_000,
            },
            F {
                name: "b",
                folder: 0,
                offset: 40_000,
                len: 60_000,
            },
            F {
                name: "c",
                folder: 1,
                offset: 10,
                len: 69_990,
            },
            F {
                name: "d",
                folder: 0,
                offset: 5,
                len: 20,
            },
        ],
        0,
    );
    (cab, s0, s1)
}

#[test]
fn notification_order_and_bytes() {
    let (cab, s0, s1) = two_folders();
    let mut base: Option<Vec<Ev>> = None;
    for threads in [0, 1, 3] {
        let mut m = Mock::new("t.cab", cab.clone());
        assert!(matches!(run(&mut m, threads), CopyResult::Done(true)));
        assert_eq!(m.out["a"], s0[..40_000]);
        assert_eq!(m.out["b"], s0[40_000..]);
        assert_eq!(m.out["c"], s1[10..]);
        assert_eq!(m.out["d"], s0[5..25]);
        let n: Vec<_> =
            m.ev.iter()
                .filter(|e| matches!(e, Ev::Notify(..)))
                .cloned()
                .collect();
        assert_eq!(n[0], Ev::Notify(FDINT_CABINET_INFO, String::new(), 0));
        assert_eq!(n[1], Ev::Notify(FDINT_COPY_FILE, "a".into(), 40_000));
        assert_eq!(n[2], Ev::Notify(FDINT_CLOSE_FILE_INFO, "a".into(), 0));
        assert_eq!(n.len(), 9);
        assert_eq!(m.ev[0], Ev::Alloc(0x9a00));
        assert_eq!(m.ev.last(), Some(&Ev::Free));
        assert!(
            !m.ev
                .iter()
                .any(|e| matches!(e, Ev::Error(..) | Ev::LastError(_)))
        );
        match &base {
            None => base = Some(m.ev.clone()),
            Some(b) => assert_eq!(b, &m.ev, "threads {threads}"),
        }
    }
}

#[test]
fn writes_split_at_frame_multiples() {
    let (cab, _, _) = two_folders();
    let mut m = Mock::new("t.cab", cab);
    assert!(matches!(run(&mut m, 0), CopyResult::Done(true)));
    // a: 0..40000 -> 2 writes; b: 40000..100000 -> 3; c: 10..70000 -> 3; d: 1
    assert_eq!(m.writes, 9);
}

#[test]
fn short_write_fails_the_copy() {
    let (cab, _, _) = two_folders();
    for threads in [0, 2] {
        let mut m = Mock::new("t.cab", cab.clone());
        // the 4th write is b's second piece
        m.short_write = 4;
        assert!(matches!(run(&mut m, threads), CopyResult::Done(false)));
        // b is closed through CLOSE_FILE_INFO, then the error; then the cabinet closes
        let tail = &m.ev[m.ev.len() - 5..];
        assert_eq!(tail[0], Ev::Notify(FDINT_CLOSE_FILE_INFO, "b".into(), 0));
        assert_eq!(tail[1], Ev::Close(101));
        assert_eq!(tail[2], Ev::Error(FDIERROR_TARGET_FILE, 0));
        assert_eq!(&tail[3..], &[Ev::Close(1), Ev::Free]);
        assert_eq!(m.writes, 4);
        assert!(
            !m.ev
                .iter()
                .any(|e| matches!(e, Ev::Notify(FDINT_COPY_FILE, n, _) if n == "c"))
        );
    }
}

#[test]
fn skipped_files_and_resets() {
    let (cab, s0, _) = two_folders();
    for threads in [0, 2] {
        let mut m = Mock::new("t.cab", cab.clone());
        m.answer.insert("a".into(), 0);
        m.answer.insert("c".into(), 0);
        assert!(matches!(run(&mut m, threads), CopyResult::Done(true)));
        assert!(!m.out.contains_key("a"));
        assert_eq!(m.out["b"], s0[40_000..]);
        assert_eq!(m.out["d"], s0[5..25]);
    }
}

#[test]
fn user_abort_at_copy_file() {
    let (cab, _, _) = two_folders();
    let mut m = Mock::new("t.cab", cab);
    m.answer.insert("b".into(), -1);
    assert!(matches!(run(&mut m, 2), CopyResult::Done(false)));
    assert!(m.ev.contains(&Ev::Error(FDIERROR_USER_ABORT, 0)));
    assert_eq!(m.out["a"].len(), 40_000);
    assert_eq!(m.ev.last(), Some(&Ev::Free));
}

#[test]
fn corrupt_block_closes_then_errors() {
    let (mut cab, s0, _) = two_folders();
    let first = u32::from_le_bytes(cab[36..40].try_into().unwrap()) as usize;
    // second CFDATA of folder 0: flip a data byte (checksum mismatch)
    let second = first + 8 + 32768;
    cab[second + 8 + 100] ^= 0xff;
    for threads in [0, 2] {
        let mut m = Mock::new("t.cab", cab.clone());
        assert!(matches!(run(&mut m, threads), CopyResult::Done(false)));
        assert_eq!(m.out["a"], s0[..32768], "threads {threads}");
        let i =
            m.ev.iter()
                .position(|e| *e == Ev::Notify(FDINT_CLOSE_FILE_INFO, "a".into(), 0))
                .unwrap();
        assert_eq!(m.ev[i + 2], Ev::Error(FDIERROR_CORRUPT_CABINET, 0));
        assert!(!m.out.contains_key("b"));
    }
}

#[test]
fn not_a_cabinet_and_missing() {
    let mut m = Mock::new(
        "t.cab",
        b"MSCX and more bytes than a header needs, really...".to_vec(),
    );
    assert!(matches!(run(&mut m, 0), CopyResult::Done(false)));
    assert!(m.ev.contains(&Ev::Error(FDIERROR_NOT_A_CABINET, 0)));
    let mut m = Mock::new("other.cab", Vec::new());
    assert!(matches!(run(&mut m, 0), CopyResult::Done(false)));
    let tail: Vec<_> =
        m.ev.iter()
            .skip_while(|e| !matches!(e, Ev::Error(..)))
            .cloned()
            .collect();
    assert_eq!(
        tail,
        vec![
            Ev::Error(FDIERROR_CABINET_NOT_FOUND, 0),
            Ev::LastError(ERROR_FILE_NOT_FOUND),
            Ev::Free
        ]
    );
}

#[test]
fn path_too_long() {
    let (cab, _, _) = two_folders();
    let mut m = Mock::new("t.cab", cab);
    let long = vec![b'x'; 300];
    let r = copy(
        &mut m,
        Some(b"t.cab"),
        Some(&long),
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        cfg(0),
    );
    assert!(matches!(r, CopyResult::Done(false)));
    assert!(m.ev.contains(&Ev::Error(FDIERROR_CABINET_NOT_FOUND, ERROR_FILE_NOT_FOUND)));
    assert!(!m.ev.iter().any(|e| matches!(e, Ev::Open(_))));
}

#[test]
fn alloc_failure() {
    let (cab, _, _) = two_folders();
    let mut m = Mock::new("t.cab", cab);
    m.fail_alloc = true;
    assert!(matches!(run(&mut m, 0), CopyResult::Done(false)));
    assert_eq!(
        m.ev,
        vec![Ev::Alloc(0x9a00), Ev::LastError(ERROR_NOT_ENOUGH_MEMORY)]
    );
}

#[test]
fn cabinet_sets_fall_back() {
    for flags in [1, 2, 3] {
        let s0 = stream(3, 1000);
        let cab = build(
            &[(0, frames(&s0))],
            &[F {
                name: "a",
                folder: 0,
                offset: 0,
                len: 1000,
            }],
            flags,
        );
        let mut m = Mock::new("t.cab", cab);
        assert!(matches!(run(&mut m, 0), CopyResult::Fallback));
        assert!(
            !m.ev
                .iter()
                .any(|e| matches!(e, Ev::Notify(..) | Ev::Error(..)))
        );
        assert!(m.ev.contains(&Ev::Close(1)));
    }
}

#[test]
fn is_cabinet_info() {
    let (cab, _, _) = two_folders();
    let mut m = Mock::new("t.cab", cab.clone());
    m.data = cab.clone();
    let mut info = CabinetInfo::default();
    assert!(is_cabinet(&mut m, 1, &mut info));
    assert_eq!(
        info,
        CabinetInfo {
            cb_cabinet: cab.len() as i32,
            c_folders: 2,
            c_files: 4,
            set_id: 0x0777,
            i_cabinet: 0,
            f_reserve: 0,
            hasprev: 0,
            hasnext: 0
        }
    );
    m.data = b"nope".to_vec();
    m.pos = 0;
    assert!(!is_cabinet(&mut m, 1, &mut info));
    assert!(m.ev.is_empty());
}

#[test]
fn unknown_compression_is_corrupt() {
    let s0 = stream(3, 1000);
    let cab = build(
        &[(5, frames(&s0))],
        &[F {
            name: "a",
            folder: 0,
            offset: 0,
            len: 1000,
        }],
        0,
    );
    let mut m = Mock::new("t.cab", cab);
    assert!(matches!(run(&mut m, 0), CopyResult::Done(false)));
    assert!(m.ev.contains(&Ev::Error(FDIERROR_CORRUPT_CABINET, 0)));
    assert!(m.ev.contains(&Ev::Close(100)));
}

#[test]
fn truncated_cabinet_is_corrupt() {
    let (cab, _, _) = two_folders();
    for threads in [0, 2] {
        let mut m = Mock::new("t.cab", cab[..cab.len() - 5000].to_vec());
        assert!(matches!(run(&mut m, threads), CopyResult::Done(false)));
        assert!(m.ev.contains(&Ev::Error(FDIERROR_CORRUPT_CABINET, 0)));
    }
}

#[test]
fn skipped_folders_release_their_jobs() {
    // 12 folders, the app skips every other one: each skipped job must end (its worker freed)
    // when the plan passes it, or the pool runs dry and later folders decode only inline
    let streams: Vec<Vec<u8>> = (0..12).map(|i| stream(i as u8, 70_000)).collect();
    let folders: Vec<(u16, Vec<Vec<u8>>)> = streams.iter().map(|s| (0, frames(s))).collect();
    let names: Vec<String> = (0..12).map(|i| format!("f{i}")).collect();
    let files: Vec<F> = (0..12)
        .map(|i| F {
            name: Box::leak(names[i].clone().into_boxed_str()),
            folder: i as u16,
            offset: 0,
            len: 70_000,
        })
        .collect();
    let cab = build(&folders, &files, 0);
    for threads in [1, 2] {
        let mut m = Mock::new("t.cab", cab.clone());
        for i in (0..12).step_by(2) {
            m.answer.insert(format!("f{i}"), 0);
        }
        assert!(matches!(run(&mut m, threads), CopyResult::Done(true)));
        for i in (1..12).step_by(2) {
            assert_eq!(
                m.out[&format!("f{i}")],
                streams[i],
                "threads {threads} f{i}"
            );
        }
        assert_eq!(m.out.len(), 6);
    }
}

#[test]
fn cabinet_is_on_unless_exactly_0() {
    assert!(crate::face::switch_on(None), "on since the all-on build");
    assert!(crate::face::switch_on(Some("1")));
    assert!(!crate::face::switch_on(Some("0")), "the kill switch");
}
