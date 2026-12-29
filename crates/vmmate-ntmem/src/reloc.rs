// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! Shared, pre-relocated pages of PE images (patch 0044).
//!
//! The wineserver gives every dynamic-base DLL one address per session (`get_image_map_address`),
//! the same in every process, and ntdll then relocates the image to it in every process that
//! maps it: Firefox's xul.dll is 446k relocations over 2,072 pages (8 MiB) in each of its
//! processes, each page copied on write, its CPU spent again every time. On Windows the
//! relocated pages are shared. Here the first process that relocates an image to a given
//! address writes the pages the relocations touched, as they are after Wine's own relocation,
//! to a *relocated layout* (`<cache>/<source identity>.rel`, sparse, the page at its RVA);
//! later processes map those pages `MAP_PRIVATE` over the freshly mapped sections and skip the
//! relocation loop: clean, file-backed pages shared by every process, copied only where a
//! process writes (import tables, data), as on Windows.
//!
//! Which pages: exactly the ones Wine's loop (`map_image_into_view`, `process_relocation_block`)
//! writes, found by walking the relocation directory the same way. Anything that loop would do
//! that is not mirrored here makes the image keep Wine's path: an unknown or ARM relocation
//! type (Wine stops at it), a block shorter than its header or running past the directory, a
//! write past the image, into its headers, into a shared section or into the relocation
//! directory itself. Runs of touched pages separated by a few untouched ones are merged (those
//! pages are written as they are) so a view needs at most [`MAX_RUNS`] `mmap`s.
//!
//! Identity: the source's device, inode, size and modification time and the relocation delta
//! (in the metadata page at offset 0, checked on every open; the file name has only the source,
//! so a new delta replaces the old layout instead of accumulating). Same trust model, creation
//! (unique temporary + fsync + rename) and no-`std` rules as [`crate::image`].

use crate::image::{CPath, Fd, PAGE, SEQ, errno, fstat, is_reg, pread_all, pwrite_all};
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

/// Images with fewer relocated pages than this keep Wine's path (Wine's own DLLs: 1-31).
pub const MIN_PAGES: u64 = 16;
/// Runs (mmaps per view) a layout may have; fits the metadata page.
pub const MAX_RUNS: usize = 240;
const MAGIC: &[u8; 8] = b"VMMREL01";
const META_FIXED: usize = 8 + 8 * 8;
/// Largest view handled (the page bitmap is mapped per call).
const MAX_TOTAL: u64 = 1 << 34;

static HITS: AtomicU64 = AtomicU64::new(0);
static SAVES: AtomicU64 = AtomicU64::new(0);

/// A byte range `[start, end)` of the view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub start: u64,
    pub end: u64,
}

fn overlaps(r: &[Range], start: u64, end: u64) -> bool {
    r.iter().any(|f| start < f.end && f.start < end)
}

/// One page bit per 4 KiB of the view, in a private anonymous mapping.
struct Bitmap {
    p: *mut u8,
    len: usize,
}

impl Bitmap {
    fn new(total: u64) -> Option<Bitmap> {
        let len = (total.div_ceil(PAGE).div_ceil(8) as usize).max(1);
        // SAFETY: a fresh anonymous mapping, unmapped on drop.
        let p = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        (p != libc::MAP_FAILED).then_some(Bitmap { p: p.cast(), len })
    }
    fn bits(&mut self) -> &mut [u8] {
        // SAFETY: len bytes, ours.
        unsafe { core::slice::from_raw_parts_mut(self.p, self.len) }
    }
}

impl Drop for Bitmap {
    fn drop(&mut self) {
        // SAFETY: our mapping.
        unsafe { libc::munmap(self.p.cast(), self.len) };
    }
}

fn get(bits: &[u8], page: u64) -> bool {
    bits[(page / 8) as usize] & (1 << (page % 8)) != 0
}

