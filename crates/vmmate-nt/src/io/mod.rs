// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! IO1 (docs/designs/k4-file-io.md, "IO1"): overlapped I/O on plain files. Part a, these
//! counters, changes no behaviour; part b (a pread pool so that such reads run concurrently)
//! waits on what they measure on the Mac (M-IO1).
//!
//! Wine serves an overlapped read of a plain file with an offset as one `pread` in the calling
//! thread (Wine 11.18 dlls/ntdll/unix/file.c:6114-6140, "async I/O doesn't make sense on regular
//! files"), fills the IOSB, signals the event, queues the APC, posts the completion and only then
//! returns STATUS_PENDING (:6276-6281); writes the same (:6581). CrossOver ships that code. So an
//! I/O thread that issues 32 overlapped reads gets queue depth 1 and waits on each, where Windows'
//! I/O manager queues all 32 to the device. These counters say how often apps rely on that depth
//! and at what sizes.
//!
//! Served through the dispatcher's table only with `VMMATE_IO_STATS=1` and the counters file
//! (`VMMATE_NT_STATS` or the prefix's `.vmmate-ntstats` directory); otherwise the table
//! keeps Wine's functions and nothing here runs. Each handler calls Wine's function with the
//! caller's arguments, returns its status unchanged and only reads memory Wine has just written:
//! - `NtReadFile`, `NtWriteFile`: a STATUS_PENDING on a handle the K2 mirror types as a plain
//!   file is Wine's synchronous overlapped path (a plain file never pends otherwise: without an
//!   offset an overlapped call fails with STATUS_INVALID_PARAMETER). Counted with its size and
//!   the microseconds the thread spent in it, and for reads the queue depth it would join;
//! - `NtSetInformationFile` (FileCompletionInformation, FileReplaceCompletionInformation): which
//!   handles are bound to a completion port;
//! - `NtRemoveIoCompletion[Ex]`: which tracked completions the app has removed.
//!
//! The queue depth ([`track`]): a read with a completion value on a bound handle stays
//! outstanding until the app removes its completion (process-wide, measured); any other read
//! joins its thread's window of recent OVERLAPPEDs (an upper bound, see [`track::Window`]).
//! The counters are `io.*` pseudo columns of the counters file (stats.rs), one row per thread,
//! read by scripts/nt-stats.py and perf-cliff like the others.

pub mod bind;
pub mod hints;
pub mod pool;
pub mod post;
pub mod skip;
pub mod track;
pub mod vec;
pub use track::Window;

use crate::abi::NtStatus;
use crate::config::Config;
use crate::family::Family;
use crate::obj::{self, layout::ty};
use crate::stats::{self, pseudo};
use crate::table::{Entry, F_FALLBACK, Handler};
use core::sync::atomic::{AtomicU64, Ordering};
use track::{BoundSet, MASK48, Track};

const STATUS_SUCCESS: NtStatus = 0;
const STATUS_PENDING: NtStatus = 0x103;
const FILE_COMPLETION_INFORMATION: u32 = 30;
/// `FILE_IO_COMPLETION_INFORMATION` (64-bit): key, value, IO_STATUS_BLOCK.
const COMPLETION_ENTRY: usize = 32;

/// Installed only with `VMMATE_IO_STATS=1` and a counters file to write to.
pub fn wanted(c: &Config) -> bool {
    c.io_stats && !c.stats_dir.is_empty()
}

/// `NtSetInformationFile` is also served for the read pool's bind table ([`pool`]).
fn bind_wanted(c: &Config) -> bool {
    wanted(c) || pool::wanted(c)
}

/// `NtReadFile` is also served for NPIPE's pipe rings ([`crate::file::npipe`]).
fn read_wanted(c: &Config) -> bool {
    wanted(c) || crate::file::npipe::client::wanted(c)
}

/// `NtWriteFile` is also served for NPIPE's pipe rings ([`crate::file::npipe`]).
fn write_wanted(c: &Config) -> bool {
    wanted(c) || crate::file::npipe::client::wanted(c)
}

pub static READ_FILE: Entry = Entry::new(
    "NtReadFile",
    Family::File,
    0,
    9,
    false,
    Handler(nt_read_file as *const ()),
)
.gated(read_wanted);
pub static WRITE_FILE: Entry = Entry::new(
    "NtWriteFile",
    Family::File,
    0,
    9,
    false,
    Handler(nt_write_file as *const ()),
)
.gated(write_wanted);
pub static SET_INFORMATION_FILE: Entry = Entry::new(
    "NtSetInformationFile",
    Family::File,
    0,
    5,
    false,
    Handler(nt_set_information_file as *const ()),
)
.gated(bind_wanted);
pub static REMOVE_IO_COMPLETION: Entry = Entry::new(
    "NtRemoveIoCompletion",
    Family::File,
    0,
    5,
    false,
    Handler(nt_remove_io_completion as *const ()),
)
.gated(wanted);
pub static REMOVE_IO_COMPLETION_EX: Entry = Entry::new(
    "NtRemoveIoCompletionEx",
    Family::File,
    0,
    6,
    false,
    Handler(nt_remove_io_completion_ex as *const ()),
)
.gated(wanted);

