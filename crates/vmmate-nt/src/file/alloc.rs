// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! `FileAllocationInformation` (`NtSetInformationFile`, so `SetFileInformationByHandle(
//! FileAllocationInfo)`), engine patch `engine/patches-arm64ec/0067`.
//!
//! Wine answers the class with `STATUS_NOT_IMPLEMENTED` (and kernelbase never asks ntdll:
//! `ERROR_CALL_NOT_IMPLEMENTED`). .NET 6 and later preallocate every file `File.WriteAllBytes`
//! and `File.WriteAllText` create (`preallocationSize` = the data's length) and turn any failure
//! into an `IOException` after deleting the file, so a .NET program cannot save under Wine: the
//! Black Myth: Wukong benchmark's C# layer reports `UsharpCrash` and stops at "An issue occurred
//! while running the game" when it writes its first save archive.
//!
//! Semantics (MS-FSA 2.1.5.14.1, FileAllocationInformation), on the descriptor ntdll got for
//! `FILE_WRITE_DATA` (no write access: `STATUS_ACCESS_DENIED` before this module is asked):
//! - a negative size, a directory or anything that is not a regular file:
//!   `STATUS_INVALID_PARAMETER`;
//! - a size below the end of file: the file is truncated to it ([`VMM_ALLOC_TRUNCATE`]: ntdll sends
//!   the wineserver's `set_fd_eof_info`, so its access and mapped-section checks apply as for
//!   `FileEndOfFileInformation`);
//! - otherwise the end of file stays and the space is reserved as a hint: `F_PREALLOCATE`
//!   (contiguous first, then any), `fallocate(FALLOC_FL_KEEP_SIZE)` on Linux. A full disk or a
//!   size past the file system's limit is `STATUS_DISK_FULL`, as on Windows; any other failure
//!   (a file system without preallocation) still succeeds, since the allocation is only a hint
//!   and nothing about the file changed.
//!
//! Switch: `VMMATE_NT_OFF=alloc_info` (and with it `VMMATE_NT_FILE=0`, `VMMATE_NT=0`) gives
//! [`VMM_ALLOC_OFF`]: ntdll answers as Wine's ntdll did (FIXME, `STATUS_NOT_IMPLEMENTED`), after its length
//! and `FILE_WRITE_DATA` checks. kernelbase routes the class to ntdll even then, so
//! `SetFileInformationByHandle` fails with `ERROR_INVALID_FUNCTION`, not Wine's `ERROR_CALL_NOT_IMPLEMENTED`.

use core::sync::atomic::{AtomicU32, Ordering};

/// The feature is off: ntdll answers `STATUS_NOT_IMPLEMENTED` as Wine's ntdll does.
pub const VMM_ALLOC_OFF: u32 = 0xffff_ffff;
/// ntdll truncates the file to the asked size through the wineserver (`set_fd_eof_info`).
pub const VMM_ALLOC_TRUNCATE: u32 = 0xffff_fffe;

pub const STATUS_SUCCESS: u32 = 0;
pub const STATUS_INVALID_PARAMETER: u32 = 0xC000_000D;
pub const STATUS_DISK_FULL: u32 = 0xC000_007F;

/// What a call does, from the asked size and the file's state (pure, for the tests).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Plan {
    Invalid,
    Truncate,
    /// Nothing to reserve: the file already holds at least this much.
    Keep,
    /// Reserve this many bytes past the space the file holds now.
    Reserve(u64),
}

/// The plan for `size` on a file that is (or is not) a regular file, with `eof` bytes of data
/// and `held` bytes of space allocated.
pub fn plan(size: i64, regular: bool, eof: u64, held: u64) -> Plan {
    let Ok(size) = u64::try_from(size) else {
        return Plan::Invalid;
    };
    if !regular {
        return Plan::Invalid;
    }
    if size < eof {
        return Plan::Truncate;
    }
    if size <= held {
        Plan::Keep
    } else {
        Plan::Reserve(size - held)
    }
}

/// The status of a failed reservation: a full disk or a size past the file system's limit is
/// `STATUS_DISK_FULL`; anything else is ignored (the allocation is a hint).
pub fn reserve_failure(errno: i32) -> u32 {
    if errno == libc::ENOSPC || errno == libc::EFBIG {
        STATUS_DISK_FULL
    } else {
        STATUS_SUCCESS
    }
}

const OFF: u32 = 1;
const ON: u32 = 2;
static STATE: AtomicU32 = AtomicU32::new(0);

fn enabled() -> bool {
    match STATE.load(Ordering::Relaxed) {
        ON => true,
        OFF => false,
        _ => {
            let on = crate::config().routes_to_rust(b"alloc_info", crate::family::Family::File);
            STATE.store(if on { ON } else { OFF }, Ordering::Relaxed);
            on
        }
    }
}

/// Reserves `len` more bytes past the space `fd` holds (`held`), keeping its end of file; 0 or
/// the errno of the last attempt.
#[cfg(target_os = "macos")]
fn reserve(fd: i32, _held: u64, len: u64) -> i32 {
    let len = i64::try_from(len).unwrap_or(i64::MAX);
    for flags in [
        libc::F_ALLOCATECONTIG | libc::F_ALLOCATEALL,
        libc::F_ALLOCATEALL,
    ] {
        let mut fs = libc::fstore_t {
            fst_flags: flags,
            fst_posmode: libc::F_PEOFPOSMODE,
            fst_offset: 0,
            fst_length: len,
            fst_bytesalloc: 0,
        };
        // SAFETY: F_PREALLOCATE reads and writes the fstore_t `fs`, a live local; a bad fd fails.
        if unsafe { libc::fcntl(fd, libc::F_PREALLOCATE, &mut fs) } == 0 {
            return 0;
        }
    }
    crate::host::errno()
}