fn rd16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn rd32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// Mark the pages Wine's relocation loop writes for the directory `dir` (its bytes, at
/// `dir_rva`) in a view of `total` bytes; the number of pages, or `None` if the loop would do
/// something not mirrored here (see the module docs). `forbid`: ranges no relocation may write.
pub fn plan(
    dir: &[u8],
    dir_rva: u64,
    total: u64,
    forbid: &[Range],
    bits: &mut [u8],
) -> Option<u64> {
    let dir_end = dir_rva.checked_add(dir.len() as u64)?;
    let mut off = 0usize;
    let mut pages = 0u64;
    // Wine: while (rel < end - 1 && rel->SizeOfBlock && rel->VirtualAddress < total_size)
    while off + 8 < dir.len() {
        let va = rd32(dir, off) as u64;
        let size = rd32(dir, off + 4) as usize;
        if size == 0 || va >= total {
            break;
        }
        // Wine would count (SizeOfBlock - 8) / 2 entries with no bound: refuse what it would
        // read past the directory.
        if size < 8 || off + size > dir.len() {
            return None;
        }
        let count = (size - 8) / 2;
        for k in 0..count {
            let e = rd16(dir, off + 8 + 2 * k);
            let len = match e >> 12 {
                0 => continue,    // IMAGE_REL_BASED_ABSOLUTE
                1 | 2 => 2,       // HIGH, LOW
                3 => 4,           // HIGHLOW
                10 => 8,          // DIR64
                _ => return None, // THUMB_MOV32 and unknown types: Wine's path
            };
            let start = va + (e & 0xfff) as u64;
            let end = start + len;
            if end > total || overlaps(forbid, start, end) || (start < dir_end && dir_rva < end) {
                return None;
            }
            for p in start / PAGE..=(end - 1) / PAGE {
                let b = &mut bits[(p / 8) as usize];
                if *b & (1 << (p % 8)) == 0 {
                    *b |= 1 << (p % 8);
                    pages += 1;
                }
            }
        }
        off += 8 + count * 2;
    }
    Some(pages)
}

/// Runs of marked pages, merging gaps of at most `gap` unmarked pages that touch no forbidden
/// range; `None` if more than `out.len()` runs remain.
pub fn runs(
    bits: &[u8],
    total: u64,
    forbid: &[Range],
    gap: u64,
    out: &mut [Range],
) -> Option<usize> {
    let npages = total.div_ceil(PAGE);
    let mut n = 0usize;
    let mut p = 0u64;
    while p < npages {
        if !get(bits, p) {
            p += 1;
            continue;
        }
        let start = p;
        let mut end = p + 1; // exclusive, in pages
        let mut q = end;
        while q < npages {
            if get(bits, q) {
                end = q + 1;
                q += 1;
                continue;
            }
            // look ahead for the next marked page within `gap`
            let mut r = q;
            while r < npages && r - q < gap && !get(bits, r) {
                r += 1;
            }
            if r < npages && get(bits, r) && !overlaps(forbid, q * PAGE, r * PAGE) {
                q = r;
                continue;
            }
            break;
        }
        if n == out.len() {
            return None;
        }
        out[n] = Range {
            start: start * PAGE,
            end: (end * PAGE).min(total.next_multiple_of(PAGE)),
        };
        n += 1;
        p = end;
    }
    Some(n)
}

/// Source identity and the metadata page.
struct Meta {
    buf: [u8; PAGE as usize],
    len: usize,
}

impl Meta {
    fn new(st: &libc::stat, delta: i64, total: u64, runs: &[Range]) -> Meta {
        let mut m = Meta {
            buf: [0; PAGE as usize],
            len: 0,
        };
        m.put(MAGIC);
        for v in [
            st.st_dev as u64,
            st.st_ino,
            st.st_size as u64,
            st.st_mtime as u64,
            st.st_mtime_nsec as u64,
            delta as u64,
            total,
            runs.len() as u64,
        ] {
            m.put(&v.to_le_bytes());
        }
        for r in runs {
            m.put(&r.start.to_le_bytes());
            m.put(&(r.end - r.start).to_le_bytes());
        }
        m
    }
    fn put(&mut self, b: &[u8]) {
        self.buf[self.len..self.len + b.len()].copy_from_slice(b);
        self.len += b.len();
    }
}

fn path_for(dir: &[u8], st: &libc::stat) -> Option<CPath> {
    let mut path = CPath::new(dir)?;
    path.push(b"/")?;
    for (i, v) in [
        st.st_dev as u64,
        st.st_ino,
        st.st_size as u64,
        st.st_mtime as u64,
        st.st_mtime_nsec as u64,
    ]
    .into_iter()
    .enumerate()
    {
        if i > 0 {
            path.push(b"-")?;
        }
        path.hex(v)?;
    }
    path.push(b".rel")?;
    Some(path)
}

fn u64_at(b: &[u8], o: usize) -> u64 {
    let mut v = [0u8; 8];
    v.copy_from_slice(&b[o..o + 8]);
    u64::from_le_bytes(v)
}

