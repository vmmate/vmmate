//! The code directory hash (cdhash) of a Mach-O executable, for the relay's wineserver pin:
//! a process that runs its own binary and then puts a hard link to the engine's
//! wineserver at its path passes a check of the path's inode, but the kernel's cdhash of the code
//! it runs (`csops_audittoken`, CS_OPS_CDHASH) is still its own binary's.
//!
//! The parser is portable (Linux runs its tests): the slices of `cputype` in a thin or fat file,
//! each slice's LC_CODE_SIGNATURE super blob, and every code directory in it (the primary one and
//! the alternates). The cdhash of one is its hash, by its own hash type, cut to 20 bytes; the
//! kernel reports the one of the code directory it chose, so the pin keeps every code directory's
//! (all of them describe the same file). The hashing is macOS's CommonCrypto.

/// Bytes of a cdhash (CS_CDHASH_LEN).
pub const CDHASH_LEN: usize = 20;
pub const CPU_TYPE_X86_64: u32 = 0x0100_0007;
pub const CPU_TYPE_ARM64: u32 = 0x0100_000c;
pub const CS_HASHTYPE_SHA1: u8 = 1;
pub const CS_HASHTYPE_SHA256: u8 = 2;
pub const CS_HASHTYPE_SHA256_TRUNCATED: u8 = 3;
pub const CS_HASHTYPE_SHA384: u8 = 4;
/// sys/codesign.h: a process's code signing status (CS_OPS_STATUS) and a code directory's flags
/// share these bits. Valid: every page the kernel checked matched.
pub const CS_VALID: u32 = 0x0000_0001;
/// The hardened runtime (`codesign --options runtime`): dyld ignores DYLD_* variables and maps
/// only libraries the binary's entitlements allow.
pub const CS_RUNTIME: u32 = 0x0001_0000;
/// A debugger or a task-port holder may have changed the process's code (status only).
pub const CS_DEBUGGED: u32 = 0x1000_0000;

const FAT_MAGIC: u32 = 0xcafe_babe;
const FAT_MAGIC_64: u32 = 0xcafe_babf;
const MH_MAGIC_64: u32 = 0xfeed_facf;
const LC_CODE_SIGNATURE: u32 = 0x1d;
const CSMAGIC_EMBEDDED_SIGNATURE: u32 = 0xfade_0cc0;
const CSMAGIC_CODEDIRECTORY: u32 = 0xfade_0c02;
const CSSLOT_CODEDIRECTORY: u32 = 0;
const CSSLOT_ALTERNATE_CODEDIRECTORIES: u32 = 0x1000;
const CSSLOT_ALTERNATE_CODEDIRECTORY_MAX: u32 = 5;
/// A code directory's header up to its hash type byte (offset 37).
const CD_MIN: usize = 38;
/// At most this many fat slices, load commands, super blob entries.
const MAX_ITEMS: u32 = 4096;

/// The cputype of the running process's architecture.
pub fn host_cputype() -> u32 {
    if cfg!(target_arch = "aarch64") {
        CPU_TYPE_ARM64
    } else {
        CPU_TYPE_X86_64
    }
}

fn be32(b: &[u8], off: usize) -> Option<u32> {
    let x = b.get(off..off.checked_add(4)?)?;
    Some(u32::from_be_bytes([x[0], x[1], x[2], x[3]]))
}

fn le32(b: &[u8], off: usize) -> Option<u32> {
    be32(b, off).map(u32::swap_bytes)
}

fn be64(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from(be32(b, off)?) << 32 | u64::from(be32(b, off.checked_add(4)?)?))
}

fn range(b: &[u8], off: u64, len: u64) -> Option<&[u8]> {
    let off = usize::try_from(off).ok()?;
    let end = off.checked_add(usize::try_from(len).ok()?)?;
    b.get(off..end)
}

/// The 64-bit Mach-O slices of `file` for `cputype` (any subtype): the file itself when thin.
pub fn slices(file: &[u8], cputype: u32) -> Vec<&[u8]> {
    let thin = |s: &[u8]| le32(s, 0) == Some(MH_MAGIC_64) && le32(s, 4) == Some(cputype);
    let (entry, wide) = match be32(file, 0) {
        Some(FAT_MAGIC) => (20, false),
        Some(FAT_MAGIC_64) => (32, true),
        _ => return if thin(file) { vec![file] } else { Vec::new() },
    };
    let n = be32(file, 4).unwrap_or(0).min(MAX_ITEMS) as usize;
    (0..n)
        .filter_map(|i| {
            let at = 8 + i * entry;
            if be32(file, at)? != cputype {
                return None;
            }
            let (off, size) = if wide {
                (be64(file, at + 8)?, be64(file, at + 16)?)
            } else {
                (
                    u64::from(be32(file, at + 8)?),
                    u64::from(be32(file, at + 12)?),
                )
            };
            range(file, off, size).filter(|s| thin(s))
        })
        .collect()
}

