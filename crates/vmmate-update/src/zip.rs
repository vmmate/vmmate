//! A strict extractor for the release zip (`ditto -c -k --keepParent vmmate.app`).
//!
//! It runs only on an archive whose size and sha256 already matched the signed feed, so it is
//! a second line: it accepts exactly the shape scripts/package.sh produces and refuses the
//! rest, and it can never write outside the empty directory it is given.
//!
//! - The central directory is the index; every local header must agree with it (name and
//!   method), every entry's bytes must lie before the central directory, and no two entries
//!   may overlap. No ZIP64, no encryption, no multi-disk, methods stored and deflate only.
//! - Names: printable ASCII, `/`-separated, no empty, `.` or `..` component, no backslash,
//!   no leading `/`, under one top-level directory (`vmmate.app`), unique ignoring case
//!   (APFS is case-insensitive). AppleDouble extended attributes (`__MACOSX/…`, inline `._name`)
//!   are skipped: nothing a signature needs lives there.
//! - Types from the Unix mode: directory, regular file or symbolic link; nothing else. Files
//!   get 0644 or 0755 (set-id and sticky bits never), directories 0755.
//! - Symbolic links are made last, after every file and directory, so nothing is ever written
//!   through one. A link's target must be relative, stay inside the top-level directory when
//!   resolved from the link's directory, name an entry of the archive, never pass through
//!   another link (only its last component may be one), and chains must end. (So a
//!   `.framework` with `Versions/Current` links would be refused: none ships today; the
//!   package.sh `feed` step unpacks every release with this extractor and fails first.)
//! - Writes go through directory descriptors opened with O_NOFOLLOW from the destination
//!   down, files are created O_EXCL|O_NOFOLLOW; each file's size and CRC-32 must match the
//!   index, the total is capped, and every file is fsynced.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::CString;
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::sys;