/// The relocated layout of the image open as `src_fd` for `delta`, if a valid one exists: its
/// fd and the runs (written to `out`) to map over a view of `total` bytes.
pub fn open(
    src_fd: i32,
    dir: &[u8],
    delta: i64,
    total: u64,
    forbid: &[Range],
    out: &mut [Range],
) -> Option<(i32, usize)> {
    let st = fstat(src_fd)?;
    if !is_reg(&st) || total == 0 || total > MAX_TOTAL {
        return None;
    }
    let path = path_for(dir, &st)?;
    // SAFETY: NUL-terminated path.
    let fd = unsafe {
        libc::open(
            path.c(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    let fd = Fd(fd);
    let lst = fstat(fd.0)?;
    let mut page = [0u8; PAGE as usize];
    if !is_reg(&lst) || !pread_all(fd.0, &mut page, 0) {
        return None;
    }
    let want = Meta::new(&st, delta, total, &[]);
    let fixed = META_FIXED - 8; // everything but the run count
    if page[..fixed] != want.buf[..fixed] {
        return None;
    }
    let n = u64_at(&page, fixed) as usize;
    if n == 0 || n > MAX_RUNS || n > out.len() {
        return None;
    }
    let mut prev = PAGE; // nothing in the metadata page
    for (i, slot) in out.iter_mut().enumerate().take(n) {
        let start = u64_at(&page, META_FIXED + 16 * i);
        let len = u64_at(&page, META_FIXED + 16 * i + 8);
        let end = start.checked_add(len)?;
        if !start.is_multiple_of(PAGE)
            || len == 0
            || !len.is_multiple_of(PAGE)
            || start < prev
            || end > total.next_multiple_of(PAGE)
            || end > lst.st_size as u64
            || overlaps(forbid, start, end)
        {
            return None;
        }
        *slot = Range { start, end };
        prev = end;
    }
    HITS.fetch_add(1, Ordering::Relaxed);
    Some((fd.into_raw(), n))
}

/// After Wine relocated `view` (the whole view, page-rounded) by `delta`: write its relocated
/// layout if the image is worth one. The relocation directory is `dir_size` bytes at `dir_rva`
/// in the view. True if a layout was written.
pub fn save(
    src_fd: i32,
    dir: &[u8],
    delta: i64,
    view: &[u8],
    dir_rva: u64,
    dir_size: u64,
    forbid: &[Range],
) -> bool {
    let total = view.len() as u64;
    let Some(st) = fstat(src_fd) else {
        return false;
    };
    let Some(dir_end) = dir_rva.checked_add(dir_size) else {
        return false;
    };
    if !is_reg(&st) || total == 0 || total > MAX_TOTAL || dir_end > total {
        return false;
    }
    let reloc = &view[dir_rva as usize..dir_end as usize];
    let Some(mut bm) = Bitmap::new(total) else {
        return false;
    };
    match plan(reloc, dir_rva, total, forbid, bm.bits()) {
        Some(p) if p >= MIN_PAGES => {}
        _ => return false,
    }
    let mut rs = [Range { start: 0, end: 0 }; MAX_RUNS];
    let mut gap = 8;
    let n = loop {
        if let Some(n) = runs(bm.bits(), total, forbid, gap, &mut rs) {
            break n;
        }
        if gap >= 1024 {
            return false;
        }
        gap *= 4;
    };
    let rs = &rs[..n];
    if rs[0].start < PAGE {
        return false;
    }
    let meta = Meta::new(&st, delta, total, rs);
    let Some(path) = path_for(dir, &st) else {
        return false;
    };
    if write(dir, &path, &meta, rs, view).is_some() {
        SAVES.fetch_add(1, Ordering::Relaxed);
        true
    } else {
        false
    }
}

fn write(dir: &[u8], path: &CPath, meta: &Meta, rs: &[Range], view: &[u8]) -> Option<()> {
    let d = CPath::new(dir)?;
    // SAFETY: NUL-terminated path; EEXIST is fine.
    if unsafe { libc::mkdir(d.c(), 0o700) } != 0 && errno() != libc::EEXIST {
        return None;
    }
    let mut tmp = path_tmp(path)?;
    tmp.push(b".tmp.")?;
    // SAFETY: getpid has no preconditions.
    tmp.hex(unsafe { libc::getpid() } as u64)?;
    tmp.push(b".")?;
    tmp.hex(SEQ.fetch_add(1, Ordering::Relaxed) as u64)?;
    // SAFETY: NUL-terminated path.
    let out = unsafe {
        libc::open(
            tmp.c(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if out < 0 {
        return None;
    }
    let out = Fd(out);
    let len = rs.last()?.end;
    // SAFETY: ftruncate, fsync and rename get an open descriptor and NUL-terminated paths.
    let ok = unsafe { libc::ftruncate(out.0, len as libc::off_t) } == 0
        && rs.iter().all(|r| {
            pwrite_all(
                out.0,
                &view[r.start as usize..(r.end as usize).min(view.len())],
                r.start,
            )
        })
        && pwrite_all(out.0, &meta.buf[..meta.len], 0)
        && unsafe { libc::fsync(out.0) } == 0
        && unsafe { libc::rename(tmp.c(), path.c()) } == 0;
    if !ok {
        // SAFETY: NUL-terminated path.
        unsafe { libc::unlink(tmp.c()) };
    }
    ok.then_some(())
}

fn path_tmp(path: &CPath) -> Option<CPath> {
    CPath::new(path.bytes())
}

/// Layouts used and written by this process.
pub fn counts() -> (u64, u64) {
    (HITS.load(Ordering::Relaxed), SAVES.load(Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-reloc-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// A relocation directory: blocks of (page rva, entries).
    fn dir(blocks: &[(u32, &[u16])]) -> Vec<u8> {
        let mut v = Vec::new();
        for (va, e) in blocks {
            v.extend_from_slice(&va.to_le_bytes());
            v.extend_from_slice(&((8 + 2 * e.len()) as u32).to_le_bytes());
            for x in *e {
                v.extend_from_slice(&x.to_le_bytes());
            }
        }
        v
    }

    fn bits(total: u64) -> Vec<u8> {
        vec![0; total.div_ceil(PAGE).div_ceil(8) as usize]
    }

    const HDR: Range = Range {
        start: 0,
        end: 0x1000,
    };

    #[test]
    fn plan_marks_written_pages_like_wines_loop() {
        let total = 0x40000;
        // DIR64 at the end of a page spans two; ABSOLUTE is padding; HIGHLOW, HIGH, LOW.
        let d = dir(&[
            (0x2000, &[0xaffc, 0x0000, 0x3010]),
            (0x9000, &[0x1002, 0x2004]),
        ]);
        let mut b = bits(total);
        assert_eq!(plan(&d, 0x30000, total, &[HDR], &mut b), Some(3));
        assert!(get(&b, 2) && get(&b, 3) && get(&b, 9) && !get(&b, 4));
        // A zero-sized block ends the loop like Wine's (what follows is not looked at).
        let mut d2 = dir(&[(0x2000, &[0xa010])]);
        d2.extend_from_slice(&[0u8; 8]);
        d2.extend_from_slice(&dir(&[(0x7000, &[0xa010])]));
        let mut b = bits(total);
        assert_eq!(plan(&d2, 0x30000, total, &[HDR], &mut b), Some(1));
        // A block at or past the end of the image ends it too.
        let d3 = dir(&[(0x2000, &[0xa010]), (0x40000, &[0xa010])]);
        assert_eq!(plan(&d3, 0x30000, total, &[HDR], &mut bits(total)), Some(1));
    }

    #[test]
    fn plan_refuses_what_it_does_not_mirror() {
        let total = 0x40000;
        let f = [
            HDR,
            Range {
                start: 0x20000,
                end: 0x21000,
            },
        ];
        for d in [
            dir(&[(0x2000, &[0x7010])]),  // THUMB_MOV32
            dir(&[(0x2000, &[0x5010])]),  // unknown type
            dir(&[(0x0000, &[0xa010])]),  // header
            dir(&[(0x20000, &[0x3ffe])]), // shared section
            dir(&[(0x3f000, &[0xaffc])]), // past the image
            dir(&[(0x30000, &[0xa008])]), // the directory itself
        ] {
            assert_eq!(
                plan(&d, 0x30000, total, &f, &mut bits(total)),
                None,
                "{d:?}"
            );
        }
        // SizeOfBlock < 8 or running past the directory.
        let mut d = dir(&[(0x2000, &[0xa010])]);
        d[4] = 4;
        assert_eq!(plan(&d, 0x30000, total, &f, &mut bits(total)), None);
        let mut d = dir(&[(0x2000, &[0xa010, 0xa020])]);
        d[4] = 40;
        assert_eq!(plan(&d, 0x30000, total, &f, &mut bits(total)), None);
    }

    #[test]
    fn runs_merge_small_gaps_but_not_across_forbidden_pages() {
        let total = 0x100000;
        let mut b = bits(total);
        for p in [2u64, 3, 5, 40, 41, 60] {
            b[(p / 8) as usize] |= 1 << (p % 8);
        }
        let mut out = [Range { start: 0, end: 0 }; 8];
        let n = runs(&b, total, &[HDR], 8, &mut out).unwrap();
        assert_eq!(
            &out[..n],
            &[
                Range {
                    start: 0x2000,
                    end: 0x6000
                },
                Range {
                    start: 0x28000,
                    end: 0x2a000
                },
                Range {
                    start: 0x3c000,
                    end: 0x3d000
                }
            ]
        );
        let shared = Range {
            start: 0x4000,
            end: 0x5000,
        };
        let n = runs(&b, total, &[HDR, shared], 8, &mut out).unwrap();
        assert_eq!(
            out[0],
            Range {
                start: 0x2000,
                end: 0x4000
            }
        );
        assert_eq!(
            out[1],
            Range {
                start: 0x5000,
                end: 0x6000
            }
        );
        assert_eq!(n, 4);
        // Too many runs for the output.
        assert_eq!(runs(&b, total, &[HDR], 1, &mut out[..2]), None);
    }

    #[test]
    fn save_then_open_maps_the_relocated_pages() {
        let d = tmpdir("save");
        let src = d.join("lib.dll");
        File::create(&src).unwrap().write_all(&[7u8; 8192]).unwrap();
        let f = File::open(&src).unwrap();
        let cache = d.join("cache");
        let total = 0x80000u64;
        // 20 relocated pages (MIN_PAGES), one DIR64 each, in two clusters.
        let mut blocks: Vec<(u32, Vec<u16>)> = Vec::new();
        for p in (0x10..0x1a).chain(0x40..0x4a) {
            blocks.push((p * 0x1000, vec![0xa100]));
        }
        let refs: Vec<(u32, &[u16])> = blocks.iter().map(|(v, e)| (*v, e.as_slice())).collect();
        let reloc = dir(&refs);
        let mut view = vec![0u8; total as usize];
        for (i, b) in view.iter_mut().enumerate() {
            *b = (i / 4096) as u8;
        }
        let dir_rva = 0x70000u64;
        view[dir_rva as usize..dir_rva as usize + reloc.len()].copy_from_slice(&reloc);
        let c = cache.as_os_str().as_bytes();
        assert!(save(
            f.as_raw_fd(),
            c,
            0x1234,
            &view,
            dir_rva,
            reloc.len() as u64,
            &[HDR]
        ));
        let mut out = [Range { start: 0, end: 0 }; MAX_RUNS];
        let (fd, n) = open(f.as_raw_fd(), c, 0x1234, total, &[HDR], &mut out).unwrap();
        assert_eq!(
            &out[..n],
            &[
                Range {
                    start: 0x10000,
                    end: 0x1a000
                },
                Range {
                    start: 0x40000,
                    end: 0x4a000
                }
            ]
        );
        let mut got = [0u8; 4096];
        assert!(pread_all(fd, &mut got, 0x41000));
        assert_eq!(got, [0x41u8; 4096]);
        // SAFETY: our fd.
        unsafe { libc::close(fd) };
        // Another delta, size or a forbidden range over a run: no hit.
        assert!(open(f.as_raw_fd(), c, 0x1235, total, &[HDR], &mut out).is_none());
        assert!(open(f.as_raw_fd(), c, 0x1234, total + 0x1000, &[HDR], &mut out).is_none());
        let f2 = [
            HDR,
            Range {
                start: 0x41000,
                end: 0x42000,
            },
        ];
        assert!(open(f.as_raw_fd(), c, 0x1234, total, &f2, &mut out).is_none());
        // A new delta replaces the layout (one file per image).
        assert!(save(
            f.as_raw_fd(),
            c,
            0x5678,
            &view,
            dir_rva,
            reloc.len() as u64,
            &[HDR]
        ));
        assert!(open(f.as_raw_fd(), c, 0x1234, total, &[HDR], &mut out).is_none());
        assert!(open(f.as_raw_fd(), c, 0x5678, total, &[HDR], &mut out).is_some());
        assert_eq!(fs::read_dir(&cache).unwrap().count(), 1);
        // Too few pages: nothing written.
        let small = dir(&[(0x10000, &[0xa100])]);
        let src2 = d.join("small.dll");
        File::create(&src2).unwrap().write_all(&[1u8; 100]).unwrap();
        let f3 = File::open(&src2).unwrap();
        let mut small_view = view.clone();
        small_view[dir_rva as usize..dir_rva as usize + small.len()].copy_from_slice(&small);
        assert!(!save(
            f3.as_raw_fd(),
            c,
            1,
            &small_view,
            dir_rva,
            small.len() as u64,
            &[HDR]
        ));
        fs::remove_dir_all(&d).unwrap();
    }
}
