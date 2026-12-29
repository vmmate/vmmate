// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! `vmmate-ntmem`: the first piece of VMMate's NT memory layer, linked into Wine's
//! `ntdll.so` (engine/ntmem, patch 0014). Wine's `dlls/ntdll/unix/virtual.c` keeps its view
//! tree and calls in here for:
//! - [`vprot`]: the page-protection table, sparse so that reserved-but-unused address space
//!   costs no memory (Chromium/V8 reserve ~1.4 TiB per process; Wine's table spent ~370 MB
//!   on that per process);
//! - [`image`]: shared page-aligned layouts of PE images with unaligned sections, so their
//!   pages are file-backed and shared between processes as on Windows instead of read into
//!   private memory by every process;
//! - [`delay`]: `NtDelayExecution`'s sleeps on a timer macOS does not coalesce (patch 0025).
//! - [`volcache`]: volume information reused for 2 s instead of a mountmgr round trip per call
//!   (patch 0033).
//! - [`tz`]: the time zone result cached across processes (records built and validated
//!   here, stored by ntdll in the registry; patch 0023).
//! - [`vfs`]: the VFS's in-process pieces (patch 0037): directory listings reused while the
//!   directory is unchanged, one `listxattr` for both of Wine's attribute probes.
//!
//! - [`spawn`]: processes created from Windows started with one `posix_spawn` from their
//!   creator, no fork, and reaped by a kqueue thread (patch 0043).
//! - [`gameloader`]: Game Mode's loader bundle for the processes a process starts.
//!
//! - [`vm`]: the virtual memory manager that replaces virtual.c piece by piece (patch 0054,
//!   docs/designs/rust-vm.md): the address-space map ([`vmspace`]) and the query answers
//!   ([`vmquery`]), and MEM_RESET / MEM_RESET_UNDO's host pages ([`vmreset`], engine patch arm64ec/0072).
//!
//! It also carries ntdll's Darwin serial-port semantics ([`serial`], patch 0022):
//! `dlls/ntdll/unix/serial.c` calls in for line speeds and modem lines.
//!
//! Both were measured on VSCodium (7 processes, 4.8 GB footprint). The C side is
//! `engine/ntmem/vmmate_ntmem.h`, checked against these exports by scripts/check-ffi.py.
//! Booleans cross the boundary as `i32`.
//!
//! `no_std` (core + libc): ntdll.so stays small (std would add ~700 KB of code to it) and
//! nothing here allocates through malloc, so every entry point is safe to call from Wine's
//! signal handlers.
#![cfg_attr(not(test), no_std)]
// Darwin's libc types differ (mode_t is u16, dev_t i32, speed_t u64): casts needed there are
// no-ops on the Linux test host
#![cfg_attr(
    target_os = "linux",
    allow(
        clippy::unnecessary_cast,
        clippy::useless_conversion,
        reason = "casts the Darwin build needs are no-ops on Linux"
    )
)]

pub mod carrier;
pub mod delay;
pub mod dirbulk;
pub mod execcopy;
pub mod fswatch;
pub mod gameloader;
pub mod host;
pub mod image;
pub mod netegress;
pub mod netns;
pub mod reloc;
pub mod serial;
pub mod spare;
pub mod spawn;
pub mod stat;
pub mod timeres;
pub mod tz;
pub mod vfs;
pub mod vm;
pub mod vmguard;
pub mod vmplace;
pub mod vmquery;
pub mod vmreset;
pub mod vmseq;
pub mod vmspace;
pub mod vmww;
pub mod volcache;
pub mod vprot;

/// vmmate-server's registry mirror (patch 0040): `vmm_regm_*` (wineserver) and
/// `vmm_regfast_*` (ntdll) are exported from this staticlib (engine/server/vmmate_server.h).
pub use vmmate_server;