#[derive(Debug, Clone)]
pub struct Limits {
    /// The one top-level directory every entry must be under ("vmmate.app").
    pub top: String,
    pub max_entries: usize,
    /// Cap on the sum of uncompressed sizes.
    pub max_total: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Summary {
    pub dirs: usize,
    pub files: usize,
    pub links: usize,
    pub bytes: u64,
    pub skipped: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Dir,
    File,
    Link,
}

#[derive(Debug, Clone)]
struct Entry {
    /// Path components below the destination (the first is `Limits::top`).
    parts: Vec<String>,
    kind: Kind,
    exec: bool,
    method: u16,
    crc: u32,
    csize: u64,
    usize: u64,
    data_off: u64,
    mtime: i64,
}

fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

const EOCD: u32 = 0x0605_4b50;
const CEN: u32 = 0x0201_4b50;
const LOC: u32 = 0x0403_4b50;
const ZIP64_LOCATOR: u32 = 0x0706_4b50;

fn read_exact_at(f: &File, buf: &mut [u8], off: u64) -> Result<(), String> {
    f.read_exact_at(buf, off)
        .map_err(|e| format!("archive truncated or unreadable at {off}: {e}"))
}

/// Parse and check the whole index (no writes). Returns the entries to create.
fn index(f: &File, len: u64, lim: &Limits) -> Result<(Vec<Entry>, usize), String> {
    if len < 22 {
        return Err("not a zip archive (too short)".into());
    }
    let tail_len = len.min(22 + 65535) as usize;
    let mut tail = vec![0u8; tail_len];
    read_exact_at(f, &mut tail, len - tail_len as u64)?;
    // The end record whose comment runs exactly to the end of the file.
    let mut eocd = None;
    for i in (0..=tail_len - 22).rev() {
        if le32(&tail, i) == EOCD && i + 22 + le16(&tail, i + 20) as usize == tail_len {
            eocd = Some(i);
            break;
        }
    }
    let e = eocd.ok_or("not a zip archive (no end record)")?;
    let eocd_pos = len - (tail_len - e) as u64;
    let (disk, cd_disk) = (le16(&tail, e + 4), le16(&tail, e + 6));
    let (n_disk, n_total) = (le16(&tail, e + 8), le16(&tail, e + 10));
    let (cd_size, cd_off) = (le32(&tail, e + 12) as u64, le32(&tail, e + 16) as u64);
    if disk != 0 || cd_disk != 0 || n_disk != n_total {
        return Err("multi-disk archives are not supported".into());
    }
    if n_total == 0xffff || cd_size == 0xffff_ffff || cd_off == 0xffff_ffff {
        return Err("ZIP64 archives are not supported".into());
    }
    if e >= 20 && le32(&tail, e - 20) == ZIP64_LOCATOR {
        return Err("ZIP64 archives are not supported".into());
    }
    if cd_off.checked_add(cd_size) != Some(eocd_pos) {
        return Err("central directory does not end at the end record".into());
    }
    if n_total as usize > lim.max_entries || cd_size > 64 << 20 {
        return Err("too many entries".into());
    }
    let mut cd = vec![0u8; cd_size as usize];
    read_exact_at(f, &mut cd, cd_off)?;

    let mut entries = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    let mut total = 0u64;
    let mut skipped = 0usize;
    let mut p = 0usize;
    for _ in 0..n_total {
        if p + 46 > cd.len() || le32(&cd, p) != CEN {
            return Err("corrupt central directory".into());
        }
        let made_by = le16(&cd, p + 4);
        let flags = le16(&cd, p + 8);
        let method = le16(&cd, p + 10);
        let (dtime, ddate) = (le16(&cd, p + 12), le16(&cd, p + 14));
        let crc = le32(&cd, p + 16);
        let csize = le32(&cd, p + 20) as u64;
        let usize_ = le32(&cd, p + 24) as u64;
        let (nl, xl, cl) = (
            le16(&cd, p + 28) as usize,
            le16(&cd, p + 30) as usize,
            le16(&cd, p + 32) as usize,
        );
        let disk_start = le16(&cd, p + 34);
        let ext = le32(&cd, p + 38);
        let loc = le32(&cd, p + 42) as u64;
        let end = p + 46 + nl + xl + cl;
        if end > cd.len() {
            return Err("corrupt central directory".into());
        }
        let name = &cd[p + 46..p + 46 + nl];
        let extra = &cd[p + 46 + nl..p + 46 + nl + xl];
        p = end;
        if csize == 0xffff_ffff || usize_ == 0xffff_ffff || loc == 0xffff_ffff {
            return Err("ZIP64 archives are not supported".into());
        }
        if disk_start != 0 {
            return Err("multi-disk archives are not supported".into());
        }
        let name = std::str::from_utf8(name)
            .ok()
            .filter(|n| {
                !n.is_empty() && n.len() <= 1024 && n.bytes().all(|b| (0x20..0x7f).contains(&b))
            })
            .ok_or("an entry name is not printable ASCII")?;
        // The local header must agree with the index; its bytes must not overlap another's.
        let mut lh = [0u8; 30];
        read_exact_at(f, &mut lh, loc)?;
        if le32(&lh, 0) != LOC {
            return Err(format!("{name}: bad local header"));
        }
        let (lnl, lxl) = (le16(&lh, 26) as u64, le16(&lh, 28) as u64);
        let mut lname = vec![0u8; lnl as usize];
        read_exact_at(f, &mut lname, loc + 30)?;
        if lname != name.as_bytes() || le16(&lh, 8) != method {
            return Err(format!("{name}: local header disagrees with the index"));
        }
        let data_off = loc + 30 + lnl + lxl;
        let data_end = data_off.checked_add(csize).ok_or("entry size overflow")?;
        if data_end > cd_off {
            return Err(format!("{name}: data runs into the central directory"));
        }
        ranges.push((loc, data_end));

        // AppleDouble extended attributes: sequestered (`ditto --sequesterRsrc`, as package.sh
        // makes the zip) or inline `._name` files. Nothing a signature needs is in them.
        let base = name.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        if name == "__MACOSX/"
            || name.starts_with("__MACOSX/")
            || (base.starts_with("._") && !name.ends_with('/'))
        {
            skipped += 1;
            continue;
        }
        if flags & 0x41 != 0 {
            return Err(format!("{name}: encrypted entries are not supported"));
        }
        if method != 0 && method != 8 {
            return Err(format!(
                "{name}: compression method {method} is not supported"
            ));
        }
        if method == 0 && csize != usize_ {
            return Err(format!("{name}: stored entry sizes differ"));
        }
        if made_by >> 8 != 3 {
            return Err(format!("{name}: not made on Unix (no file type)"));
        }
        let mode = ext >> 16;
        let is_dir_name = name.ends_with('/');
        let kind = match mode & 0o170000 {
            0o040000 if is_dir_name => Kind::Dir,
            0o100000 if !is_dir_name => Kind::File,
            0o120000 if !is_dir_name => Kind::Link,
            t => return Err(format!("{name}: unsupported file type {t:o}")),
        };
        let trimmed = name.trim_end_matches('/');
        if trimmed.len() + 1 < name.len() {
            return Err(format!("{name}: bad name"));
        }
        let parts: Vec<String> = trimmed.split('/').map(str::to_string).collect();
        for c in &parts {
            if c.is_empty() || c == "." || c == ".." || c.contains('\\') {
                return Err(format!("{name}: bad path component"));
            }
        }
        if parts[0] != lim.top {
            return Err(format!("{name}: outside {}", lim.top));
        }
        if !seen.insert(trimmed.to_ascii_lowercase()) {
            return Err(format!("{name}: duplicate entry"));
        }
        if kind == Kind::Link && usize_ > 1024 {
            return Err(format!("{name}: link target too long"));
        }
        if kind == Kind::Dir && usize_ != 0 {
            return Err(format!("{name}: directory with data"));
        }
        total = total.checked_add(usize_).ok_or("size overflow")?;
        if total > lim.max_total {
            return Err(format!(
                "the archive unpacks to more than {} bytes",
                lim.max_total
            ));
        }
        entries.push(Entry {
            parts,
            kind,
            exec: mode & 0o111 != 0,
            method,
            crc,
            csize,
            usize: usize_,
            data_off,
            mtime: unix_mtime(extra).unwrap_or_else(|| dos_time(ddate, dtime)),
        });
    }
    if p != cd.len() {
        return Err("trailing bytes in the central directory".into());
    }
    ranges.sort_unstable();
    for w in ranges.windows(2) {
        if w[1].0 < w[0].1 {
            return Err("overlapping entries".into());
        }
    }
    if entries.is_empty() {
        return Err("empty archive".into());
    }
    // Every file and link's parent must not be a file or link of the archive.
    let kinds: HashMap<String, Kind> = entries
        .iter()
        .map(|e| (e.parts.join("/").to_ascii_lowercase(), e.kind))
        .collect();
    for e in &entries {
        for i in 1..e.parts.len() {
            let prefix = e.parts[..i].join("/").to_ascii_lowercase();
            if matches!(kinds.get(&prefix), Some(Kind::File | Kind::Link)) {
                return Err(format!("{}: below a file or link", e.parts.join("/")));
            }
        }
    }
    Ok((entries, skipped))
}

/// Every directory's descriptor stays open during the extraction: lift the soft descriptor
/// limit (256 for GUI apps) to the hard one, so a bundle with many folders still unpacks.
/// Returns the previous limit when it changed it.
fn raise_fd_limit() -> Option<libc::rlimit> {
    // SAFETY: plain data in and out of getrlimit/setrlimit.
    unsafe {
        let mut r: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut r) != 0 {
            return None;
        }
        let old = r;
        let want = r.rlim_max.min(10_240);
        if r.rlim_cur < want {
            r.rlim_cur = want;
            if libc::setrlimit(libc::RLIMIT_NOFILE, &r) == 0 {
                return Some(old);
            }
        }
        None
    }
}

