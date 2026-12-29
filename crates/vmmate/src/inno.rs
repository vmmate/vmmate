//! Which host an Inno Setup installer needs (compat-v1 2026-10-29).
//!
//! An Inno Setup installer reads the native machine with `IsWow64Process2` and compares its
//! `ArchitecturesAllowed` / `ArchitecturesInstallIn64BitMode` with it. Windows 11 on ARM and
//! vmmate's native engine answer ARM64; an installer that names only `x64` or `x64os` (VS Code,
//! Pinta, XnView MP), or any Inno Setup before 6.3 that names `x64` (Stellarium, Greenshot),
//! then stops at once ("This program does not support the version of Windows your computer is
//! running", exit 1), on Windows on ARM as here. Its x64 program would run fine (x64 code runs
//! through the emulator). This module reads the installer's own rules from its compressed setup
//! header and says when the install needs an x64 host: the controller then sets
//! `VMMATE_HOST_MACHINE=x64` for that run (engine patch 0189, inst-v1 lane patch 0001 before the merge: `IsWow64Process2` answers AMD64,
//! as x64 Windows does). An installer that admits ARM64 (`x64compatible`, `arm64`) keeps the
//! native answer, so a multi-architecture installer still installs its ARM64 build.
//!
//! Format (Inno Setup 5.1.5 to 7.0): the loader's offset table (`rDlPtS…`, version 1: 32-bit
//! fields, version 2: 64-bit offsets) gives the setup-0 offset; there a 64-byte ID ("Inno Setup
//! Setup Data (6.4.3)"), from 6.5 a CRC-checked 49-byte encryption header, then the header block:
//! CRC32, stored size (32-bit, 64-bit from 6.7), a compressed flag, and the data in 4096-byte
//! chunks each led by its CRC32. Compressed data is raw LZMA (5 property bytes). The header
//! starts with its strings (32-bit byte length + UTF-16LE text); from 6.3 the 31st and 32nd are
//! `ArchitecturesAllowed` and `ArchitecturesInstallIn64BitMode`, boolean expressions.
//! Anything unexpected gives `None` (the native answer).

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use vmmate_7z::crc32::crc32;

/// The host machine an installer is run for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Host {
    /// The native answer (ARM64 on the native engine).
    Native,
    /// AMD64, as x64 Windows answers (`VMMATE_HOST_MACHINE=x64`).
    X64,
}

/// What an Inno Setup installer says about architectures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    /// The setup data version (6, 4, 3).
    pub version: (u32, u32, u32),
    /// `ArchitecturesAllowed` and `ArchitecturesInstallIn64BitMode` (6.3 and later).
    pub allowed: Option<String>,
    pub in64: Option<String>,
    pub host: Host,
    /// Why, in a few words (for the run record).
    pub why: &'static str,
}

/// The environment variable engine patch 0189 (inst-v1 lane patch 0001 before the merge) reads.
pub const HOST_ENV: &str = "VMMATE_HOST_MACHINE";

const TABLE_MAGIC: &[u8] = b"rDlPtS\xcd\xe6\xd7\x7b\x0b\x2a";
const ID_PREFIX: &[u8] = b"Inno Setup Setup Data (";
/// The loader (and its offset table) lies within its first few MiB.
const LOADER_SCAN: usize = 4 << 20;
/// Compressed header bytes read, and decompressed header bytes parsed, at most.
const MAX_STORED: usize = 1 << 20;
const MAX_HEADER: usize = 1 << 20;

/// Probe an installer file. `None`: not an Inno Setup installer, or one this cannot read.
pub fn probe(path: &Path) -> Option<Probe> {
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    probe_file(f)
}

/// Probe `rel` (a relative path, `..` refused) under the directory `root` (an environment's
/// drive_c) without following a symbolic link in any component below `root`: a guest-made
/// link to a host file or a FIFO is never opened or read. Only a regular file is read.
pub fn probe_under(root: &Path, rel: &Path) -> Option<Probe> {
    probe_file(open_under(root, rel)?)
}