static BOUND: BoundSet = BoundSet::new();
static OUTSTANDING: Track = Track::new();

type RwFn = unsafe extern "C" fn(
    u64,
    u64,
    u64,
    u64,
    *mut u8,
    *mut u8,
    u32,
    *const i64,
    *const u32,
) -> NtStatus;
type SetInfoFn = unsafe extern "C" fn(u64, *mut u8, *const u8, u32, u32) -> NtStatus;
type RemoveFn = unsafe extern "C" fn(u64, *mut u64, *mut u64, *mut u8, *const i64) -> NtStatus;
type RemoveExFn = unsafe extern "C" fn(u64, *const u8, u32, *const u32, *const i64, u8) -> NtStatus;

/// mach timebase as (numer << 32 | denom); 0 until read.
static TIMEBASE: AtomicU64 = AtomicU64::new(0);

fn ns(ticks: u64) -> u64 {
    let mut tb = TIMEBASE.load(Ordering::Relaxed);
    if tb == 0 {
        let t = crate::mach::timebase();
        tb = (t.numer as u64) << 32 | t.denom as u64;
        TIMEBASE.store(tb, Ordering::Relaxed);
    }
    (ticks as u128 * (tb >> 32) as u128 / (tb & 0xffff_ffff) as u128) as u64
}

fn add(k: u32, n: u64) {
    if n != 0 {
        stats::pseudo_add(k, n.min(u32::MAX as u64) as u32);
    }
}

/// Wall time the tracked port depth spent at its depth before a change.
fn wall(w: track::Wall) {
    if let Some(b) = w.bucket {
        add(pseudo::IO_PORT_WALL_US + b, w.ns / 1000);
    }
}

/// The handle's mirror entry when it is a plain file; counts a pending call on an unknown one.
fn plain_file(h: u64) -> Option<obj::layout::EntryVal> {
    match obj::live(h as u32) {
        Some(e) => (e.ty == ty::FILE).then_some(e),
        None => {
            add(pseudo::IO_UNTYPED, 1);
            None
        }
    }
}

/// ntdll, `NtReadFile`.
///
/// # Safety
/// Called by the dispatcher with the system call's arguments.
#[allow(clippy::too_many_arguments, reason = "the system call's signature")]
pub unsafe extern "C" fn nt_read_file(
    h: u64,
    event: u64,
    apc: u64,
    apc_user: u64,
    io: *mut u8,
    buffer: *mut u8,
    length: u32,
    offset: *const i64,
    key: *const u32,
) -> NtStatus {
    let e = &READ_FILE;
    let cfg = crate::config();
    let on = e.flags() & F_FALLBACK == 0;
    if on {
        // NPIPE: a pipe handle's read in its ring (or through Wine with the ring's bookkeeping)
        // SAFETY: the caller's arguments; Wine's function of this signature
        if let Some(s) = unsafe {
            crate::file::npipe::client::read(
                h,
                event,
                apc,
                apc_user,
                io,
                buffer,
                length,
                offset,
                key,
                e.wine::<RwFn>(),
            )
        } {
            return s;
        }
    }
    if on && !wanted(cfg) {
        // SAFETY: Wine's function of this signature, with the caller's arguments.
        return crate::file::npipe::client::settled(h, &|| unsafe {
            e.wine::<RwFn>()(h, event, apc, apc_user, io, buffer, length, offset, key)
        });
    }
    // Wine posts the packet before it returns, so a port read is tracked before the call: a
    // completion thread may remove the packet before this thread runs again.
    let cvalue = if apc == 0 { apc_user } else { 0 };
    let port = if on {
        port_read(h, cvalue, ns(crate::mach::now()))
    } else {
        None
    };
    let t0 = crate::mach::now();
    // SAFETY: Wine's function of this signature, with the caller's arguments.
    let s = crate::file::npipe::client::settled(h, &|| unsafe {
        e.wine::<RwFn>()(h, event, apc, apc_user, io, buffer, length, offset, key)
    });
    let t1 = crate::mach::now();
    if s != STATUS_PENDING {
        if port.as_ref().is_some_and(|r| !r.full) {
            removed(cvalue, ns(t1), false);
        }
        return s;
    }
    if on {
        read_done(h, cvalue, io as u64, length, port, t1.wrapping_sub(t0));
    }
    s
}

