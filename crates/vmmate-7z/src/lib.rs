//! vmmate-7z: a from-scratch, safe-Rust, dependency-free 7z extractor for untrusted
//! installers — plain `.7z` archives and 7-Zip SFX executables (PE stub + 7z payload).
//!
//! - Coders: LZMA, LZMA2, BCJ (x86), BCJ2, Delta, ARM64, Copy. Anything else (AES included)
//!   is refused with [`Error::Unsupported`].
//! - Streaming: each folder (solid block) is decoded through a pipeline of `Read` adapters
//!   with a bounded dictionary window; files are written as their bytes are produced.
//!   Independent folders are decoded in parallel under a memory budget.
//! - Safety: every CRC is verified; hard limits on output size, file count, dictionary,
//!   names and header size; entry names are sanitized and confined to the destination;
//!   symlink / reparse-point entries are never created; malformed input yields an error,
//!   never a panic.

#![forbid(unsafe_code)]

mod bcj2;
pub mod crc32;
mod decode;
mod filters;
mod header;
mod inbuf;
mod lzma;
pub mod path;
pub mod sfx;

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime};

pub use decode::{Method, method_name};
pub use header::{Coder, Entry, Folder};
pub use sfx::SfxConfig;

/// Extraction errors.
#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// No 7z archive found (not 7z, not a 7z SFX).
    NotArchive,
    /// Malformed archive data.
    Corrupt(String),
    /// A CRC did not match.
    Crc(String),
    /// Valid 7z, but uses a feature we do not implement (or refuse, like AES).
    Unsupported(String),
    /// A configured hard limit was exceeded.
    Limit(String),
    /// An entry name would escape or is not representable safely.
    UnsafePath(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::NotArchive => write!(f, "not a 7z archive or 7z SFX"),
            Error::Corrupt(m) => write!(f, "corrupt archive: {m}"),
            Error::Crc(m) => write!(f, "CRC mismatch: {m}"),
            Error::Unsupported(m) => write!(f, "unsupported: {m}"),
            Error::Limit(m) => write!(f, "limit exceeded: {m}"),
            Error::UnsafePath(m) => write!(f, "unsafe path: {m}"),
        }
    }
}

impl std::error::Error for Error {}

/// Marker payload for decoder errors carried through `io::Error`.
#[derive(Debug)]
struct DecodeError(Error);

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for DecodeError {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        if e.get_ref().is_some_and(|r| r.is::<DecodeError>()) {
            if let Some(inner) = e.into_inner()
                && let Ok(d) = inner.downcast::<DecodeError>()
            {
                return d.0;
            }
            return Error::Corrupt("decoder error".into());
        }
        Error::Io(e)
    }
}

pub(crate) fn corrupt(msg: impl Into<String>) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        DecodeError(Error::Corrupt(msg.into())),
    )
}

pub(crate) fn limit_err(msg: impl Into<String>) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        DecodeError(Error::Limit(msg.into())),
    )
}

pub type Result<T> = std::result::Result<T, Error>;

/// Raw LZMA ("LZMA1", no container, no size) decoding of the first `max_out` bytes of a stream
/// whose 5-byte properties are `props` (Inno Setup's compressed setup headers). Input past its
/// end reads as zeros, so bytes beyond the stream's real end are meaningless: the caller parses
/// a prefix and validates what it reads. The window is at most `max_out` bytes (at least 4 KiB).
/// A decoder error after some output ends the output there.
pub fn lzma_raw_prefix(input: &[u8], props: &[u8], max_out: usize) -> io::Result<Vec<u8>> {
    let mut r = lzma::LzmaReader::new(input, props, max_out as u64, max_out.max(4096) as u64)?;
    let mut out = Vec::with_capacity(max_out);
    let mut buf = vec![0u8; 64 << 10];
    while out.len() < max_out {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) if out.is_empty() => return Err(e),
            Err(_) => break,
        }
    }
    Ok(out)
}

/// Where one substream goes: relative path and FILETIME mtime.
type Target = (PathBuf, Option<u64>);