/// VMMate's own NT kernel (K1, patch 0059; docs/designs/vmmate-nt.md): `vmm_nt_*` are exported
/// from this staticlib (engine/nt/vmmate_nt.h).
pub use vmmate_nt;

use core::sync::atomic::{AtomicPtr, Ordering};
use spare::SpareReq;
use spawn::VmmSpawn;

static TABLE: AtomicPtr<vprot::Table> = AtomicPtr::new(core::ptr::null_mut());

/// Default table size: 47-bit user address space with 4 KiB pages.
const DEFAULT_LIMIT_PAGES: usize = 1 << 35;

fn create(limit_pages: usize) -> *mut vprot::Table {
    let t = vprot::Table::new_in_mmap(limit_pages);
    match TABLE.compare_exchange(
        core::ptr::null_mut(),
        t,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => t,
        Err(existing) => existing, // lost a (theoretical) race: leak ours, use theirs
    }
}

#[inline]
pub(crate) fn table() -> &'static vprot::Table {
    let mut t = TABLE.load(Ordering::Acquire);
    if t.is_null() {
        // ntdll calls vmm_vprot_init first; this only guards against misuse.
        t = create(DEFAULT_LIMIT_PAGES);
    }
    // SAFETY: tables are never freed.
    unsafe { &*t }
}

/// Create the table for pages `0..limit_pages`. Returns 1 (0 if it already existed).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vprot_init(limit_pages: usize) -> i32 {
    if !TABLE.load(Ordering::Acquire).is_null() {
        return 0;
    }
    create(limit_pages);
    1
}

/// Protection byte of page `idx`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vprot_get(idx: usize) -> u8 {
    table().get(idx)
}

/// OR of the bytes of pages `idx..idx+count`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vprot_get_union(idx: usize, count: usize) -> u8 {
    table().get_union(idx, count)
}

/// Pages from `idx` (at most `count`) whose byte equals the first page's under `mask`;
/// stores the first page's byte in `*first`.
///
/// # Safety
/// `first` is a valid pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vprot_range(
    idx: usize,
    count: usize,
    mask: u8,
    first: *mut u8,
) -> usize {
    let (n, v) = table().range_pages(idx, count, mask);
    // SAFETY: caller contract.
    unsafe { *first = v };
    n
}

/// Set pages `idx..end` to `vprot`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vprot_set(idx: usize, end: usize, vprot: u8) {
    table().set(idx, end, vprot)
}

/// Set and clear bits of pages `idx..end`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vprot_set_bits(idx: usize, end: usize, set: u8, clear: u8) {
    table().set_bits(idx, end, set, clear)
}

/// Add `ww` to the pages of `idx..end` that have a bit of `exec` and a bit of `write`;
/// 1 if any page had.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vprot_exec_write_protect(
    idx: usize,
    end: usize,
    exec: u8,
    write: u8,
    ww: u8,
) -> i32 {
    table().exec_write_protect(idx, end, exec, write, ww) as i32
}

/// V3: 1 unless `VMMATE_VPROT_RUNS=0` (the kill switch of the range calls below and of
/// their use inside NtGetWriteWatch's Rust scan). Read once; ntdll caches it at virtual_init.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vprot_runs_on() -> i32 {
    vprot_runs_on() as i32
}

pub(crate) fn vprot_runs_on() -> bool {
    static ON: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
    match ON.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            // SAFETY: getenv with a NUL-terminated name; the value is read before returning.
            let on = unsafe {
                let v = libc::getenv(c"VMMATE_VPROT_RUNS".as_ptr());
                v.is_null() || core::ffi::CStr::from_ptr(v).to_bytes().trim_ascii() != b"0"
            };
            ON.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
    }
}