/// Every entry's kind by lowercase path, plus the directories entries imply (a parent with no
/// entry of its own).
fn kinds_with_parents(entries: &[Entry]) -> HashMap<String, Kind> {
    let mut k: HashMap<String, Kind> = entries
        .iter()
        .map(|e| (e.parts.join("/").to_ascii_lowercase(), e.kind))
        .collect();
    for e in entries {
        for i in 1..e.parts.len() {
            k.entry(e.parts[..i].join("/").to_ascii_lowercase())
                .or_insert(Kind::Dir);
        }
    }
    k
}

/// The modification time from an Info-ZIP extra field (UT 0x5455 or UX 0x5855).
fn unix_mtime(extra: &[u8]) -> Option<i64> {
    let mut p = 0;
    while p + 4 <= extra.len() {
        let (id, n) = (le16(extra, p), le16(extra, p + 2) as usize);
        let d = extra.get(p + 4..p + 4 + n)?;
        match id {
            0x5455 if !d.is_empty() && d[0] & 1 != 0 && d.len() >= 5 => {
                return Some(le32(d, 1) as i32 as i64);
            }
            0x5855 if d.len() >= 8 => return Some(le32(d, 4) as i32 as i64),
            _ => {}
        }
        p += 4 + n;
    }
    None
}