/// Hard limits applied to untrusted archives.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Total bytes written (sum of file sizes).
    pub max_total_size: u64,
    /// Entries in the archive.
    pub max_files: usize,
    /// Largest dictionary window one coder may allocate.
    pub max_dict_size: u64,
    /// Longest entry name, in UTF-16 units.
    pub max_name_len: usize,
    /// Largest (decoded) header.
    pub max_header_size: u64,
    /// Budget for dictionary windows of folders decoded concurrently.
    pub max_memory: u64,
    /// Worker threads (0 = available parallelism, capped at 8).
    pub threads: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_total_size: 64 << 30,
            max_files: 1 << 20,
            max_dict_size: 1 << 30,
            max_name_len: 4096,
            max_header_size: 256 << 20,
            max_memory: 2 << 30,
            threads: 0,
        }
    }
}

/// Random-access byte source for the archive.
pub trait Source: Send + Sync {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize>;
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A file opened read-only.
pub struct FileSource {
    file: File,
    len: u64,
}

impl FileSource {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(FileSource { file, len })
    }
}

impl Source for FileSource {
    #[cfg(unix)]
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        std::os::unix::fs::FileExt::read_at(&self.file, buf, offset)
    }
    #[cfg(windows)]
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        std::os::windows::fs::FileExt::seek_read(&self.file, buf, offset)
    }
    fn len(&self) -> u64 {
        self.len
    }
}

impl Source for Vec<u8> {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        if offset >= self.len() as u64 {
            return Ok(0);
        }
        let s = &self[offset as usize..];
        let n = s.len().min(buf.len());
        buf[..n].copy_from_slice(&s[..n]);
        Ok(n)
    }
    fn len(&self) -> u64 {
        self.len() as u64
    }
}