/// V3: the run of host pages (`per_host` pages each) from page `idx` to page `end` (both multiples
/// of `per_host`) whose effective protection `(union & ~clear) | set` is the first host page's:
/// its length in host pages (0 when `idx >= end`), the byte in `*vprot`. mprotect_range calls it
/// once per run instead of `vmm_vprot_get_union` per host page.
///
/// # Safety
/// `vprot` is valid for a write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vprot_runs(
    idx: usize,
    end: usize,
    per_host: usize,
    set: u8,
    clear: u8,
    vprot: *mut u8,
) -> usize {
    let per = if per_host.is_power_of_two() && per_host <= vprot::BLOCK_PAGES {
        per_host
    } else {
        1
    };
    let (n, v) = table().host_runs(idx & !(per - 1), end, per, set, clear);
    // SAFETY: caller contract.
    unsafe { *vprot = v };
    n
}

/// V3: NtGetWriteWatch's scan of pages `idx..end` (Wine's loop): the addresses of up to `max`
/// pages without VPROT_WRITEWATCH into `out`; returns their count and stores in `*stop` the page
/// the scan stopped at (`end`, or the page after the last one stored).
///
/// # Safety
/// `out` is valid for `max` writes, `stop` for one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vprot_ww_collect(
    idx: usize,
    end: usize,
    out: *mut usize,
    max: usize,
    stop: *mut usize,
) -> usize {
    // SAFETY: caller contract.
    let out = unsafe { core::slice::from_raw_parts_mut(out, max) };
    let (n, s) = table().scan_clear(idx, end, vmquery::VPROT_WRITEWATCH, out);
    for a in out[..n].iter_mut() {
        *a <<= vmquery::PAGE_SHIFT;
    }
    // SAFETY: caller contract.
    unsafe { *stop = s };
    n
}

/// Open (creating it if needed) the shared layout of an image's unaligned sections; see
/// [`image`]. `sections` holds `count` (rva, file_offset, size) triples. New fd, or -1.
///
/// # Safety
/// `cache_dir` is NUL-terminated; `sections` points to `3 * count` values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_image_layout_open(
    fd: i32,
    cache_dir: *const libc::c_char,
    sections: *const u64,
    count: u32,
) -> i32 {
    // SAFETY: forwarded caller contract.
    unsafe { image::open_layout_fd(fd, cache_dir, sections, count) }
}

/// Sleep `us` microseconds precisely (see [`delay`]): 1 done, 0 interrupted by a signal,
/// -1 no precise timer available.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_delay_us(us: u64) -> i32 {
    delay::delay_us(us)
}

/// Identity of the host time zone (`TZ` and the zone files libc may load); see [`tz`].
/// `NtSetTimerResolution` (patch 0047): returns the NTSTATUS and stores the resolution in
/// effect in `current` (a local of the caller: the caller writes the user's pointer itself,
/// before calling, so a bad pointer faults before anything changes, as on Windows).
///
/// # Safety
/// `current` is null or valid for a 4-byte write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_timeres_set(desired: u32, set: i32, current: *mut u32) -> u32 {
    let (status, cur) = timeres::set(desired, set != 0);
    if !current.is_null() {
        // SAFETY: `current` is non-null here, so by the contract valid for a 4-byte write.
        unsafe { *current = cur };
    }
    status
}

/// `NtQueryTimerResolution`'s current resolution (100 ns); coarsest and finest are
/// `VMM_TIMERES_COARSEST` / `VMM_TIMERES_FINEST`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_timeres_current() -> u32 {
    timeres::current()
}

/// An NT timeout rounded up to the process's next timer tick (`now`: monotonic, 100 ns).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_timeres_round(now: u64, timeout: i64) -> i64 {
    timeres::round(now, timeout)
}

/// 0 keeps Wine's exact deadlines (`VMMATE_TIMER_COALESCE=0`, A/B and kill switch).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_timeres_enable(on: i32) {
    timeres::set_enabled(on != 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn vmm_tz_host_id() -> u64 {
    tz::host_id()
}

/// End of the validity window of a time zone result computed at `now` (UTC seconds) in
/// `*until`; 1, or 0 when no window can start at `now`.
///
/// # Safety
/// `until` is a valid pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_tz_window(now: i64, until: *mut i64) -> i32 {
    match tz::window(now) {
        Some(u) => {
            // SAFETY: caller contract.
            unsafe { *until = u };
            1
        }
        None => 0,
    }
}