/// Open `rel` (a relative path, `..` refused) under the directory `root` read-only without
/// following a symbolic link in any component below `root` (non-blocking, no controlling
/// terminal: a FIFO or device opens but is never waited on; callers check for a regular file).
pub fn open_under(root: &Path, rel: &Path) -> Option<File> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;
    let parts: Vec<&std::ffi::OsStr> = rel
        .components()
        .map(|c| match c {
            Component::Normal(p) => Some(p),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let (last, dirs) = parts.split_last()?;
    let open_at = |dir: Option<&OwnedFd>, name: &[u8], flags: libc::c_int| -> Option<OwnedFd> {
        let c = std::ffi::CString::new(name).ok()?;
        let base = dir.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd);
        // SAFETY: c is NUL-terminated; base is AT_FDCWD or a directory fd this function owns.
        let fd = unsafe { libc::openat(base, c.as_ptr(), flags | libc::O_CLOEXEC) };
        // SAFETY: a successful openat returns a new fd that nothing else owns.
        (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
    };
    // the root itself may sit behind links (/var -> /private/var); nothing below it may
    let mut dir = open_at(
        None,
        root.as_os_str().as_bytes(),
        libc::O_RDONLY | libc::O_DIRECTORY,
    )?;
    for d in dirs {
        dir = open_at(
            Some(&dir),
            d.as_bytes(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        )?;
    }
    let fd = open_at(
        Some(&dir),
        last.as_bytes(),
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY,
    )?;
    Some(File::from(fd))
}

/// Probe an open file: a regular file only (a FIFO or device is never read); every read bounded.
fn probe_file(mut f: File) -> Option<Probe> {
    let meta = f.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let len = meta.len();
    // Inno Setup's loader is a Delphi program: its section table (in the first KiB) names
    // `.itext`. Any other program costs one 4 KiB read.
    let mut pe = Vec::new();
    (&mut f).take(4096).read_to_end(&mut pe).ok()?;
    if !pe.starts_with(b"MZ") || find(&pe, b".itext\0").is_none() {
        return None;
    }
    f.seek(SeekFrom::Start(0)).ok()?;
    let mut head = Vec::new();
    (&mut f)
        .take(LOADER_SCAN as u64)
        .read_to_end(&mut head)
        .ok()?;
    let t = find(&head, TABLE_MAGIC)?;
    let off0 = setup0_offset(&head[t..])?;
    if off0 >= len {
        return None;
    }
    f.seek(SeekFrom::Start(off0)).ok()?;
    let mut block = Vec::new();
    f.take((64 + 53 + 13 + MAX_STORED) as u64)
        .read_to_end(&mut block)
        .ok()?;
    probe_setup0(&block)
}

/// The setup-0 offset from the loader's offset table (starting at its magic).
fn setup0_offset(t: &[u8]) -> Option<u64> {
    let ver = u32le(t, 12)?;
    match ver {
        // TotalSize, OffsetEXE, UncompressedSizeEXE, CRCEXE, Offset0, Offset1, TableCRC
        1 => u32le(t, 16 + 4 * 4).map(u64::from),
        // TotalSize, OffsetEXE (64-bit), UncompressedSizeEXE, CRCEXE (32-bit), Offset0 (64-bit)
        2 => u64le(t, 16 + 8 + 8 + 4 + 4),
        _ => None,
    }
}

/// Probe from the bytes at setup-0 (the ID first).
pub fn probe_setup0(b: &[u8]) -> Option<Probe> {
    let id = b.get(..64)?;
    if !id.starts_with(ID_PREFIX) {
        return None;
    }
    let version = parse_version(&id[ID_PREFIX.len()..])?;
    let unicode = version.0 >= 6 || find(id, b"(u)").is_some();
    let header = header_bytes(b, 64)?;
    if version < (6, 3, 0) {
        // 6.0 to 6.2: the rules are processor-architecture sets in the header's binary part
        if version >= (6, 0, 0)
            && unicode
            && let Some((a, b)) = arch_sets_6_0(&header)
        {
            let (host, why) = decide_sets(a, b);
            return Some(Probe {
                version,
                allowed: Some(set_names(a)),
                in64: Some(set_names(b)),
                host,
                why,
            });
        }
        // older (no arm64 in the rules) or unreadable: the exact processor architecture
        // (`x64` = an x64 host); an installer without a rule installs the same either way
        return Some(Probe {
            version,
            allowed: None,
            in64: None,
            host: Host::X64,
            why: "Inno Setup before 6.3 checks the exact processor architecture",
        });
    }
    if !unicode {
        return None;
    }
    let strings = header_strings(&header, 32)?;
    let (allowed, in64) = (strings[30].clone(), strings[31].clone());
    let (host, why) = decide(&allowed, &in64)?;
    Some(Probe {
        version,
        allowed: Some(allowed),
        in64: Some(in64),
        host,
        why,
    })
}

/// The decision for 6.3+ rules: x64 only when the installer refuses the native ARM64 answer (or
/// would install in 32-bit mode there) and accepts an x64 host.
fn decide(allowed: &str, in64: &str) -> Option<(Host, &'static str)> {
    let a = eval(allowed, Host::Native)?;
    let b = eval(allowed, Host::X64)?;
    if !a && b {
        return Some((
            Host::X64,
            "ArchitecturesAllowed admits an x64 host, not ARM64",
        ));
    }
    if a && b && !in64.trim().is_empty() && !eval(in64, Host::Native)? && eval(in64, Host::X64)? {
        return Some((
            Host::X64,
            "ArchitecturesInstallIn64BitMode admits an x64 host, not ARM64",
        ));
    }
    Some((Host::Native, "the native machine is admitted"))
}

/// Architecture set bits (Delphi `set of TSetupProcessorArchitecture`: paUnknown, paX86, paX64,
/// paArm32 (paIA64 before 6.0), paArm64).
const SET_X86: u8 = 1 << 1;
const SET_X64: u8 = 1 << 2;
const SET_ARM32: u8 = 1 << 3;
const SET_ARM64: u8 = 1 << 4;

/// `ArchitecturesAllowed` and `ArchitecturesInstallIn64BitMode` of a 6.0-6.2 (Unicode) header:
/// 30 strings and 4 AnsiStrings, then 16 entry counts, MinVersion and OnlyBelowVersion (10 bytes
/// each), BackColor and BackColor2, WizardStyle, WizardSizePercentX/Y, WizardImageAlphaFormat, PasswordHash (SHA-1),
/// PasswordSalt, ExtraDiskSpaceRequired, SlicesPerDisk, then seven one-byte enums/sets
/// (UninstallLogMode .. CompressMethod) and the two sets (an empty set: no rule). Checked for
/// sane neighbours (a slice count, enum values in range, set bits that exist); anything else
/// gives `None`. Layout checked on the cached 6.0.0 and 6.1.0 installers (Stellarium: x64/x64,
/// Greenshot: none/x64, Unigine Heaven and Valley: none/none).
fn arch_sets_6_0(h: &[u8]) -> Option<(u8, u8)> {
    let mut q = 0usize;
    for _ in 0..34 {
        let len = u32le(h, q)? as usize;
        q = q.checked_add(4)?.checked_add(len)?;
    }
    q += 16 * 4 + 2 * 10 + 2 * 4 + 1 + 2 * 4 + 1 + 20 + 8 + 8;
    let slices = u32le(h, q)?;
    q += 4;
    let enums = h.get(q..q + 9)?;
    // UninstallLogMode, DirExistsWarning, PrivilegesRequired, (overrides set), ShowLanguageDialog,
    // LanguageDetectionMethod, CompressMethod
    let limits = [2u8, 2, 3, 0xff, 2, 2, 4];
    let (a, b) = (enums[7], enums[8]);
    let valid = SET_X86 | SET_X64 | SET_ARM32 | SET_ARM64;
    ((1..=1000).contains(&slices)
        && enums.iter().zip(limits).all(|(v, l)| *v <= l)
        && a & !valid == 0
        && b & !valid == 0)
        .then_some((a, b))
}

/// The 6.3 decision on sets (an empty set: no rule).
fn decide_sets(a: u8, b: u8) -> (Host, &'static str) {
    let native = a == 0 || a & SET_ARM64 != 0;
    let x64 = a == 0 || a & SET_X64 != 0;
    if !native && x64 {
        return (
            Host::X64,
            "ArchitecturesAllowed admits an x64 host, not ARM64",
        );
    }
    if native && x64 && b != 0 && b & SET_ARM64 == 0 && b & SET_X64 != 0 {
        return (
            Host::X64,
            "ArchitecturesInstallIn64BitMode admits an x64 host, not ARM64",
        );
    }
    (Host::Native, "the native machine is admitted")
}

fn set_names(s: u8) -> String {
    [
        (SET_X86, "x86"),
        (SET_X64, "x64"),
        (SET_ARM32, "arm32"),
        (SET_ARM64, "arm64"),
    ]
    .iter()
    .filter(|(b, _)| s & b != 0)
    .map(|(_, n)| *n)
    .collect::<Vec<_>>()
    .join(" ")
}

fn parse_version(s: &[u8]) -> Option<(u32, u32, u32)> {
    let end = s.iter().position(|&c| c == b')')?;
    let mut it = std::str::from_utf8(&s[..end])
        .ok()?
        .split('.')
        .map(|p| p.trim().parse::<u32>());
    let a = it.next()?.ok()?;
    let b = it.next()?.ok()?;
    let c = it.next().unwrap_or(Ok(0)).ok()?;
    Some((a, b, c))
}

/// The header block after the ID at `p`: CRC-checked chunks, decompressed (a prefix).
fn header_bytes(b: &[u8], mut p: usize) -> Option<Vec<u8>> {
    let (size, compressed, data) = match block_header(b, p) {
        Some(h) => h,
        None => {
            // 6.5+: a CRC-checked encryption header first
            let crc = u32le(b, p)?;
            if crc32(b.get(p + 4..p + 53)?) != crc {
                return None;
            }
            p += 53;
            block_header(b, p)?
        }
    };
    let end = data.checked_add(usize::try_from(size).ok()?)?.min(b.len());
    let mut stored = Vec::new();
    let mut q = data;
    while q + 4 < end && stored.len() < MAX_STORED {
        let n = (end - q - 4).min(4096);
        let chunk = &b[q + 4..q + 4 + n];
        if crc32(chunk) != u32le(b, q)? {
            return None;
        }
        stored.extend_from_slice(chunk);
        q += 4 + n;
    }
    if !compressed {
        stored.truncate(MAX_HEADER);
        return Some(stored);
    }
    if stored.len() < 5 {
        return None;
    }
    vmmate_7z::lzma_raw_prefix(&stored[5..], &stored[..5], MAX_HEADER).ok()
}

/// A block header at `p`: (stored size, compressed, data offset), its CRC checked (64-bit size
/// from 6.7, 32-bit before).
fn block_header(b: &[u8], p: usize) -> Option<(u64, bool, usize)> {
    let crc = u32le(b, p)?;
    if crc32(b.get(p + 4..p + 13)?) == crc {
        return Some((u64le(b, p + 4)?, *b.get(p + 12)? != 0, p + 13));
    }
    if crc32(b.get(p + 4..p + 9)?) == crc {
        return Some((u64::from(u32le(b, p + 4)?), *b.get(p + 8)? != 0, p + 9));
    }
    None
}

/// The header's first `n` strings (UTF-16LE with a 32-bit byte length).
fn header_strings(h: &[u8], n: usize) -> Option<Vec<String>> {
    let mut out = Vec::with_capacity(n);
    let mut q = 0usize;
    for _ in 0..n {
        let len = u32le(h, q)? as usize;
        let s = h.get(q + 4..q.checked_add(4)?.checked_add(len)?)?;
        if !len.is_multiple_of(2) {
            return None;
        }
        let w: Vec<u16> = s
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        out.push(String::from_utf16(&w).ok()?);
        q += 4 + len;
    }
    // the application's name comes first
    (!out[0].is_empty()).then_some(out)
}

/// Inno Setup's architecture expression (`x64compatible and not arm64`, `x64os arm64`: names
/// side by side are joined by `or`) on `host`. `None`: not an architecture expression, or one
/// longer than [`MAX_TOKENS`] tokens or nested deeper than [`MAX_DEPTH`] (the header is the
/// installer's, so a crafted one must not exhaust the controller's stack).
pub fn eval(expr: &str, host: Host) -> Option<bool> {
    let toks = tokens(expr)?;
    if toks.is_empty() {
        return Some(true);
    }
    let mut p = Parser {
        toks,
        i: 0,
        host,
        depth: 0,
    };
    let v = p.or()?;
    (p.i == p.toks.len()).then_some(v)
}

/// Tokens an expression may have, and how deep `not` and parentheses may nest. Real rules have
/// a handful of tokens (`x64compatible and not arm64`: 4).
pub const MAX_TOKENS: usize = 256;
pub const MAX_DEPTH: usize = 64;

fn tokens(s: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in s.chars() {
        if out.len() > MAX_TOKENS || cur.len() > 64 {
            return None;
        }
        if c.is_ascii_alphanumeric() {
            cur.push(c.to_ascii_lowercase());
            continue;
        }
        if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
        match c {
            '(' | ')' => out.push(c.to_string()),
            c if c.is_whitespace() => {}
            _ => return None,
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    (out.len() <= MAX_TOKENS).then_some(out)
}

struct Parser {
    toks: Vec<String>,
    i: usize,
    host: Host,
    /// `not` and `(` levels entered (bounded by MAX_DEPTH).
    depth: usize,
}

impl Parser {
    fn peek(&self) -> Option<&str> {
        self.toks.get(self.i).map(String::as_str)
    }

    fn or(&mut self) -> Option<bool> {
        let mut v = self.and()?;
        loop {
            match self.peek() {
                Some("or") => {
                    self.i += 1;
                    v |= self.and()?;
                }
                // names side by side: or
                Some(t) if t != ")" && t != "and" => v |= self.and()?,
                _ => return Some(v),
            }
        }
    }

    fn and(&mut self) -> Option<bool> {
        let mut v = self.not()?;
        while self.peek() == Some("and") {
            self.i += 1;
            v &= self.not()?;
        }
        Some(v)
    }

    fn not(&mut self) -> Option<bool> {
        let t = self.peek()?.to_string();
        self.i += 1;
        match t.as_str() {
            "not" | "(" => {
                if self.depth >= MAX_DEPTH {
                    return None;
                }
                self.depth += 1;
                let v = if t == "not" {
                    self.not().map(|v| !v)
                } else {
                    self.or()
                        .filter(|_| self.peek() == Some(")"))
                        .inspect(|_| self.i += 1)
                };
                self.depth -= 1;
                v
            }
            name => ident(name, self.host),
        }
    }
}

/// An architecture identifier on `host`: ARM64 with x64 emulation (Windows 11 on ARM, vmmate
/// native) or x64.
fn ident(name: &str, host: Host) -> Option<bool> {
    let arm = host == Host::Native;
    Some(match name {
        "x86" | "x86os" => false,
        "x86compatible" | "win64" => true,
        "x64" | "x64os" => !arm,
        "x64compatible" => true,
        "arm64" => arm,
        "arm32compatible" => arm,
        "ia64" => false,
        _ => return None,
    })
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn u32le(b: &[u8], p: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(p..p + 4)?.try_into().ok()?))
}

fn u64le(b: &[u8], p: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(p..p + 8)?.try_into().ok()?))
}

#[cfg(test)]
mod tests;