/// A read with completion value `cvalue` on `h`: tracked when `h` is a plain file bound to a
/// completion port.
fn port_read(h: u64, cvalue: u64, now_ns: u64) -> Option<track::Inserted> {
    if cvalue & MASK48 == 0 {
        return None;
    }
    let f = obj::live(h as u32)?;
    if f.ty != ty::FILE || !BOUND.contains(BoundSet::key(h as u32, f.hgen)) {
        return None;
    }
    let r = OUTSTANDING.insert(cvalue, now_ns);
    add(pseudo::IO_PORT_READS, 1);
    wall(r.wall);
    Some(r)
}

/// A pending read: Wine's synchronous path when `h` is a plain file (module docs).
fn read_done(h: u64, cvalue: u64, io: u64, length: u32, port: Option<track::Inserted>, took: u64) {
    let depth = match port {
        Some(r) => {
            add(pseudo::IO_PORT_STALE, r.evicted as u64);
            add(pseudo::IO_PORT_REUSED, r.reused as u64);
            add(pseudo::IO_PORT_FULL, r.full as u64);
            r.depth
        }
        None => {
            if plain_file(h).is_none() {
                return;
            }
            let k = if cvalue != 0 { cvalue } else { io };
            crate::thread::current().map_or(1, |t| t.io.push(k))
        }
    };
    let us = ns(took) / 1000;
    add(pseudo::IO_READS, 1);
    add(pseudo::IO_READ_KB, (length as u64).div_ceil(1024));
    add(pseudo::IO_READ_US, us);
    add(pseudo::IO_SIZE_HIST + track::size_bucket(length), 1);
    let b = track::qd_bucket(depth);
    add(pseudo::IO_QD_HIST + b, 1);
    add(pseudo::IO_QD_US + b, us);
}

/// ntdll, `NtWriteFile`.
///
/// # Safety
/// Called by the dispatcher with the system call's arguments.
#[allow(clippy::too_many_arguments, reason = "the system call's signature")]
pub unsafe extern "C" fn nt_write_file(
    h: u64,
    event: u64,
    apc: u64,
    apc_user: u64,
    io: *mut u8,
    buffer: *mut u8,
    length: u32,
    offset: *const i64,
    key: *const u32,
) -> NtStatus {
    let e = &WRITE_FILE;
    if e.flags() & F_FALLBACK == 0 {
        // NPIPE: a pipe handle's write in its ring
        // SAFETY: the caller's arguments; Wine's function of this signature
        if let Some(s) = unsafe {
            crate::file::npipe::client::write(
                h,
                event,
                apc,
                apc_user,
                io,
                buffer,
                length,
                offset,
                key,
                e.wine::<RwFn>(),
            )
        } {
            return s;
        }
    }
    let t0 = crate::mach::now();
    // SAFETY: Wine's function of this signature, with the caller's arguments.
    let s = crate::file::npipe::client::settled(h, &|| unsafe {
        e.wine::<RwFn>()(h, event, apc, apc_user, io, buffer, length, offset, key)
    });
    if s == STATUS_PENDING && e.flags() & F_FALLBACK == 0 && plain_file(h).is_some() {
        add(pseudo::IO_WRITES, 1);
        add(pseudo::IO_WRITE_KB, (length as u64).div_ceil(1024));
        add(
            pseudo::IO_WRITE_US,
            ns(crate::mach::now().wrapping_sub(t0)) / 1000,
        );
    }
    s
}

/// ntdll, `NtSetInformationFile`: notes bindings to a completion port (FileCompletionInformation;
/// Wine 11.18 has no FileReplaceCompletionInformation, so a binding is never undone here).
///
/// # Safety
/// Called by the dispatcher with the system call's arguments.
pub unsafe extern "C" fn nt_set_information_file(
    h: u64,
    io: *mut u8,
    info: *const u8,
    length: u32,
    class: u32,
) -> NtStatus {
    let e = &SET_INFORMATION_FILE;
    // SAFETY: Wine's function of this signature, with the caller's arguments.
    let s = unsafe { e.wine::<SetInfoFn>()(h, io, info, length, class) };
    if s == STATUS_SUCCESS
        && class == FILE_COMPLETION_INFORMATION
        && length >= 16
        && !info.is_null()
        && e.flags() & F_FALLBACK == 0
    {
        // SAFETY: Wine just read this FILE_COMPLETION_INFORMATION (port handle, then key) and
        // succeeded, so its first 16 bytes are readable.
        let (port, ckey) = unsafe {
            (
                info.cast::<u64>().read_unaligned(),
                info.add(8).cast::<u64>().read_unaligned(),
            )
        };
        bind::bind(h, port, ckey);
        if !wanted(crate::config()) {
            return s;
        }
        if let Some(f) = obj::live(h as u32)
            && f.ty == ty::FILE
            && port != 0
        {
            let k = BoundSet::key(h as u32, f.hgen);
            if BOUND.insert(k, &|k| {
                obj::live(k as u32).is_none_or(|e| e.hgen != (k >> 32) as u32)
            }) {
                add(pseudo::IO_BIND, 1);
            } else if !BOUND.contains(k) {
                add(pseudo::IO_BIND_FULL, 1);
            }
        }
    }
    s
}