/// Build a time zone record (no names) into `out[..cap]`; its length, or 0.
///
/// # Safety
/// `out` holds `cap` bytes, `tzi` `tzi_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_tz_record_make(
    out: *mut u8,
    cap: usize,
    host: u64,
    tree: u64,
    from: i64,
    until: i64,
    tzi: *const u8,
    tzi_len: usize,
) -> usize {
    // SAFETY: caller contract.
    let (out, tzi) = unsafe {
        (
            core::slice::from_raw_parts_mut(out, cap),
            core::slice::from_raw_parts(tzi, tzi_len),
        )
    };
    tz::make(out, host, tree, from, until, tzi)
}

/// Check a time zone record against the host identity, the `Time Zones` content hash and
/// `now`; on a hit copy its result to `tzi` and its window to `*from`/`*until`, return 1.
///
/// # Safety
/// `rec` holds `len` bytes, `tzi` `tzi_len` bytes; `from` and `until` are valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_tz_record_check(
    rec: *const u8,
    len: usize,
    host: u64,
    tree: u64,
    now: i64,
    tzi: *mut u8,
    tzi_len: usize,
    from: *mut i64,
    until: *mut i64,
) -> i32 {
    // SAFETY: caller contract.
    let rec = unsafe { core::slice::from_raw_parts(rec, len) };
    match tz::check(rec, host, tree, now) {
        Some((t, f, u)) if t.len() == tzi_len => {
            // SAFETY: caller contract.
            unsafe {
                core::ptr::copy_nonoverlapping(t.as_ptr(), tzi, tzi_len);
                *from = f;
                *until = u;
            }
            1
        }
        _ => 0,
    }
}

/// Copy the display names (128 bytes: standard, daylight) of the record's entry identified
/// by `key` (an entry's first 40 bytes) to `names`; 1 if found.
///
/// # Safety
/// `rec` holds `len` bytes, `key` 40 bytes, `names` 128 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_tz_names_get(
    rec: *const u8,
    len: usize,
    key: *const u8,
    names: *mut u8,
) -> i32 {
    // SAFETY: caller contract.
    let (rec, key) = unsafe {
        (
            core::slice::from_raw_parts(rec, len),
            core::slice::from_raw_parts(key, 40),
        )
    };
    match tz::names_get(rec, key) {
        Some(n) => {
            // SAFETY: caller contract.
            unsafe { core::ptr::copy_nonoverlapping(n.as_ptr(), names, n.len()) };
            1
        }
        None => 0,
    }
}

/// Add a names entry (168 bytes) to the record `rec[..len]` (buffer of `cap` >= 1824
/// bytes); the new length, or 0.
///
/// # Safety
/// `rec` holds `cap` bytes, `entry` 168 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_tz_names_put(
    rec: *mut u8,
    len: usize,
    cap: usize,
    entry: *const u8,
) -> usize {
    // SAFETY: caller contract.
    let (rec, entry) = unsafe {
        (
            core::slice::from_raw_parts_mut(rec, cap),
            core::slice::from_raw_parts(entry, tz::NAMES_ENTRY),
        )
    };
    tz::names_put(rec, len, entry)
}

/// Start a Wine loader as `spawn_process`'s intermediate child did, without forking (see
/// [`spawn`]): 0 and `*pid`, or the error of the last candidate (nothing started).
///
/// # Safety
/// `req` follows [`spawn::VmmSpawn`]'s contract; `pid` is valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_spawn_loader(req: *const VmmSpawn, pid: *mut i32) -> i32 {
    // SAFETY: forwarded caller contract.
    unsafe { spawn::spawn(&*req, &mut *pid) }
}