/// A DOS date/time (local time) as Unix seconds.
fn dos_time(date: u16, time: u16) -> i64 {
    // SAFETY: tm is plain data; mktime reads and normalises it.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        tm.tm_year = ((date >> 9) & 0x7f) as i32 + 80;
        tm.tm_mon = ((date >> 5) & 0xf) as i32 - 1;
        tm.tm_mday = (date & 0x1f) as i32;
        tm.tm_hour = ((time >> 11) & 0x1f) as i32;
        tm.tm_min = ((time >> 5) & 0x3f) as i32;
        tm.tm_sec = ((time & 0x1f) * 2) as i32;
        tm.tm_isdst = -1;
        libc::mktime(&mut tm) as i64
    }
}

/// Resolve `target` (a link's text) from the link's directory; the path it names, if allowed.
fn resolve_link(
    link: &[String],
    target: &str,
    kinds: &HashMap<String, Kind>,
) -> Result<String, String> {
    let name = link.join("/");
    if target.is_empty()
        || target.len() > 1024
        || target.starts_with('/')
        || !target
            .bytes()
            .all(|b| (0x20..0x7f).contains(&b) && b != b'\\')
    {
        return Err(format!(
            "{name}: link target {target:?} is not a plain relative path"
        ));
    }
    let mut cur: Vec<&str> = link[..link.len() - 1].iter().map(String::as_str).collect();
    let comps: Vec<&str> = target.split('/').collect();
    for (i, c) in comps.iter().enumerate() {
        let last = i + 1 == comps.len();
        match *c {
            "" => {
                return Err(format!(
                    "{name}: link target {target:?} has an empty component"
                ));
            }
            "." => {
                if last {
                    return Err(format!("{name}: link to a directory itself"));
                }
            }
            ".." => {
                if cur.len() <= 1 {
                    return Err(format!("{name}: link target {target:?} leaves the bundle"));
                }
                cur.pop();
                if last {
                    return Err(format!("{name}: link to a parent directory"));
                }
            }
            c => {
                cur.push(c);
                let here = cur.join("/").to_ascii_lowercase();
                match kinds.get(&here) {
                    None => {
                        return Err(format!(
                            "{name}: link target {target:?} is not in the archive"
                        ));
                    }
                    Some(Kind::Dir) => {}
                    Some(Kind::File | Kind::Link) if last => {}
                    Some(_) => {
                        return Err(format!(
                            "{name}: link target {target:?} passes through a file or link"
                        ));
                    }
                }
            }
        }
    }
    Ok(cur.join("/").to_ascii_lowercase())
}