/// Read until `buf` is full or EOF; returns bytes read.
pub(crate) fn read_full_at(src: &dyn Source, buf: &mut [u8], off: u64) -> io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        match src.read_at(&mut buf[done..], off + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

/// An opened archive (header parsed and validated; nothing extracted yet).
pub struct Archive {
    src: Arc<dyn Source>,
    /// Offset of the 7z signature (non-zero for SFX executables).
    base: u64,
    streams: header::StreamsInfo,
    entries: Vec<Entry>,
    /// Absolute (offset, size) of every pack stream.
    pack: Vec<(u64, u64)>,
    sfx: Option<SfxConfig>,
    limits: Limits,
}

/// What an extraction did.
#[derive(Debug, Default, Clone)]
pub struct Report {
    pub files: usize,
    pub dirs: usize,
    pub bytes: u64,
    /// Entries deliberately not created (symlinks, reparse points, anti-items).
    pub skipped: Vec<String>,
    pub folders: usize,
}

impl Archive {
    /// Open a `.7z` or 7z SFX file.
    pub fn open(path: &Path, limits: Limits) -> Result<Archive> {
        Archive::from_source(Arc::new(FileSource::open(path)?), limits)
    }

    pub fn from_source(src: Arc<dyn Source>, limits: Limits) -> Result<Archive> {
        let base = sfx::find_archive(&*src)?.ok_or(Error::NotArchive)?;
        let sfx = if base > 0 {
            let start = base.saturating_sub(1 << 20);
            let mut prefix = vec![0u8; (base - start) as usize];
            let n = read_full_at(&*src, &mut prefix, start)?;
            prefix.truncate(n);
            sfx::parse_config(&prefix)
        } else {
            None
        };
        let mut sh_bytes = [0u8; 32];
        read_full_at(&*src, &mut sh_bytes, base)?;
        let sh = header::parse_start_header(&sh_bytes).ok_or(Error::NotArchive)?;
        let data_base = base + header::START_HEADER_SIZE;
        let mut archive = Archive {
            src,
            base,
            streams: header::StreamsInfo::default(),
            entries: Vec::new(),
            pack: Vec::new(),
            sfx,
            limits,
        };
        if sh.next_size == 0 {
            return Ok(archive); // empty archive
        }
        if sh.next_size > archive.limits.max_header_size {
            return Err(Error::Limit(format!("header of {} bytes", sh.next_size)));
        }
        let hdr_pos = data_base
            .checked_add(sh.next_offset)
            .filter(|p| {
                p.checked_add(sh.next_size)
                    .is_some_and(|e| e <= archive.src.len())
            })
            .ok_or_else(|| Error::Corrupt("next header outside the file".into()))?;
        let mut buf = vec![0u8; sh.next_size as usize];
        if read_full_at(&*archive.src, &mut buf, hdr_pos)? != buf.len() {
            return Err(Error::Corrupt("next header truncated".into()));
        }
        if crc32::crc32(&buf) != sh.next_crc {
            return Err(Error::Crc("next header".into()));
        }
        for _ in 0..4 {
            match header::read_next_header(&buf, &archive.limits)? {
                header::NextHeader::Plain(h) => {
                    archive.pack = pack_positions(&h.streams, data_base, archive.src.len())?;
                    archive.streams = h.streams;
                    archive.entries = h.entries;
                    return Ok(archive);
                }
                header::NextHeader::Encoded(si) => {
                    buf = archive.decode_header(&si, data_base)?;
                }
            }
        }
        Err(Error::Corrupt("too many nested encoded headers".into()))
    }

    fn decode_header(&self, si: &header::StreamsInfo, data_base: u64) -> Result<Vec<u8>> {
        let pack = pack_positions(si, data_base, self.src.len())?;
        let f = si
            .folders
            .first()
            .ok_or_else(|| Error::Corrupt("encoded header without folder".into()))?;
        let size = f.unpack_size();
        if size > self.limits.max_header_size {
            return Err(Error::Limit(format!("encoded header of {size} bytes")));
        }
        self.check_folder_memory(f)?;
        let fp = pack[f.first_pack..f.first_pack + f.packed.len()].to_vec();
        let mut r = decode::folder_reader(self.src.clone(), f, fp, self.limits.max_dict_size)?;
        let mut out = Vec::with_capacity(size as usize);
        r.read_to_end(&mut out)?;
        if out.len() as u64 != size {
            return Err(Error::Corrupt("encoded header size mismatch".into()));
        }
        if let Some(c) = f.crc
            && crc32::crc32(&out) != c
        {
            return Err(Error::Crc("encoded header".into()));
        }
        Ok(out)
    }

    /// All dictionary windows of one folder must fit the memory budget.
    fn check_folder_memory(&self, f: &Folder) -> Result<()> {
        let mem = decode::folder_memory(f);
        if mem > self.limits.max_memory {
            return Err(Error::Limit(format!(
                "folder needs {mem} bytes of dictionaries (limit {})",
                self.limits.max_memory
            )));
        }
        Ok(())
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn folders(&self) -> &[Folder] {
        &self.streams.folders
    }

    /// Offset of the 7z signature in the file (0 for a plain .7z).
    pub fn archive_offset(&self) -> u64 {
        self.base
    }

    /// The SFX configuration block, if this is a 7-Zip SFX with one.
    pub fn sfx_config(&self) -> Option<&SfxConfig> {
        self.sfx.as_ref()
    }

    /// Coder chain of each folder, e.g. `["BCJ2+LZMA+LZMA+LZMA", "LZMA"]`.
    pub fn folder_methods(&self) -> Vec<String> {
        self.streams
            .folders
            .iter()
            .map(|f| {
                f.coders
                    .iter()
                    .map(|c| method_name(&c.id))
                    .collect::<Vec<_>>()
                    .join("+")
            })
            .collect()
    }

    /// Decode everything and verify all CRCs without writing anything.
    pub fn test(&self) -> Result<Report> {
        self.run(None)
    }

    /// Extract into `dest` (an existing directory). Nothing is written outside it.
    pub fn extract(&self, dest: &Path) -> Result<Report> {
        let md = fs::metadata(dest)?;
        if !md.is_dir() {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::NotADirectory,
                "destination is not a directory",
            )));
        }
        self.run(Some(dest))
    }

    fn run(&self, dest: Option<&Path>) -> Result<Report> {
        let total: u64 = self.entries.iter().map(|e| e.size).sum();
        if total > self.limits.max_total_size {
            return Err(Error::Limit(format!(
                "archive unpacks to {total} bytes (limit {})",
                self.limits.max_total_size
            )));
        }
        for f in &self.streams.folders {
            self.check_folder_memory(f)?;
        }
        // Plan: per folder, which path (if any) each substream goes to.
        let mut report = Report {
            folders: self.streams.folders.len(),
            ..Report::default()
        };
        let mut targets: Vec<Vec<Option<Target>>> = self
            .streams
            .substreams
            .iter()
            .map(|s| vec![None; s.len()])
            .collect();
        let mut dirs: Vec<Vec<String>> = Vec::new();
        let mut empty_files: Vec<(Vec<String>, Option<u64>)> = Vec::new();
        for e in &self.entries {
            let comps = path::sanitize(&e.name, self.limits.max_name_len)?;
            if e.is_anti || is_link(e) {
                report.skipped.push(e.name.clone());
                continue;
            }
            if e.is_dir {
                dirs.push(comps);
                report.dirs += 1;
                continue;
            }
            report.files += 1;
            report.bytes += e.size;
            if comps.len() > 1 {
                dirs.push(comps[..comps.len() - 1].to_vec());
            }
            match e.location {
                Some((fi, si)) => targets[fi][si] = Some((path::join(&comps), e.mtime)),
                None => empty_files.push((comps, e.mtime)),
            }
        }
        if let Some(dest) = dest {
            let mut made = HashSet::new();
            for d in &dirs {
                make_dirs(dest, d, &mut made)?;
            }
            for (comps, mtime) in &empty_files {
                let f = create_file(&dest.join(path::join(comps)))?;
                set_mtime(&f, *mtime);
            }
        }
        self.run_folders(dest, &targets)?;
        Ok(report)
    }

    fn run_folders(&self, dest: Option<&Path>, targets: &[Vec<Option<Target>>]) -> Result<()> {
        let folders = &self.streams.folders;
        // Largest folders first for better load balance.
        let mut order: Vec<usize> = (0..folders.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(folders[i].unpack_size()));
        let threads = match self.limits.threads {
            0 => std::thread::available_parallelism()
                .map_or(1, |n| n.get())
                .min(8),
            n => n,
        }
        .min(order.len())
        .max(1);
        let next = Mutex::new(0usize);
        let budget = (Mutex::new(0u64), Condvar::new());
        let stop = AtomicBool::new(false);
        let first_err: Mutex<Option<Error>> = Mutex::new(None);
        let written = AtomicU64::new(0);
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    let mut buf = vec![0u8; 1 << 20];
                    loop {
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        let fi = {
                            let mut n = next.lock().unwrap_or_else(|p| p.into_inner());
                            if *n >= order.len() {
                                return;
                            }
                            *n += 1;
                            order[*n - 1]
                        };
                        let mem = decode::folder_memory(&folders[fi]);
                        {
                            let (lock, cv) = &budget;
                            let mut used = lock.lock().unwrap_or_else(|p| p.into_inner());
                            while *used > 0 && *used + mem > self.limits.max_memory {
                                used = cv.wait(used).unwrap_or_else(|p| p.into_inner());
                            }
                            *used += mem;
                        }
                        let r = self.run_folder(fi, dest, &targets[fi], &mut buf, &stop, &written);
                        {
                            let (lock, cv) = &budget;
                            let mut used = lock.lock().unwrap_or_else(|p| p.into_inner());
                            *used -= mem;
                            cv.notify_all();
                        }
                        if let Err(e) = r {
                            stop.store(true, Ordering::Relaxed);
                            let mut fe = first_err.lock().unwrap_or_else(|p| p.into_inner());
                            if fe.is_none() {
                                *fe = Some(e);
                            }
                            return;
                        }
                    }
                });
            }
        });
        match first_err.into_inner().unwrap_or_else(|p| p.into_inner()) {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn run_folder(
        &self,
        fi: usize,
        dest: Option<&Path>,
        targets: &[Option<Target>],
        buf: &mut [u8],
        stop: &AtomicBool,
        written: &AtomicU64,
    ) -> Result<()> {
        let f = &self.streams.folders[fi];
        let pack = self.pack[f.first_pack..f.first_pack + f.packed.len()].to_vec();
        let mut r = decode::folder_reader(self.src.clone(), f, pack, self.limits.max_dict_size)?;
        for (si, &(size, crc)) in self.streams.substreams[fi].iter().enumerate() {
            let target = targets.get(si).and_then(|t| t.as_ref());
            let mut file = match (dest, target) {
                (Some(d), Some((p, _))) => Some(io::BufWriter::with_capacity(
                    1 << 18,
                    create_file(&d.join(p))?,
                )),
                _ => None,
            };
            let mut c = crc32::Crc32::new();
            let mut left = size;
            while left > 0 {
                if stop.load(Ordering::Relaxed) {
                    return Err(Error::Corrupt("stopped after another folder failed".into()));
                }
                let want = (buf.len() as u64).min(left) as usize;
                let n = r.read(&mut buf[..want])?;
                if n == 0 {
                    return Err(Error::Corrupt(format!("folder {fi}: stream ended early")));
                }
                c.update(&buf[..n]);
                if let Some(w) = file.as_mut() {
                    w.write_all(&buf[..n])?;
                }
                left -= n as u64;
            }
            let total = written.fetch_add(size, Ordering::Relaxed) + size;
            if total > self.limits.max_total_size {
                return Err(Error::Limit("total output size".into()));
            }
            if let Some(want) = crc
                && c.finish() != want
            {
                let name = target.map_or_else(
                    || format!("folder {fi} stream {si}"),
                    |(p, _)| p.display().to_string(),
                );
                return Err(Error::Crc(name));
            }
            if let Some(w) = file {
                let f = w.into_inner().map_err(|e| Error::Io(e.into_error()))?;
                set_mtime(&f, target.and_then(|t| t.1));
            }
        }
        Ok(())
    }
}