/// Forbidden ranges (`count` (start, end) pairs) as [`reloc::Range`]s; at most 64.
///
/// # Safety
/// `raw` points to `2 * count` values.
unsafe fn forbid_ranges(
    raw: *const u64,
    count: u32,
    out: &mut [reloc::Range; 64],
) -> Option<usize> {
    let n = count as usize;
    if n > out.len() || (n > 0 && raw.is_null()) {
        return None;
    }
    for (i, slot) in out.iter_mut().enumerate().take(n) {
        // SAFETY: caller contract.
        let (start, end) = unsafe { (*raw.add(2 * i), *raw.add(2 * i + 1)) };
        *slot = reloc::Range { start, end };
    }
    Some(n)
}

/// The relocated layout of the image open as `fd` for `delta` (see [`reloc`]), mapped over a
/// view of `total` bytes: a new fd and `*nruns` (rva, length) pairs in `runs`, or -1.
/// `forbid` holds `nforbid` (start, end) ranges no run may cover (at most 64).
///
/// # Safety
/// `cache_dir` is NUL-terminated; `forbid` holds `2 * nforbid` values, `runs` `2 * max_runs`;
/// `nruns` is valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_reloc_open(
    fd: i32,
    cache_dir: *const libc::c_char,
    delta: i64,
    total: u64,
    forbid: *const u64,
    nforbid: u32,
    runs: *mut u64,
    max_runs: u32,
    nruns: *mut u32,
) -> i32 {
    let mut f = [reloc::Range { start: 0, end: 0 }; 64];
    // SAFETY: caller contract.
    let Some(nf) = (unsafe { forbid_ranges(forbid, nforbid, &mut f) }) else {
        return -1;
    };
    if cache_dir.is_null() || runs.is_null() {
        return -1;
    }
    // SAFETY: NUL-terminated per the contract.
    let dir = unsafe { core::ffi::CStr::from_ptr(cache_dir) }.to_bytes();
    let mut out = [reloc::Range { start: 0, end: 0 }; reloc::MAX_RUNS];
    let max = (max_runs as usize).min(reloc::MAX_RUNS);
    match reloc::open(fd, dir, delta, total, &f[..nf], &mut out[..max]) {
        Some((lfd, n)) => {
            for (i, r) in out[..n].iter().enumerate() {
                // SAFETY: runs holds 2 * max_runs values, n <= max_runs.
                unsafe {
                    *runs.add(2 * i) = r.start;
                    *runs.add(2 * i + 1) = r.end - r.start;
                }
            }
            // SAFETY: caller contract.
            unsafe { *nruns = n as u32 };
            lfd
        }
        None => -1,
    }
}

/// After Wine relocated the view at `base` (`total` bytes, a whole number of pages) by
/// `delta`, write its relocated layout (see [`reloc`]); the relocation directory is
/// `dir_size` bytes at `dir_rva` in the view. 1 if written.
///
/// # Safety
/// `cache_dir` is NUL-terminated; `base` points to `total` readable bytes; `forbid` holds
/// `2 * nforbid` values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_reloc_save(
    fd: i32,
    cache_dir: *const libc::c_char,
    delta: i64,
    base: *const u8,
    total: u64,
    dir_rva: u64,
    dir_size: u64,
    forbid: *const u64,
    nforbid: u32,
) -> i32 {
    let mut f = [reloc::Range { start: 0, end: 0 }; 64];
    // SAFETY: caller contract.
    let Some(nf) = (unsafe { forbid_ranges(forbid, nforbid, &mut f) }) else {
        return 0;
    };
    if cache_dir.is_null() || base.is_null() || total > usize::MAX as u64 {
        return 0;
    }
    // SAFETY: caller contract.
    let (dir, view) = unsafe {
        (
            core::ffi::CStr::from_ptr(cache_dir).to_bytes(),
            core::slice::from_raw_parts(base, total as usize),
        )
    };
    reloc::save(fd, dir, delta, view, dir_rva, dir_size, &f[..nf]) as i32
}