/// Every code directory (hash type, blob) of a thin 64-bit slice's embedded signature; empty when
/// it has none or any length in the way is out of bounds.
pub fn code_directories(slice: &[u8]) -> Vec<(u8, &[u8])> {
    signature(slice).map_or_else(Vec::new, |sig| {
        let count = be32(sig, 8).unwrap_or(0).min(MAX_ITEMS) as usize;
        (0..count)
            .filter_map(|i| {
                let slot = be32(sig, 12 + 8 * i)?;
                let alt = slot.wrapping_sub(CSSLOT_ALTERNATE_CODEDIRECTORIES);
                if slot != CSSLOT_CODEDIRECTORY && alt >= CSSLOT_ALTERNATE_CODEDIRECTORY_MAX {
                    return None;
                }
                let blob = sig.get(be32(sig, 16 + 8 * i)? as usize..)?;
                if be32(blob, 0)? != CSMAGIC_CODEDIRECTORY {
                    return None;
                }
                let cd = blob.get(..be32(blob, 4)? as usize)?;
                (cd.len() >= CD_MIN).then(|| (cd[37], cd))
            })
            .collect()
    })
}

/// The flags of a code directory from [`code_directories`] (CS_RUNTIME among them).
pub fn flags(cd: &[u8]) -> u32 {
    be32(cd, 12).unwrap_or(0)
}

/// The slice's embedded signature super blob (LC_CODE_SIGNATURE), cut to its own length.
fn signature(slice: &[u8]) -> Option<&[u8]> {
    let ncmds = le32(slice, 16)?.min(MAX_ITEMS);
    let end = 32usize.checked_add(le32(slice, 20)? as usize)?;
    let mut at = 32usize;
    for _ in 0..ncmds {
        let (cmd, size) = (le32(slice, at)?, le32(slice, at + 4)? as usize);
        if size < 8 || at.checked_add(size)? > end {
            return None;
        }
        if cmd == LC_CODE_SIGNATURE {
            let sig = range(
                slice,
                u64::from(le32(slice, at + 8)?),
                u64::from(le32(slice, at + 12)?),
            )?;
            if be32(sig, 0)? != CSMAGIC_EMBEDDED_SIGNATURE {
                return None;
            }
            return sig.get(..be32(sig, 4)? as usize);
        }
        at += size;
    }
    None
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    // CommonCrypto (libSystem)
    fn CC_SHA1(data: *const libc::c_void, len: u32, md: *mut u8) -> *mut u8;
    fn CC_SHA256(data: *const libc::c_void, len: u32, md: *mut u8) -> *mut u8;
    fn CC_SHA384(data: *const libc::c_void, len: u32, md: *mut u8) -> *mut u8;
}

/// The cdhash of one code directory by its hash type; None for an unknown type.
#[cfg(target_os = "macos")]
pub fn cdhash(hash_type: u8, cd: &[u8]) -> Option<[u8; CDHASH_LEN]> {
    let len = u32::try_from(cd.len()).ok()?;
    let mut md = [0u8; 48];
    // SAFETY: cd is readable for len bytes and md writable for the largest digest (48 bytes).
    unsafe {
        match hash_type {
            CS_HASHTYPE_SHA1 => CC_SHA1(cd.as_ptr().cast(), len, md.as_mut_ptr()),
            CS_HASHTYPE_SHA256 | CS_HASHTYPE_SHA256_TRUNCATED => {
                CC_SHA256(cd.as_ptr().cast(), len, md.as_mut_ptr())
            }
            CS_HASHTYPE_SHA384 => CC_SHA384(cd.as_ptr().cast(), len, md.as_mut_ptr()),
            _ => return None,
        };
    }
    let mut out = [0u8; CDHASH_LEN];
    out.copy_from_slice(&md[..CDHASH_LEN]);
    Some(out)
}

/// The largest executable read for its cdhashes.
#[cfg(target_os = "macos")]
const MAX_EXE: u64 = 256 << 20;