#[cfg(target_os = "linux")]
fn reserve(fd: i32, held: u64, len: u64) -> i32 {
    let (Ok(off), Ok(len)) = (i64::try_from(held), i64::try_from(len)) else {
        return libc::EFBIG;
    };
    // SAFETY: fallocate takes no pointer; a bad fd fails. KEEP_SIZE leaves the end of file alone.
    if unsafe { libc::fallocate(fd, libc::FALLOC_FL_KEEP_SIZE, off, len) } == 0 {
        0
    } else {
        crate::host::errno()
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn reserve(_fd: i32, _held: u64, _len: u64) -> i32 {
    0
}

/// The answer for `fd` (any descriptor) and an asked allocation size, without the switch.
pub fn set_allocation(fd: i32, size: i64) -> u32 {
    // SAFETY: libc::stat is plain C data; all-zero is a valid value.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: `st` is a live local stat buffer; fstat only writes into it (a bad fd just fails).
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return STATUS_INVALID_PARAMETER;
    }
    let regular = st.st_mode & libc::S_IFMT == libc::S_IFREG;
    let eof = u64::try_from(st.st_size).unwrap_or(0);
    let held = u64::try_from(st.st_blocks).unwrap_or(0).saturating_mul(512);
    match plan(size, regular, eof, held) {
        Plan::Invalid => STATUS_INVALID_PARAMETER,
        Plan::Truncate => VMM_ALLOC_TRUNCATE,
        Plan::Keep => STATUS_SUCCESS,
        Plan::Reserve(len) => match reserve(fd, held, len) {
            0 => STATUS_SUCCESS,
            e => reserve_failure(e),
        },
    }
}

/// `NtSetInformationFile(FileAllocationInformation)` on the descriptor ntdll got for
/// `FILE_WRITE_DATA`: an NTSTATUS, [`VMM_ALLOC_TRUNCATE`] (ntdll truncates to `size` through the
/// wineserver) or [`VMM_ALLOC_OFF`] (`alloc_info` is off).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_file_allocation(fd: i32, size: i64) -> u32 {
    if !enabled() {
        return VMM_ALLOC_OFF;
    }
    set_allocation(fd, size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::fd::AsRawFd;

    #[test]
    fn plans_follow_ms_fsa() {
        assert_eq!(plan(-1, true, 0, 0), Plan::Invalid);
        assert_eq!(plan(i64::MIN, true, 10, 4096), Plan::Invalid);
        assert_eq!(plan(100, false, 0, 0), Plan::Invalid);
        assert_eq!(plan(0, false, 0, 0), Plan::Invalid);
        assert_eq!(plan(5, true, 10, 4096), Plan::Truncate);
        assert_eq!(plan(0, true, 1, 4096), Plan::Truncate);
        assert_eq!(plan(10, true, 10, 4096), Plan::Keep);
        assert_eq!(plan(4096, true, 10, 4096), Plan::Keep);
        assert_eq!(plan(0, true, 0, 0), Plan::Keep);
        assert_eq!(plan(4097, true, 10, 4096), Plan::Reserve(1));
        assert_eq!(plan(1 << 20, true, 0, 0), Plan::Reserve(1 << 20));
        assert_eq!(plan(i64::MAX, true, 0, 0), Plan::Reserve(i64::MAX as u64));
    }

    #[test]
    fn only_a_full_disk_fails_a_reservation() {
        assert_eq!(reserve_failure(libc::ENOSPC), STATUS_DISK_FULL);
        assert_eq!(reserve_failure(libc::EFBIG), STATUS_DISK_FULL);
        assert_eq!(reserve_failure(libc::ENOTSUP), STATUS_SUCCESS);
        assert_eq!(reserve_failure(libc::EINVAL), STATUS_SUCCESS);
        assert_eq!(reserve_failure(0), STATUS_SUCCESS);
    }

    fn temp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-alloc-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&d);
        d
    }

    #[test]
    fn a_reservation_keeps_the_end_of_file_and_holds_the_space() {
        let p = temp("grow");
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&p)
            .unwrap();
        f.write_all(b"hello").unwrap();
        assert_eq!(set_allocation(f.as_raw_fd(), 1 << 20), STATUS_SUCCESS);
        let m = f.metadata().unwrap();
        assert_eq!(m.len(), 5, "the end of file stays");
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::MetadataExt;
            assert!(
                m.blocks() * 512 >= 1 << 20,
                "{} bytes held",
                m.blocks() * 512
            );
        }
        f.write_all(b" world").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"hello world");
        assert_eq!(
            set_allocation(f.as_raw_fd(), 5),
            VMM_ALLOC_TRUNCATE,
            "below the end of file"
        );
        assert_eq!(
            set_allocation(f.as_raw_fd(), 11),
            STATUS_SUCCESS,
            "at the end of file"
        );
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn what_is_not_a_regular_file_is_refused() {
        let f = std::fs::File::open(std::env::temp_dir()).unwrap();
        assert_eq!(set_allocation(f.as_raw_fd(), 0), STATUS_INVALID_PARAMETER);
        assert_eq!(set_allocation(-1, 0), STATUS_INVALID_PARAMETER);
        let p = temp("neg");
        let f = std::fs::File::create(&p).unwrap();
        assert_eq!(set_allocation(f.as_raw_fd(), -1), STATUS_INVALID_PARAMETER);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn a_huge_size_is_a_full_disk() {
        let p = temp("huge");
        let f = std::fs::File::create(&p).unwrap();
        assert_eq!(set_allocation(f.as_raw_fd(), i64::MAX), STATUS_DISK_FULL);
        assert_eq!(f.metadata().unwrap().len(), 0);
        let _ = std::fs::remove_file(&p);
    }
}