/// ntdll, `NtRemoveIoCompletion`.
///
/// # Safety
/// Called by the dispatcher with the system call's arguments.
pub unsafe extern "C" fn nt_remove_io_completion(
    port: u64,
    key: *mut u64,
    value: *mut u64,
    io: *mut u8,
    timeout: *const i64,
) -> NtStatus {
    let e = &REMOVE_IO_COMPLETION;
    // SAFETY: Wine's function of this signature, with the caller's arguments.
    let s = unsafe { e.wine::<RemoveFn>()(port, key, value, io, timeout) };
    if s == STATUS_SUCCESS && !value.is_null() && e.flags() & F_FALLBACK == 0 {
        // SAFETY: Wine just stored the packet's value there.
        removed(
            unsafe { value.read_unaligned() },
            ns(crate::mach::now()),
            true,
        );
    }
    s
}

/// ntdll, `NtRemoveIoCompletionEx`.
///
/// # Safety
/// Called by the dispatcher with the system call's arguments.
pub unsafe extern "C" fn nt_remove_io_completion_ex(
    port: u64,
    info: *const u8,
    count: u32,
    written: *const u32,
    timeout: *const i64,
    alertable: u8,
) -> NtStatus {
    let e = &REMOVE_IO_COMPLETION_EX;
    // SAFETY: Wine's function of this signature, with the caller's arguments.
    let s = unsafe { e.wine::<RemoveExFn>()(port, info, count, written, timeout, alertable) };
    if s == STATUS_SUCCESS && !info.is_null() && !written.is_null() && e.flags() & F_FALLBACK == 0 {
        // SAFETY: Wine just stored the number of packets there.
        let n = unsafe { written.read_unaligned() }.min(count) as usize;
        let now = ns(crate::mach::now());
        for i in 0..n {
            // SAFETY: Wine just stored packet i (of at most `count`) there; its value is the
            // entry's second word.
            let v = unsafe {
                info.add(i * COMPLETION_ENTRY + 8)
                    .cast::<u64>()
                    .read_unaligned()
            };
            removed(v, now, true);
        }
    }
    s
}

/// The app removed the packet with `value` (`by_app`), or the read it was tracked for did not
/// pend after all.
fn removed(value: u64, now_ns: u64, by_app: bool) {
    let (hit, w) = OUTSTANDING.remove(value, now_ns);
    wall(w);
    if hit && by_app {
        add(pseudo::IO_PORT_MATCHED, 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(vars: &'static [(&'static str, &'static str)]) -> Config {
        Config::from_env(&|k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.as_bytes())
        })
    }

    #[test]
    fn served_only_with_the_switch_and_a_counters_file() {
        assert!(!wanted(&cfg(&[])));
        assert!(!wanted(&cfg(&[("VMMATE_IO_STATS", "1")])));
        assert!(!wanted(&cfg(&[("VMMATE_NT_STATS", "/tmp/x")])));
        assert!(wanted(&cfg(&[
            ("VMMATE_IO_STATS", "1"),
            ("VMMATE_NT_STATS", "/tmp/x")
        ])));
    }

    #[test]
    fn read_and_write_are_served_for_pipes() {
        let c = cfg(&[]);
        assert!(read_wanted(&c) && write_wanted(&c));
        assert!(!wanted(&c));
        assert!(!read_wanted(&cfg(&[("VMMATE_NPIPE_INPROC", "0")])));
        assert!(SET_INFORMATION_FILE.gate.is_some_and(|g| g(&c)));
    }

    #[test]
    fn entries_take_the_argument_counts_of_wine_11() {
        assert_eq!(READ_FILE.nargs, 9);
        assert_eq!(WRITE_FILE.nargs, 9);
        assert_eq!(SET_INFORMATION_FILE.nargs, 5);
        assert_eq!(REMOVE_IO_COMPLETION.nargs, 5);
        assert_eq!(REMOVE_IO_COMPLETION_EX.nargs, 6);
        for e in [
            &READ_FILE,
            &WRITE_FILE,
            &SET_INFORMATION_FILE,
            &REMOVE_IO_COMPLETION,
            &REMOVE_IO_COMPLETION_EX,
        ] {
            assert!(e.gate.is_some() && !e.verifiable && e.table == 0);
        }
    }

    #[test]
    fn mach_ticks_to_nanoseconds() {
        TIMEBASE.store(125 << 32 | 3, Ordering::Relaxed);
        assert_eq!(ns(24), 1000);
        assert_eq!(ns(3_000_000), 125_000_000);
        TIMEBASE.store(0, Ordering::Relaxed);
    }
}