/// Relocated layouts used and written by this process.
///
/// # Safety
/// Both pointers are valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_reloc_counts(hits: *mut u64, saves: *mut u64) {
    let (h, s) = reloc::counts();
    // SAFETY: caller contract.
    unsafe {
        *hits = h;
        *saves = s;
    }
}

/// Children started by [`vmm_spawn_loader`] and reaped so far.
///
/// # Safety
/// Both pointers are valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_spawn_counts(started: *mut u64, reaped: *mut u64) {
    let (s, r) = spawn::counts();
    // SAFETY: caller contract.
    unsafe {
        *started = s;
        *reaped = r;
    }
}

/// Hand a creation to this process's spare (see [`spare`]): `req` as for [`vmm_spawn_loader`]
/// with `argv[0]` the spare's loader, `server_fd` the new process's server socket, `stderr_fd`
/// its descriptor 2 (or -1), `sigmask` the creating thread's signal mask. 0 and `*pid`, or an
/// errno value (no spare, or it failed: nothing was started).
///
/// # Safety
/// `req` follows [`spawn::VmmSpawn`]'s contract; `pid` is valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_spare_claim(
    req: *const VmmSpawn,
    server_fd: i32,
    stderr_fd: i32,
    sigmask: u32,
    pid: *mut i32,
) -> i32 {
    // SAFETY: forwarded caller contract.
    unsafe { spare::claim(&*req, server_fd, stderr_fd, sigmask, &mut *pid) }
}

/// Ask for a spare running `loader` (started off this thread; at most one per process).
///
/// # Safety
/// `loader` is NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_spare_want(loader: *const libc::c_char) {
    // SAFETY: forwarded caller contract.
    unsafe { spare::want(loader) }
}

/// The spare descriptor named by a `VMMATE_SPARE` value, or -1 (not a spare's).
///
/// # Safety
/// `value` is NULL or NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_spare_fd(value: *const libc::c_char) -> i32 {
    // SAFETY: forwarded caller contract.
    unsafe { spare::spare_fd(value) }
}

/// In a spare: wait for the program it becomes and decode it into `out`; 0, or -1 (exit).
///
/// # Safety
/// `out` is valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_spare_wait(fd: i32, out: *mut SpareReq) -> i32 {
    // SAFETY: caller contract.
    spare::wait(fd, unsafe { &mut *out })
}

/// In a claimed spare: put the new arguments into the argument area it was started with (see
/// [`spare::place_args`]); 1 if done (`old_argv` now points to them), 0 if not.
///
/// # Safety
/// `old_argv` holds `old_argc` + 1 slots, `new_argv` `new_argc` NUL-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_spare_place_args(
    old_argv: *mut *mut libc::c_char,
    old_argc: i32,
    new_argv: *mut *mut libc::c_char,
    new_argc: i32,
) -> i32 {
    // SAFETY: forwarded caller contract.
    unsafe { spare::place_args(old_argv, old_argc, new_argv, new_argc) }
}

/// Spares claimed, started and failed by this process.
///
/// # Safety
/// All pointers are valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_spare_counts(claimed: *mut u64, started: *mut u64, failed: *mut u64) {
    let (c, s, f) = spare::counts();
    // SAFETY: caller contract.
    unsafe {
        *claimed = c;
        *started = s;
        *failed = f;
    }
}

#[cfg(not(test))]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    let msg = b"vmmate-ntmem: internal error\n";
    // SAFETY: writing a static buffer to stderr, then aborting.
    unsafe {
        libc::write(2, msg.as_ptr().cast(), msg.len());
        libc::abort()
    }
}

/// The prebuilt `core` refers to the unwinding personality even with `panic = "abort"`;
/// nothing here unwinds, so it is never called.
#[cfg(not(test))]
#[unsafe(no_mangle)]
pub extern "C" fn rust_eh_personality() {}