fn cstr(s: &str) -> Result<CString, String> {
    CString::new(s).map_err(|_| "NUL in a name".to_string())
}

fn last_os_error(what: &str, name: &str) -> String {
    format!("{what} {name}: {}", std::io::Error::last_os_error())
}

/// Open (creating when missing) the directory `parts` below `root`, never following links.
fn open_dir(
    root: &OwnedFd,
    parts: &[String],
    cache: &mut BTreeMap<Vec<String>, OwnedFd>,
) -> Result<i32, String> {
    if parts.is_empty() {
        return Ok(root.as_raw_fd());
    }
    if let Some(fd) = cache.get(parts) {
        return Ok(fd.as_raw_fd());
    }
    let parent = open_dir(root, &parts[..parts.len() - 1], cache)?;
    let name = &parts[parts.len() - 1];
    let c = cstr(name)?;
    // SAFETY: parent is an open directory fd; c is NUL-terminated.
    let r = unsafe { libc::mkdirat(parent, c.as_ptr(), 0o700) };
    if r != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EEXIST) {
        return Err(last_os_error("mkdir", name));
    }
    // SAFETY: as above; O_NOFOLLOW|O_DIRECTORY refuses anything but a real directory.
    let fd = unsafe {
        libc::openat(
            parent,
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(last_os_error("open directory", name));
    }
    // SAFETY: fd is a new descriptor we own.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let raw = owned.as_raw_fd();
    cache.insert(parts.to_vec(), owned);
    Ok(raw)
}

fn set_mtime(dir: i32, name: &str, t: i64, flags: i32) -> Result<(), String> {
    let ts = [
        libc::timespec {
            tv_sec: t,
            tv_nsec: 0,
        },
        libc::timespec {
            tv_sec: t,
            tv_nsec: 0,
        },
    ];
    let c = cstr(name)?;
    // SAFETY: dir is an open directory fd, c NUL-terminated, ts two valid timespecs.
    if unsafe { libc::utimensat(dir, c.as_ptr(), ts.as_ptr(), flags) } != 0 {
        return Err(last_os_error("set time of", name));
    }
    Ok(())
}

/// Inflate or copy one entry's data into `out`; returns the CRC-32 of what was written.
fn unpack(f: &File, e: &Entry, out: &mut impl Write) -> Result<(u32, u64), String> {
    let name = e.parts.join("/");
    let mut crc = 0u32;
    let mut written = 0u64;
    let mut inbuf = vec![0u8; 1 << 20];
    let mut off = e.data_off;
    let mut left = e.csize;
    if e.method == 0 {
        while left > 0 {
            let n = left.min(inbuf.len() as u64) as usize;
            read_exact_at(f, &mut inbuf[..n], off)?;
            out.write_all(&inbuf[..n])
                .map_err(|x| format!("write {name}: {x}"))?;
            crc = sys::crc32_update(crc, &inbuf[..n]);
            off += n as u64;
            left -= n as u64;
            written += n as u64;
        }
        return Ok((crc, written));
    }
    let mut outbuf = vec![0u8; 1 << 20];
    let mut s = sys::compression_stream {
        dst_ptr: std::ptr::null_mut(),
        dst_size: 0,
        src_ptr: std::ptr::null(),
        src_size: 0,
        state: std::ptr::null_mut(),
    };
    // SAFETY: s is a valid stream struct; destroyed below on every path.
    if unsafe {
        sys::compression_stream_init(
            &mut s,
            sys::COMPRESSION_STREAM_DECODE,
            sys::COMPRESSION_ZLIB,
        )
    } != sys::COMPRESSION_STATUS_OK
    {
        return Err("libcompression: init failed".into());
    }
    let r = (|| {
        loop {
            if s.src_size == 0 && left > 0 {
                let n = left.min(inbuf.len() as u64) as usize;
                read_exact_at(f, &mut inbuf[..n], off)?;
                off += n as u64;
                left -= n as u64;
                s.src_ptr = inbuf.as_ptr();
                s.src_size = n;
            }
            s.dst_ptr = outbuf.as_mut_ptr();
            s.dst_size = outbuf.len();
            let flags = if left == 0 {
                sys::COMPRESSION_STREAM_FINALIZE
            } else {
                0
            };
            // SAFETY: src/dst point into live buffers of the sizes given.
            let st = unsafe { sys::compression_stream_process(&mut s, flags) };
            let produced = outbuf.len() - s.dst_size;
            if produced > 0 {
                written += produced as u64;
                if written > e.usize {
                    return Err(format!("{name}: inflates to more than its size"));
                }
                out.write_all(&outbuf[..produced])
                    .map_err(|x| format!("write {name}: {x}"))?;
                crc = sys::crc32_update(crc, &outbuf[..produced]);
            }
            match st {
                sys::COMPRESSION_STATUS_END => break,
                sys::COMPRESSION_STATUS_OK => {
                    if produced == 0 && s.src_size == 0 && left == 0 {
                        return Err(format!("{name}: compressed data ends early"));
                    }
                }
                _ => return Err(format!("{name}: corrupt compressed data")),
            }
        }
        if s.src_size != 0 || left != 0 {
            return Err(format!(
                "{name}: data after the end of the compressed stream"
            ));
        }
        Ok(())
    })();
    // SAFETY: s was initialised above.
    unsafe { sys::compression_stream_destroy(&mut s) };
    r.map(|()| (crc, written))
}