/// Every cdhash the kernel may report for a process running the file at `path` on this
/// architecture, each with its code directory's [`flags`]; empty when it has no code signature.
#[cfg(target_os = "macos")]
pub fn file_cdhashes(path: &std::path::Path) -> std::io::Result<Vec<([u8; CDHASH_LEN], u32)>> {
    use std::io::Read;
    let mut b = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_EXE)
        .read_to_end(&mut b)?;
    Ok(slices(&b, host_cputype())
        .into_iter()
        .flat_map(code_directories)
        .filter_map(|(t, cd)| Some((cdhash(t, cd)?, flags(cd))))
        .collect())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A thin 64-bit Mach-O of `cputype` with one load command before LC_CODE_SIGNATURE and a
    /// super blob of `cds` (slot, hash type, filler) code directories.
    pub(crate) fn macho(cputype: u32, cds: &[(u32, u8, &[u8])]) -> Vec<u8> {
        let mut cd_blobs = Vec::new();
        for (_, t, fill) in cds {
            let mut cd = Vec::new();
            cd.extend_from_slice(&CSMAGIC_CODEDIRECTORY.to_be_bytes());
            cd.extend_from_slice(&((CD_MIN + fill.len()) as u32).to_be_bytes());
            cd.resize(37, 0);
            cd.push(*t);
            cd.extend_from_slice(fill);
            cd_blobs.push(cd);
        }
        let mut sig = Vec::new();
        let head = 12 + 8 * cds.len();
        sig.extend_from_slice(&CSMAGIC_EMBEDDED_SIGNATURE.to_be_bytes());
        let total = head + cd_blobs.iter().map(Vec::len).sum::<usize>();
        sig.extend_from_slice(&(total as u32).to_be_bytes());
        sig.extend_from_slice(&(cds.len() as u32).to_be_bytes());
        let mut off = head;
        for ((slot, _, _), b) in cds.iter().zip(&cd_blobs) {
            sig.extend_from_slice(&slot.to_be_bytes());
            sig.extend_from_slice(&(off as u32).to_be_bytes());
            off += b.len();
        }
        for b in &cd_blobs {
            sig.extend_from_slice(b);
        }
        let mut m = Vec::new();
        m.extend_from_slice(&MH_MAGIC_64.to_le_bytes());
        m.extend_from_slice(&cputype.to_le_bytes());
        m.extend_from_slice(&0u32.to_le_bytes());
        m.extend_from_slice(&2u32.to_le_bytes()); // filetype MH_EXECUTE
        m.extend_from_slice(&2u32.to_le_bytes()); // ncmds
        m.extend_from_slice(&(24u32 + 16).to_le_bytes()); // sizeofcmds
        m.extend_from_slice(&[0u8; 8]); // flags, reserved
        // an LC_UUID (0x1b, 24 bytes) first
        m.extend_from_slice(&0x1bu32.to_le_bytes());
        m.extend_from_slice(&24u32.to_le_bytes());
        m.extend_from_slice(&[7u8; 16]);
        let sig_off = 32 + 24 + 16 + 8;
        m.extend_from_slice(&LC_CODE_SIGNATURE.to_le_bytes());
        m.extend_from_slice(&16u32.to_le_bytes());
        m.extend_from_slice(&(sig_off as u32).to_le_bytes());
        m.extend_from_slice(&(sig.len() as u32).to_le_bytes());
        m.extend_from_slice(&[0u8; 8]);
        assert_eq!(m.len(), sig_off);
        m.extend_from_slice(&sig);
        m
    }

    fn fat(slices: &[(u32, &[u8])], wide: bool) -> Vec<u8> {
        let entry = if wide { 32 } else { 20 };
        let mut f = Vec::new();
        f.extend_from_slice(&(if wide { FAT_MAGIC_64 } else { FAT_MAGIC }).to_be_bytes());
        f.extend_from_slice(&(slices.len() as u32).to_be_bytes());
        let mut off = 8 + entry * slices.len();
        for (cpu, s) in slices {
            f.extend_from_slice(&cpu.to_be_bytes());
            f.extend_from_slice(&0u32.to_be_bytes());
            if wide {
                f.extend_from_slice(&(off as u64).to_be_bytes());
                f.extend_from_slice(&(s.len() as u64).to_be_bytes());
                f.extend_from_slice(&[0u8; 8]);
            } else {
                f.extend_from_slice(&(off as u32).to_be_bytes());
                f.extend_from_slice(&(s.len() as u32).to_be_bytes());
                f.extend_from_slice(&0u32.to_be_bytes());
            }
            off += s.len();
        }
        for (_, s) in slices {
            f.extend_from_slice(s);
        }
        f
    }

    #[test]
    fn finds_every_code_directory() {
        let m = macho(
            CPU_TYPE_ARM64,
            &[
                (CSSLOT_CODEDIRECTORY, CS_HASHTYPE_SHA1, b"one"),
                (2, 0, b"requirements, not a code directory"),
                (0x1000, CS_HASHTYPE_SHA256, b"two"),
            ],
        );
        let s = slices(&m, CPU_TYPE_ARM64);
        assert_eq!(s.len(), 1);
        let cds = code_directories(s[0]);
        assert_eq!(
            cds.iter()
                .map(|(t, cd)| (*t, &cd[CD_MIN..]))
                .collect::<Vec<_>>(),
            [
                (CS_HASHTYPE_SHA1, &b"one"[..]),
                (CS_HASHTYPE_SHA256, &b"two"[..])
            ]
        );
        assert!(slices(&m, CPU_TYPE_X86_64).is_empty());
        // fat files, 32- and 64-bit headers: only the slices of the architecture asked for
        let x = macho(CPU_TYPE_X86_64, &[(0, CS_HASHTYPE_SHA256, b"x86")]);
        for wide in [false, true] {
            let f = fat(&[(CPU_TYPE_X86_64, &x), (CPU_TYPE_ARM64, &m)], wide);
            let a = slices(&f, CPU_TYPE_ARM64);
            assert_eq!(a, [&m[..]]);
            assert_eq!(
                code_directories(slices(&f, CPU_TYPE_X86_64)[0])[0].1[CD_MIN..],
                *b"x86"
            );
        }
    }

    #[test]
    fn truncated_and_hostile_files_have_none() {
        let m = macho(CPU_TYPE_ARM64, &[(0, CS_HASHTYPE_SHA256, b"cd")]);
        for cut in 0..m.len() {
            let s = slices(&m[..cut], CPU_TYPE_ARM64);
            assert!(
                s.iter().all(|s| code_directories(s).is_empty()),
                "cut {cut}"
            );
        }
        // a code directory length past the blob, a super blob length past the file, a fat slice
        // past the file, a huge load command count
        let mut bad = m.clone();
        let cd_at = m.len() - (CD_MIN + 2);
        bad[cd_at + 4..cd_at + 8].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(code_directories(&bad).is_empty());
        let f = fat(&[(CPU_TYPE_ARM64, &m)], false);
        let mut badf = f.clone();
        badf[8 + 12..8 + 16].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(slices(&badf, CPU_TYPE_ARM64).is_empty());
        let mut many = m.clone();
        many[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        let _ = code_directories(&many);
        assert!(slices(b"#!/bin/sh\n", CPU_TYPE_ARM64).is_empty());
    }

    #[test]
    fn reads_code_directory_flags() {
        let mut cd = vec![0u8; CD_MIN];
        cd[12..16].copy_from_slice(&(CS_RUNTIME | 0x2).to_be_bytes());
        assert_eq!(flags(&cd), CS_RUNTIME | 0x2);
        assert_eq!(flags(&cd[..14]), 0);
    }

    /// Mac: the cdhash this module computes for the test binary is the kernel's for the running
    /// test process (CS_OPS_CDHASH through csops_audittoken on a socket peer that is ourselves).
    #[cfg(target_os = "macos")]
    #[test]
    fn our_own_cdhash_matches_the_kernels() {
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        let me = crate::relay::peer(&a).unwrap();
        let kernel = crate::relay::peer_cdhash(&me).expect("csops_audittoken CS_OPS_CDHASH");
        let file: Vec<_> = file_cdhashes(&std::env::current_exe().unwrap())
            .unwrap()
            .into_iter()
            .map(|(h, _)| h)
            .collect();
        assert!(!file.is_empty(), "the test binary has no code signature");
        assert!(file.contains(&kernel), "{kernel:02x?} not in {file:02x?}");
    }

    /// Mac (U4): the kernel's CS_OPS_STATUS of this test binary (linker-signed, no hardened
    /// runtime) is valid and not the strong pin's; its code directory flags say the same.
    #[cfg(target_os = "macos")]
    #[test]
    fn our_own_status_is_valid_without_the_runtime() {
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        let me = crate::relay::peer(&a).unwrap();
        let s = crate::relay::peer_cs_status(&me).expect("csops_audittoken CS_OPS_STATUS");
        assert_ne!(s & CS_VALID, 0, "{s:#x}");
        assert_eq!(s & CS_RUNTIME, 0, "{s:#x}");
        assert!(!crate::relay::strong_status(s), "{s:#x}");
        let file = file_cdhashes(&std::env::current_exe().unwrap()).unwrap();
        assert!(file.iter().all(|(_, f)| f & CS_RUNTIME == 0), "{file:x?}");
    }
}