fn pack_positions(
    si: &header::StreamsInfo,
    data_base: u64,
    file_len: u64,
) -> Result<Vec<(u64, u64)>> {
    let mut pos = data_base
        .checked_add(si.pack_pos)
        .ok_or_else(|| Error::Corrupt("pack position overflow".into()))?;
    let mut out = Vec::with_capacity(si.pack_sizes.len());
    for &s in &si.pack_sizes {
        let end = pos
            .checked_add(s)
            .filter(|&e| e <= file_len)
            .ok_or_else(|| Error::Corrupt("pack stream outside the file".into()))?;
        out.push((pos, s));
        pos = end;
    }
    Ok(out)
}

/// Symlink (unix mode in the high attribute word) or Windows reparse point.
fn is_link(e: &Entry) -> bool {
    match e.attributes {
        Some(a) => (a & 0x400 != 0) || (a & 0x8000 != 0 && ((a >> 16) & 0o170000) == 0o120000),
        None => false,
    }
}

/// Create `dest/comps...` one level at a time, refusing anything that is not a real
/// directory (a pre-existing symlink in the way is an error, never followed).
fn make_dirs(dest: &Path, comps: &[String], made: &mut HashSet<PathBuf>) -> Result<()> {
    let mut p = dest.to_path_buf();
    for c in comps {
        p.push(c);
        if made.contains(&p) {
            continue;
        }
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_dir() => {}
            Ok(_) => {
                return Err(Error::UnsafePath(format!(
                    "{}: exists and is not a directory",
                    p.display()
                )));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => match fs::create_dir(&p) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    if !fs::symlink_metadata(&p)?.file_type().is_dir() {
                        return Err(Error::UnsafePath(format!(
                            "{}: raced to a non-directory",
                            p.display()
                        )));
                    }
                }
                Err(e) => return Err(e.into()),
            },
            Err(e) => return Err(e.into()),
        }
        made.insert(p.clone());
    }
    Ok(())
}

/// Create a regular file, replacing an existing regular file; never follows a symlink
/// (`create_new` fails on any existing path, including a dangling link).
fn create_file(p: &Path) -> Result<File> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_file() => fs::remove_file(p)?,
        Ok(_) => {
            return Err(Error::UnsafePath(format!(
                "{}: exists and is not a regular file",
                p.display()
            )));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(p)?)
}

/// FILETIME (100 ns ticks since 1601-01-01) -> SystemTime.
pub fn filetime_to_system(ft: u64) -> Option<SystemTime> {
    const EPOCH_DIFF: u64 = 116_444_736_000_000_000;
    let since = ft.checked_sub(EPOCH_DIFF)?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::new(
        since / 10_000_000,
        ((since % 10_000_000) * 100) as u32,
    ))
}

fn set_mtime(f: &File, ft: Option<u64>) {
    if let Some(t) = ft.and_then(filetime_to_system) {
        let _ = f.set_modified(t);
    }
}

#[cfg(test)]
mod vector_tests;