/// Extract `archive` (whose length is `len`) into `dest`, an existing empty directory.
pub fn extract(archive: &File, len: u64, dest: &Path, lim: &Limits) -> Result<Summary, String> {
    let old = raise_fd_limit();
    let r = extract_inner(archive, len, dest, lim);
    if let Some(o) = old {
        // SAFETY: restores the limit read before (processes started later keep the default).
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &o) };
    }
    r
}

fn extract_inner(archive: &File, len: u64, dest: &Path, lim: &Limits) -> Result<Summary, String> {
    let (entries, skipped) = index(archive, len, lim)?;
    let kinds = kinds_with_parents(&entries);
    let dc = CString::new(dest.as_os_str().as_encoded_bytes()).map_err(|_| "NUL in destination")?;
    // SAFETY: dc is NUL-terminated.
    let rfd = unsafe {
        libc::open(
            dc.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if rfd < 0 {
        return Err(last_os_error("open", &dest.display().to_string()));
    }
    // SAFETY: a new descriptor we own.
    let root = unsafe { OwnedFd::from_raw_fd(rfd) };
    // The destination must be empty: nothing of anyone else's can be inside it.
    if std::fs::read_dir(dest)
        .map_err(|e| format!("read {}: {e}", dest.display()))?
        .next()
        .is_some()
    {
        return Err(format!("{} is not empty", dest.display()));
    }
    let mut dirs: BTreeMap<Vec<String>, OwnedFd> = BTreeMap::new();
    let mut sum = Summary {
        skipped,
        ..Summary::default()
    };
    // 1. directories (and every parent an entry implies)
    for e in entries.iter().filter(|e| e.kind == Kind::Dir) {
        open_dir(&root, &e.parts, &mut dirs)?;
    }
    // 2. files
    for e in entries.iter().filter(|e| e.kind == Kind::File) {
        let name = e.parts.join("/");
        let dir = open_dir(&root, &e.parts[..e.parts.len() - 1], &mut dirs)?;
        let c = cstr(&e.parts[e.parts.len() - 1])?;
        // SAFETY: dir is an open directory fd; O_EXCL|O_NOFOLLOW never reuses or follows.
        let fd = unsafe {
            libc::openat(
                dir,
                c.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(last_os_error("create", &name));
        }
        // SAFETY: a new descriptor we own.
        let mut out = unsafe { File::from_raw_fd(fd) };
        let (crc, n) = unpack(archive, e, &mut out)?;
        if n != e.usize {
            return Err(format!("{name}: {n} bytes, the index says {}", e.usize));
        }
        if crc != e.crc {
            return Err(format!("{name}: CRC-32 mismatch"));
        }
        let mode = if e.exec { 0o755 } else { 0o644 };
        // SAFETY: fd is open; mode has no set-id or sticky bits.
        if unsafe { libc::fchmod(out.as_raw_fd(), mode) } != 0 {
            return Err(last_os_error("chmod", &name));
        }
        out.sync_all().map_err(|x| format!("fsync {name}: {x}"))?;
        set_mtime(dir, &e.parts[e.parts.len() - 1], e.mtime, 0)?;
        sum.files += 1;
        sum.bytes += n;
    }
    // 3. links, last
    let mut link_targets: HashMap<String, String> = HashMap::new();
    let mut made_links = Vec::new();
    for e in entries.iter().filter(|e| e.kind == Kind::Link) {
        let name = e.parts.join("/");
        let mut buf: Vec<u8> = Vec::new();
        let (crc, n) = unpack(archive, e, &mut buf)?;
        if n != e.usize || crc != e.crc {
            return Err(format!("{name}: link data does not match the index"));
        }
        let target =
            String::from_utf8(buf).map_err(|_| format!("{name}: link target is not text"))?;
        let resolved = resolve_link(&e.parts, &target, &kinds)?;
        link_targets.insert(name.to_ascii_lowercase(), resolved);
        made_links.push((e, target));
    }
    // chains must end
    for start in link_targets.keys() {
        let mut cur = start.clone();
        for hop in 0.. {
            match link_targets.get(&cur) {
                Some(next) if hop < 16 => cur = next.clone(),
                Some(_) => return Err(format!("{start}: link loop")),
                None => break,
            }
        }
    }
    for (e, target) in made_links {
        let dir = open_dir(&root, &e.parts[..e.parts.len() - 1], &mut dirs)?;
        let (t, c) = (cstr(&target)?, cstr(&e.parts[e.parts.len() - 1])?);
        // SAFETY: dir is an open directory fd; both strings NUL-terminated.
        if unsafe { libc::symlinkat(t.as_ptr(), dir, c.as_ptr()) } != 0 {
            return Err(last_os_error("symlink", &e.parts.join("/")));
        }
        set_mtime(
            dir,
            &e.parts[e.parts.len() - 1],
            e.mtime,
            libc::AT_SYMLINK_NOFOLLOW,
        )?;
        sum.links += 1;
    }
    // 4. directory modes and times, deepest first (writing into them would change the time)
    let mut all_dirs: Vec<Vec<String>> = dirs.keys().cloned().collect();
    all_dirs.sort_by_key(|d| std::cmp::Reverse(d.len()));
    let dir_times: HashMap<Vec<String>, i64> = entries
        .iter()
        .filter(|e| e.kind == Kind::Dir)
        .map(|e| (e.parts.clone(), e.mtime))
        .collect();
    for d in &all_dirs {
        let fd = dirs[d].as_raw_fd();
        // SAFETY: fd is an open directory we created.
        if unsafe { libc::fchmod(fd, 0o755) } != 0 {
            return Err(last_os_error("chmod", &d.join("/")));
        }
        // SAFETY: as above.
        unsafe { libc::fsync(fd) };
        if let Some(t) = dir_times.get(d) {
            let parent = if d.len() == 1 {
                root.as_raw_fd()
            } else {
                dirs[&d[..d.len() - 1].to_vec()].as_raw_fd()
            };
            set_mtime(parent, &d[d.len() - 1], *t, libc::AT_SYMLINK_NOFOLLOW)?;
        }
        sum.dirs += 1;
    }
    // SAFETY: root is open.
    unsafe { libc::fsync(root.as_raw_fd()) };
    Ok(sum)
}
