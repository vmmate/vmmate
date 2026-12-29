// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! VMMate's virtual memory manager (docs/designs/rust-vm.md): the Rust replacement of
//! ntdll's `dlls/ntdll/unix/virtual.c`, taken over one piece at a time behind a thin C shim
//! (engine/patches/0055, 0056). This file holds the mode switch and the `vmm_vm_*` exports.
//!
//! `VMMATE_RUST_VM` (read once, before the first view exists):
//! - `0`: Wine's virtual.c alone (kill switch; the shim's hooks are not called);
//! - `verify`: both run; Wine's answers are returned and every difference is reported on
//!   stderr (`vmmate-vm: verify ...`) and counted;
//! - anything else / unset: the Rust answers are returned (Wine's code is the per-call fallback
//!   for cases the Rust side does not cover: [`vmquery::FALLBACK`]).
//!
//! Increment (a): the address-space map mirrors Wine's views (register/unregister/protect
//! changes) and answers NtQueryVirtualMemory(MemoryBasicInformation). Any inconsistency
//! (an overlapping insert, a removal of an unknown view, out of memory) marks the map broken:
//! from then on every query falls back to Wine for the rest of the process (and verify says so).

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::vmquery::{self, FALLBACK, Mbi};
use crate::vmspace::{Space, View};

pub const MODE_OFF: i32 = 0;
pub const MODE_ON: i32 = 1;
pub const MODE_VERIFY: i32 = 2;

static MODE: AtomicU32 = AtomicU32::new(MODE_OFF as u32);
/// The host page size (read once in `vmm_vm_init`; sysconf is not for signal handlers) and
/// Wine's `force_exec_prot` (`vmm_vm_set_force_exec`), for `vmm_vm_host_prot`.
static HOST_PAGE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static FORCE_EXEC: AtomicU32 = AtomicU32::new(0);
static BROKEN: AtomicU32 = AtomicU32::new(0);

/// Counters (`vmm_vm_stats`): queries answered by Rust, fallbacks, verify comparisons and
/// differences.
static QUERIES: AtomicU64 = AtomicU64::new(0);
static FALLBACKS: AtomicU64 = AtomicU64::new(0);
static VERIFIED: AtomicU64 = AtomicU64::new(0);
static MISMATCHES: AtomicU64 = AtomicU64::new(0);

/// The map. Only touched under the caller's lock (Wine's virtual mutex).
static mut SPACE: Space = Space::new();
/// The copy of Wine's reserved-area list (patch arm64ec/0094), under the same lock.
static mut AREAS: crate::vmplace::Areas = crate::vmplace::Areas::new();

#[allow(
    static_mut_refs,
    reason = "AREAS is guarded by Wine's virtual mutex, not by Rust"
)]
fn areas() -> &'static mut crate::vmplace::Areas {
    // SAFETY: every caller holds Wine's virtual mutex or runs in virtual_init, single-threaded.
    unsafe { &mut AREAS }
}

/// Counts of the lock-guarded state for `vmm_vm_stats`, which runs without the lock: copied
/// here (Relaxed stores) by the writers, under the lock, after each change. Separate statics,
/// so the unlocked reader never touches memory a writer's `&mut` to SPACE or PRINTS covers.
static VIEWS: crate::stat::Counter = crate::stat::Counter::new();
/// PRINTS' [live fingerprints, taken, compared, overflows].
static WW: [crate::stat::Counter; 4] = [const { crate::stat::Counter::new() }; 4];

/// Copies PRINTS' counts into WW (caller holds the virtual mutex and `p` is PRINTS).
fn publish_ww(p: &crate::vmww::Prints) {
    WW[0].set(p.len() as u64);
    WW[1].set(p.taken);
    WW[2].set(p.compared);
    WW[3].set(p.overflows);
}

#[allow(
    static_mut_refs,
    reason = "SPACE is guarded by Wine's virtual mutex, not by Rust"
)]
fn space() -> &'static mut Space {
    // SAFETY: every caller holds Wine's virtual mutex (writers and readers alike, increment a).
    unsafe { &mut SPACE }
}

fn mode() -> i32 {
    MODE.load(Ordering::Relaxed) as i32
}

/// Write `parts` to stderr in one write (no allocator: a stack buffer).
fn say(parts: &[&[u8]]) {
    let mut buf = [0u8; 1024];
    let mut n = 0;
    for p in parts {
        let k = p.len().min(buf.len() - n);
        buf[n..n + k].copy_from_slice(&p[..k]);
        n += k;
    }
    // SAFETY: writing our own buffer to stderr.
    unsafe { libc::write(2, buf.as_ptr().cast(), n) };
}

/// `v` as 0x-prefixed hex into `out`; returns the used tail.
fn hex(v: u64, out: &mut [u8; 18]) -> &[u8] {
    let digits = b"0123456789abcdef";
    let mut i = out.len();
    let mut x = v;
    loop {
        i -= 1;
        out[i] = digits[(x & 0xf) as usize];
        x >>= 4;
        if x == 0 {
            break;
        }
    }
    i -= 1;
    out[i] = b'x';
    i -= 1;
    out[i] = b'0';
    &out[i..]
}

fn broken(why: &[u8], base: usize) {
    if BROKEN.swap(1, Ordering::AcqRel) == 0 {
        let mut h = [0u8; 18];
        say(&[
            b"vmmate-vm: address-space map disabled (",
            why,
            b" at ",
            hex(base as u64, &mut h),
            b"); Wine answers from now on\n",
        ]);
    }
}

fn mode_from_env() -> i32 {
    // SAFETY: getenv with a NUL-terminated name; the result is read before anything else runs.
    let p = unsafe { libc::getenv(c"VMMATE_RUST_VM".as_ptr()) };
    if p.is_null() {
        return MODE_ON;
    }
    // SAFETY: getenv returned a NUL-terminated string.
    let v = unsafe { core::ffi::CStr::from_ptr(p) }.to_bytes();
    match v {
        b"0" | b"off" => MODE_OFF,
        b"verify" | b"2" => MODE_VERIFY,
        _ => MODE_ON,
    }
}

/// Read `VMMATE_RUST_VM` and return the mode (0 off, 1 on, 2 verify). Called once by
/// `virtual_init` before the first view.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_init() -> i32 {
    let m = mode_from_env();
    MODE.store(m as u32, Ordering::Relaxed);
    // SAFETY: plain libc query.
    let hp = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    HOST_PAGE.store(if hp > 0 { hp as usize } else { 0x1000 }, Ordering::Relaxed);
    // VMMATE_RUST_VM_STATS=1: one counter line per process at exit (measurements)
    // SAFETY: getenv with a NUL-terminated name; atexit with a plain extern "C" function.
    unsafe {
        let p = libc::getenv(c"VMMATE_RUST_VM_STATS".as_ptr());
        if !p.is_null() && *p == b'1' as libc::c_char {
            STATS.store(1, Ordering::Relaxed);
            libc::atexit(stats_line);
        }
        // VMMATE_RUST_VM_NOLOCK=0: queries and buffer checks take the virtual mutex (kill switch)
        let p = libc::getenv(c"VMMATE_RUST_VM_NOLOCK".as_ptr());
        let off = !p.is_null() && core::ffi::CStr::from_ptr(p).to_bytes() == b"0";
        NOLOCK.store(!off as u32, Ordering::Relaxed);
    }
    m
}

const STATS_LEN: usize = 17 + crate::carrier::STAT_NAMES.len();

extern "C" fn stats_line() {
    let mut v = [0u64; STATS_LEN];
    // SAFETY: a local array of STATS_LEN.
    let n = unsafe { vmm_vm_stats(v.as_mut_ptr(), v.len()) };
    let mut bufs = [[0u8; 18]; STATS_LEN];
    let mut names: [&[u8]; STATS_LEN] = [b""; STATS_LEN];
    names[17..].copy_from_slice(&crate::carrier::STAT_NAMES);
    let vm: [&[u8]; 17] = [
        b" queries ",
        b" fallbacks ",
        b" verified ",
        b" mismatches ",
        b" views ",
        b" broken ",
        b" ww-prints ",
        b" ww-taken ",
        b" ww-compared ",
        b" ww-overflows ",
        b" searches ",
        b" lookups ",
        b" collisions ",
        b" retries ",
        b" nolock ",
        b" nolock-locked ",
        b" seq-underflows ",
    ];
    names[..17].copy_from_slice(&vm);
    let mut parts: [&[u8]; 2 * STATS_LEN + 2] = [b""; 2 * STATS_LEN + 2];
    parts[0] = b"vmmate-vm: stats";
    let mut k = 1;
    for (i, buf) in bufs.iter_mut().enumerate().take(n) {
        parts[k] = names[i];
        parts[k + 1] = hex(v[i], buf);
        k += 2;
    }
    parts[k] = b"\n";
    say(&parts[..k + 1]);
}

/// Wine's `virtual_set_force_exec` changed `force_exec_prot`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_set_force_exec(on: i32) {
    FORCE_EXEC.store((on != 0) as u32, Ordering::Relaxed);
}

/// The PROT_* mask ntdll wants on the host page starting at `host_page_addr` now: exactly what
/// `mprotect_range` would apply to it (the union of its 4 KiB page bytes through `get_unix_prot`
/// and `mprotect_exec`); -1 if the address is not host-page aligned, not in a view, in a system
/// view, a not-yet-committed page of a SEC_RESERVE section view (committed state lazily known),
/// the map is off or broken, or a change is in progress. For the emulator's code-write
/// tracking (smc.rs), which restores this instead of a protection it saved earlier.
///
/// Lock-free and async-signal-safe (no lock, no allocation; reads the page table and the map
/// under its sequence counter): callable from a SIGSEGV/SIGBUS handler, also while the same
/// thread holds ntdll's virtual mutex (then a change in progress answers -1).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_host_prot(host_page_addr: usize) -> i32 {
    let hp = HOST_PAGE.load(Ordering::Relaxed);
    if hp == 0
        || host_page_addr & (hp - 1) != 0
        || mode() == MODE_OFF
        || BROKEN.load(Ordering::Relaxed) != 0
    {
        return -1;
    }
    // SAFETY: the process-wide map, never freed; find_racy only reads mapped memory.
    let view = match unsafe { Space::find_racy(core::ptr::addr_of!(SPACE), host_page_addr) } {
        Ok(Some(v)) => v,
        _ => return -1,
    };
    if view.prot & 0x0200 != 0 {
        return -1; // VPROT_SYSTEM: not under ntdll's control
    }
    let union = crate::table().get_union(
        host_page_addr >> vmquery::PAGE_SHIFT,
        hp >> vmquery::PAGE_SHIFT,
    );
    if view.prot & vmquery::SEC_RESERVE != 0 && union & vmquery::VPROT_COMMITTED == 0 {
        // a view of a SEC_RESERVE section: its committed state lives in the section (committed
        // through another view, its own page bytes learn it lazily), so the bytes cannot say
        // (vmmate engine patches-arm64/0021: .NET's double-mapped code heap)
        return -1;
    }
    let p = vmquery::host_unix_prot(union, FORCE_EXEC.load(Ordering::Relaxed) != 0);
    if view.prot & VPROT_VMM_GUEST != 0 {
        // guest (x86) code only: never executable on the host (ntdll's vmm_host_prot)
        return p & !libc::PROT_EXEC;
    }
    p
}

/// View flag (vmmate engine patches-arm64/0021, ntdll's `VPROT_VMM_GUEST`): the view holds x86 code
/// that only the emulator runs (i386/AMD64 images; section views in an emulated process), so
/// its host pages never get PROT_EXEC.
pub const VPROT_VMM_GUEST: u32 = 0x1000;

/// A view was added (Wine's `register_view`). Caller holds the virtual mutex.
/// 1 while the map is the process's only view map: `VMMATE_RUST_VM` on and the map never
/// refused a change. Then the shim answers `find_view`, `find_view_range`,
/// `mmap_is_in_reserved_area` and the reserved-area placement from here and keeps no free ranges
/// of its own (patch arm64ec/0094). Every hook that changes the map returns it, so the shim sees
/// the change to 0 on the call that caused it, rebuilds Wine's free ranges from its tree and uses
/// Wine's code for the rest of the process.
fn owned() -> i32 {
    (mode() == MODE_ON && BROKEN.load(Ordering::Relaxed) == 0) as i32
}

#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_view_insert(base: usize, size: usize, prot: u32, cookie: usize) -> i32 {
    if mode() == MODE_OFF || BROKEN.load(Ordering::Relaxed) != 0 {
        return 0;
    }
    let r = space().insert(View {
        base,
        size,
        prot,
        cookie,
    });
    VIEWS.set(space().len() as u64);
    if let Err(e) = r {
        broken(
            match e {
                crate::vmspace::Error::Overlap => b"overlapping view",
                crate::vmspace::Error::NoMemory => b"out of memory",
                crate::vmspace::Error::NotFound | crate::vmspace::Error::Busy => b"not found",
            },
            base,
        );
    }
    owned()
}

/// A view was removed (Wine's `unregister_view`). Caller holds the virtual mutex.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_view_remove(base: usize) -> i32 {
    if mode() == MODE_OFF || BROKEN.load(Ordering::Relaxed) != 0 {
        return 0;
    }
    let r = space().remove(base);
    VIEWS.set(space().len() as u64);
    match r {
        // Wine's freed range is free again for placement, whatever the host cache noted there
        // SAFETY: caller holds the virtual mutex.
        Ok(v) => unsafe { (*core::ptr::addr_of_mut!(HOSTS)).forget(v.base, v.size) },
        Err(_) => broken(b"removal of an unknown view", base),
    }
    owned()
}

/// A view's flags changed. Caller holds the virtual mutex.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_view_set_prot(base: usize, prot: u32) -> i32 {
    if mode() == MODE_OFF || BROKEN.load(Ordering::Relaxed) != 0 {
        return 0;
    }
    if space().set_prot(base, prot).is_err() {
        broken(b"flags of an unknown view", base);
    }
    owned()
}

/// Wine's `find_view` from the map: the cookie of the view holding all of `[addr, addr + size)`
/// (size 0: the byte at `addr`), 0 if none or the sum overflows. Only while the map is owned
/// (the shim checks); caller holds the virtual mutex.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_view_find(addr: usize, size: usize) -> usize {
    space().find_span(addr, size).map_or(0, |v| v.cookie)
}

/// Wine's `find_view_range` from the map: the cookie of the lowest view overlapping
/// `[addr, addr + size)` (`Space::find_range`), 0 if none. As [`vmm_vm_view_find`].
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_view_find_range(addr: usize, size: usize) -> usize {
    space().find_range(addr, size).map_or(0, |v| v.cookie)
}

/// Wine's reserved-area list as the shim copies it after each change (`vmplace::Areas`): clear,
/// then push every (base, size) in list order. Push returns the owned flag (0 when the copy is
/// full: the map is given up, as for any refused change). Caller holds the virtual mutex or runs
/// in `virtual_init`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_reserved_clear() {
    areas().clear();
}

/// A copy that doesn't fit gives the map up only in the default mode, where placement and
/// `mmap_is_in_reserved_area` answer from it; in verify mode only the kind-2 checks of
/// [`vmm_vm_find_verify`] stop, until a refresh fits again.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_reserved_push(base: usize, size: usize) -> i32 {
    if mode() == MODE_OFF || BROKEN.load(Ordering::Relaxed) != 0 {
        return 0;
    }
    if !areas().push(base, size) && mode() == MODE_ON {
        broken(b"too many reserved areas", base);
    }
    owned()
}

/// The owned flag itself (see `owned`), for the shim's `vmm_owns_views`: it reads the map's own
/// broken flag, so the shim doesn't depend on every refusal reaching it through a hook's result.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_owned() -> i32 {
    owned()
}

/// Wine's `mmap_is_in_reserved_area` from the copy: 1, -1 or 0 (`Areas::contains`).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_reserved_in(addr: usize, size: usize) -> i32 {
    areas().contains(addr, size)
}

/// Verify mode: compare Wine's answer `wine` with ours for `find_view` (kind 0: the same view),
/// `find_view_range` (kind 1: both find a view or neither does; Wine's walk may return another
/// overlapping view than our lowest) or `mmap_is_in_reserved_area` (kind 2: the same int, passed
/// sign-extended). Returns 1 if they differ (reported on stderr). Caller holds the virtual mutex.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_find_verify(kind: i32, addr: usize, size: usize, wine: usize) -> i32 {
    if mode() != MODE_VERIFY || BROKEN.load(Ordering::Relaxed) != 0 {
        return 0;
    }
    let (ours, same) = match kind {
        0 => {
            let o = vmm_vm_view_find(addr, size);
            (o, o == wine)
        }
        1 => {
            let o = vmm_vm_view_find_range(addr, size);
            (o, (o == 0) == (wine == 0))
        }
        _ => {
            if !areas().complete() {
                return 0;
            }
            let o = areas().contains(addr, size) as isize as usize;
            (o, o == wine)
        }
    };
    VERIFIED.fetch_add(1, Ordering::Relaxed);
    if same {
        return 0;
    }
    if MISMATCHES.fetch_add(1, Ordering::Relaxed) < 32 {
        let (mut a, mut b, mut c, mut d, mut e) =
            ([0u8; 18], [0u8; 18], [0u8; 18], [0u8; 18], [0u8; 18]);
        say(&[
            b"vmmate-vm: verify find kind ",
            hex(kind as u64, &mut a),
            b" addr ",
            hex(addr as u64, &mut b),
            b" size ",
            hex(size as u64, &mut c),
            b": wine ",
            hex(wine as u64, &mut d),
            b" rust ",
            hex(ours as u64, &mut e),
            b"\n",
        ]);
    }
    1
}

/// NtQueryVirtualMemory(MemoryBasicInformation) for the current process: STATUS_SUCCESS or
/// STATUS_INVALID_PARAMETER with `*out` filled, or 1 (let Wine answer). Caller holds the
/// virtual mutex.
///
/// # Safety
/// `out` is valid for writes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vm_query(addr: usize, limit: usize, out: *mut Mbi) -> u32 {
    if BROKEN.load(Ordering::Relaxed) != 0 {
        FALLBACKS.fetch_add(1, Ordering::Relaxed);
        return FALLBACK;
    }
    // SAFETY: caller contract.
    let out = unsafe { &mut *out };
    let st = vmquery::query(space(), crate::table(), addr, limit, out);
    if st == FALLBACK {
        FALLBACKS.fetch_add(1, Ordering::Relaxed);
    } else {
        QUERIES.fetch_add(1, Ordering::Relaxed);
    }
    st
}

/// Verify mode: compare Wine's answer (`status`, `*wine`) for `addr` with ours; report a
/// difference on stderr. Returns 1 if they differ. Caller holds the virtual mutex.
///
/// # Safety
/// `wine` is valid for reads.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vm_query_verify(
    addr: usize,
    limit: usize,
    status: u32,
    wine: *const Mbi,
) -> i32 {
    if BROKEN.load(Ordering::Relaxed) != 0 {
        return 0;
    }
    let mut ours = Mbi::default();
    let st = vmquery::query(space(), crate::table(), addr, limit, &mut ours);
    if st == FALLBACK {
        FALLBACKS.fetch_add(1, Ordering::Relaxed);
        return 0;
    }
    VERIFIED.fetch_add(1, Ordering::Relaxed);
    // SAFETY: caller contract.
    let wine = unsafe { &*wine };
    let same = st == status && (status != 0 || ours == *wine);
    if same {
        return 0;
    }
    let n = MISMATCHES.fetch_add(1, Ordering::Relaxed);
    if n < 32 {
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h) = (
            [0u8; 18], [0u8; 18], [0u8; 18], [0u8; 18], [0u8; 18], [0u8; 18], [0u8; 18], [0u8; 18],
        );
        say(&[
            b"vmmate-vm: verify query ",
            hex(addr as u64, &mut a),
            b": wine st ",
            hex(status as u64, &mut b),
            b" size ",
            hex(wine.region_size, &mut c),
            b" state/prot ",
            hex(((wine.state as u64) << 32) | wine.protect as u64, &mut d),
            b" | rust st ",
            hex(st as u64, &mut e),
            b" size ",
            hex(ours.region_size, &mut f),
            b" state/prot ",
            hex(((ours.state as u64) << 32) | ours.protect as u64, &mut g),
            b" alloc ",
            hex(ours.alloc_base ^ wine.alloc_base, &mut h),
            b"\n",
        ]);
    }
    1
}

/// Placement counters (vmplace.rs): written under Wine's virtual mutex, read by
/// `vmm_vm_stats` without it (atomics, crate::stat::Counter).
static PLACE: crate::vmplace::PlaceStats = crate::vmplace::PlaceStats::new();
/// Host memory placement ran into (vmplace.rs). Only touched under Wine's virtual mutex.
static mut HOSTS: crate::vmplace::HostCache = crate::vmplace::HostCache::new();

/// Wine's `map_free_area` (increment b, vmplace.rs): find and map `size` bytes aligned to
/// `align_mask + 1` in a gap between views inside `[base, end)`, bottom up or top down (`top_down`),
/// with `prot` (PROT_*). Returns the address, 0 if nothing fits. Caller holds the virtual mutex.
#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_map_free_area(
    base: usize,
    end: usize,
    size: usize,
    top_down: i32,
    prot: i32,
    align_mask: usize,
) -> usize {
    // SAFETY: caller holds the virtual mutex (HOSTS, SPACE).
    #[allow(static_mut_refs, reason = "guarded by Wine's virtual mutex")]
    let hosts = unsafe { &mut HOSTS };
    crate::vmplace::map_free_area(
        space(),
        hosts,
        &PLACE,
        base,
        end,
        size,
        top_down != 0,
        prot,
        align_mask,
    )
}

/// Wine's `map_reserved_area` search (patch 0063, vmplace.rs): the address inside Wine's
/// reserved areas for `req`, 0 if none fits. A pure computation over the address-space map (the
/// caller maps it). Caller holds the virtual mutex.
///
/// # Safety
/// `req` is valid and its `areas` holds `count` (base, size) pairs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vm_reserved_free_area(
    req: *const crate::vmplace::ReservedReq,
) -> usize {
    // SAFETY: caller contract.
    let r = unsafe { &*req };
    let a = if r.areas.is_null() {
        crate::vmplace::reserved_free_area_in(space(), areas().pairs(), r)
    } else {
        crate::vmplace::reserved_free_area(space(), r)
    };
    RESERVED_SEARCHES.fetch_add(1, Ordering::Relaxed);
    a
}

/// Verify mode: Wine's `map_reserved_area` found `wine` for `req`; compare with ours (stderr on a
/// difference). Returns 1 if they differ.
///
/// # Safety
/// As [`vmm_vm_reserved_free_area`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vm_reserved_verify(
    req: *const crate::vmplace::ReservedReq,
    wine: usize,
) -> i32 {
    if BROKEN.load(Ordering::Relaxed) != 0 {
        return 0;
    }
    // SAFETY: caller contract.
    let r = unsafe { &*req };
    let ours = crate::vmplace::reserved_free_area(space(), r);
    VERIFIED.fetch_add(1, Ordering::Relaxed);
    if ours == wine {
        return 0;
    }
    if MISMATCHES.fetch_add(1, Ordering::Relaxed) < 32 {
        let (mut a, mut b, mut c, mut d) = ([0u8; 18], [0u8; 18], [0u8; 18], [0u8; 18]);
        say(&[
            b"vmmate-vm: verify reserved placement size ",
            hex(r.size as u64, &mut a),
            b" limit ",
            hex(r.limit_high as u64, &mut b),
            b": wine ",
            hex(wine as u64, &mut c),
            b" rust ",
            hex(ours as u64, &mut d),
            b"\n",
        ]);
        #[cfg(target_os = "macos")]
        if let Some((s, e, p)) = crate::vmplace::region_info(ours) {
            let (mut a, mut b, mut c) = ([0u8; 18], [0u8; 18], [0u8; 18]);
            say(&[
                b"vmmate-vm:   host region at rust's answer ",
                hex(s as u64, &mut a),
                b"-",
                hex(e as u64, &mut b),
                b" prot ",
                hex(p as u64, &mut c),
                b"\n",
            ]);
        }
    }
    1
}

static RESERVED_SEARCHES: AtomicU64 = AtomicU64::new(0);

/// Write-watch fingerprints (vmww.rs). Only touched under Wine's virtual mutex.
static mut PRINTS: crate::vmww::Prints = crate::vmww::Prints::new();

#[allow(
    static_mut_refs,
    reason = "PRINTS is guarded by Wine's virtual mutex, not by Rust"
)]
fn prints() -> &'static mut crate::vmww::Prints {
    // SAFETY: every caller holds Wine's virtual mutex (the fault handler takes it too).
    unsafe { &mut PRINTS }
}

/// Write fault at `addr` in a host page (`host_size` > 4 KiB) holding write-watched pages:
/// 1 if the 4 KiB page is writable and the caller should make the host page writable ignoring
/// write watches (`mprotect_range( page, host_size, 0, VPROT_WRITEWATCH )`) and retry; 0 if the
/// fault is not a write-watch fault. Caller holds the virtual mutex (signal handler).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_ww_fault(addr: usize, host_size: usize) -> i32 {
    let p = prints();
    let r = crate::vmww::fault(p, crate::table(), addr, host_size) as i32;
    publish_ww(p);
    r
}

/// NtGetWriteWatch's scan of `[base, base+size)` (4 KiB aligned): up to `max` written page
/// addresses into `out`; returns their count and stores the bytes scanned in `*scanned`. With
/// `reset`, the scanned pages are armed again (the caller re-protects them).
///
/// # Safety
/// `out` is valid for `max` writes, `scanned` for one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vm_ww_collect(
    base: usize,
    size: usize,
    out: *mut usize,
    max: usize,
    reset: i32,
    host_size: usize,
    scanned: *mut usize,
) -> usize {
    // SAFETY: caller contract.
    let out = unsafe { core::slice::from_raw_parts_mut(out, max) };
    let p = prints();
    let (n, s) = crate::vmww::collect(p, crate::table(), base, size, out, reset != 0, host_size);
    publish_ww(p);
    // SAFETY: caller contract.
    unsafe { *scanned = s };
    n
}

/// Pages `[base, base+size)` are re-armed (`mark_written` 0), freed (0) or decommitted (1):
/// drop their write-watch fingerprints (decommitted fingerprinted pages count as written).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_ww_release(base: usize, size: usize, mark_written: i32) {
    let p = prints();
    if p.is_empty() {
        return;
    }
    let start = base >> crate::vmquery::PAGE_SHIFT;
    let end = (base + size + crate::vmquery::PAGE_MASK) >> crate::vmquery::PAGE_SHIFT;
    crate::vmww::release(p, crate::table(), start, end, mark_written != 0);
    publish_ww(p);
}

/// The host protection of `[base, base+size)` is about to be recomputed (`mprotect_range`): judge
/// and drop the write-watch fingerprints of its host pages while they are still readable.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_ww_settle(base: usize, size: usize, host_size: usize) {
    let p = prints();
    if p.is_empty() {
        return;
    }
    let start = base >> crate::vmquery::PAGE_SHIFT;
    let end = (base + size + crate::vmquery::PAGE_MASK) >> crate::vmquery::PAGE_SHIFT;
    crate::vmww::settle(p, crate::table(), start, end, host_size);
    publish_ww(p);
}

/// A fault at `addr` (`access`: 0 read, 1 write, 8 execute) in a host page (`host_size` > 4 KiB)
/// that holds a guard page; `in_stack`: `addr` is inside the current thread stack
/// (`stack_start` = DeallocationStack, `guaranteed` bytes). Returns STATUS_SUCCESS (retry),
/// STATUS_GUARD_PAGE_VIOLATION, STATUS_STACK_OVERFLOW or STATUS_ACCESS_VIOLATION (not a guard
/// fault); `*limit` = the new StackLimit (0: unchanged), `[*lo, *hi)` = the range whose host
/// protection the caller recomputes. Caller holds the virtual mutex (signal handler).
///
/// # Safety
/// `limit`, `lo`, `hi` are valid for writes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vm_guard_fault(
    addr: usize,
    access: u32,
    host_size: usize,
    in_stack: i32,
    stack_start: usize,
    guaranteed: usize,
    limit: *mut usize,
    lo: *mut usize,
    hi: *mut usize,
) -> u32 {
    let st = crate::vmguard::Stack {
        start: stack_start,
        guaranteed,
    };
    let o = crate::vmguard::fault(
        crate::table(),
        addr,
        access,
        host_size,
        (in_stack != 0).then_some(&st),
    );
    // SAFETY: caller contract.
    unsafe {
        *limit = o.limit;
        *lo = o.lo;
        *hi = o.hi;
    }
    o.status
}

/// 1 if every 4 KiB page of `[base, base+size)` inside a view may be read (`write` 0) or written
/// according to its own protection; pages outside views and guard pages are left to the caller's
/// probe. 1 as well when the map is broken. Caller holds the virtual mutex.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_check_access(base: usize, size: usize, write: i32) -> i32 {
    if BROKEN.load(Ordering::Relaxed) != 0 || mode() == MODE_OFF {
        return 1;
    }
    vmquery::check_access(space(), crate::table(), base, size, write != 0).unwrap_or(true) as i32
}

/// Lock-free reads (patch 0275, vmseq.rs): `VMMATE_RUST_VM_NOLOCK=0` sends every query and buffer
/// check through the virtual mutex again (read once in `vmm_vm_init`; default on).
static NOLOCK: AtomicU32 = AtomicU32::new(0);
/// `VMMATE_RUST_VM_STATS=1`: the lock-free counters below are kept (off: no shared-line writes
/// on the lock-free path).
static STATS: AtomicU32 = AtomicU32::new(0);
/// Lock-free answers, and lock-free reads that sent the caller to the mutex.
static NOLOCK_HITS: AtomicU64 = AtomicU64::new(0);
static NOLOCK_MISSES: AtomicU64 = AtomicU64::new(0);

/// The writer sections every lock-free read checks against (vmseq.rs). Alone on its line.
static SEQ: crate::vmseq::Seq = crate::vmseq::Seq::new();

/// ntdll took `virtual_mutex` (every hold, nested ones and the signal handlers' included): a writer
/// section begins. Async-signal-safe (one atomic add and a fence).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_seq_enter() {
    SEQ.enter();
}

/// ntdll is about to release `virtual_mutex`: the writer section ends. Async-signal-safe. An
/// unbalanced leave (a hold the sections never counted) turns the lock-free reads off for the
/// rest of the process: reads during that hold were already accepted.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_seq_leave() {
    if SEQ.leave() {
        NOLOCK.store(0, Ordering::Relaxed);
    }
}

fn nolock_count(hit: bool) {
    if STATS.load(Ordering::Relaxed) == 0 {
        return;
    }
    let counter = if hit { &NOLOCK_HITS } else { &NOLOCK_MISSES };
    counter.fetch_add(1, Ordering::Relaxed);
}

/// [`vmm_vm_query`] without the virtual mutex and without blocking signals: the answer read
/// between two writer sections, or 1 (`VMM_VM_FALLBACK`: take the mutex and ask
/// `vmm_vm_query`) when a section was open or kept changing the map during the read, for
/// SEC_RESERVE views, when the map is broken, or when the lock-free path is off.
///
/// # Safety
/// `out` is valid for writes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vm_query_nolock(addr: usize, limit: usize, out: *mut Mbi) -> u32 {
    if NOLOCK.load(Ordering::Relaxed) == 0 || mode() != MODE_ON {
        return FALLBACK;
    }
    let mut m = Mbi::default();
    let st = SEQ
        .read(crate::vmseq::TRIES, || {
            if BROKEN.load(Ordering::Relaxed) != 0 {
                return FALLBACK;
            }
            let map = vmquery::Racy(core::ptr::addr_of!(SPACE));
            vmquery::query(&map, crate::table(), addr, limit, &mut m)
        })
        .unwrap_or(FALLBACK);
    if st == FALLBACK {
        nolock_count(false);
        return FALLBACK;
    }
    nolock_count(true);
    // SAFETY: caller contract.
    unsafe { *out = m };
    st
}

/// [`vmm_vm_check_access`] without the virtual mutex: 1 or 0 as it, or -1 (take the mutex and ask
/// `vmm_vm_check_access`) when a writer section was open or kept changing the map during the
/// read, or when the lock-free path is off.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_check_access_nolock(base: usize, size: usize, write: i32) -> i32 {
    if NOLOCK.load(Ordering::Relaxed) == 0 || mode() != MODE_ON {
        return -1;
    }
    let r = SEQ.read(crate::vmseq::TRIES, || {
        if BROKEN.load(Ordering::Relaxed) != 0 {
            return Ok(true);
        }
        let map = vmquery::Racy(core::ptr::addr_of!(SPACE));
        vmquery::check_access(&map, crate::table(), base, size, write != 0)
    });
    match r {
        Some(Ok(ok)) => {
            nolock_count(true);
            ok as i32
        }
        _ => {
            nolock_count(false);
            -1
        }
    }
}

/// Counters: [rust answers, fallbacks, verified, mismatches, views, broken, live write-watch
/// fingerprints, fingerprints taken, compared, overflowed, free-area searches, host-region
/// lookups, failed fixed mappings, retried searches, lock-free answers, lock-free reads sent to
/// the mutex (these two only with VMMATE_RUST_VM_STATS=1), unbalanced writer-section leaves
/// repaired (vmseq.rs), then the carrier counters ([`crate::carrier::stats`])]; returns how many were written (at most `count`).
///
/// # Safety
/// `out` is valid for `count` u64 writes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vm_stats(out: *mut u64, count: usize) -> usize {
    // Called without the virtual mutex (the exit-time stats line, tests): only atomics in
    // statics of their own, never SPACE or PRINTS themselves.
    let v = [
        QUERIES.load(Ordering::Relaxed),
        FALLBACKS.load(Ordering::Relaxed),
        VERIFIED.load(Ordering::Relaxed),
        MISMATCHES.load(Ordering::Relaxed),
        VIEWS.get(),
        BROKEN.load(Ordering::Relaxed) as u64,
        WW[0].get(),
        WW[1].get(),
        WW[2].get(),
        WW[3].get(),
        PLACE.searches.get(),
        PLACE.lookups.get(),
        PLACE.collisions.get(),
        PLACE.retries.get(),
        NOLOCK_HITS.load(Ordering::Relaxed),
        NOLOCK_MISSES.load(Ordering::Relaxed),
        SEQ.underflows(),
    ];
    let c = crate::carrier::stats();
    let mut all = [0u64; STATS_LEN];
    all[..v.len()].copy_from_slice(&v);
    all[v.len()..].copy_from_slice(&c);
    let v = all;
    let n = count.min(v.len());
    // SAFETY: caller contract.
    unsafe { core::ptr::copy_nonoverlapping(v.as_ptr(), out, n) };
    n
}

/// Verify mode, at process exit: one summary line if anything was compared.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vm_report() {
    if mode() != MODE_VERIFY {
        return;
    }
    let (mut a, mut b, mut c, mut d) = ([0u8; 18], [0u8; 18], [0u8; 18], [0u8; 18]);
    say(&[
        b"vmmate-vm: verify summary: compared ",
        hex(VERIFIED.load(Ordering::Relaxed), &mut a),
        b" mismatches ",
        hex(MISMATCHES.load(Ordering::Relaxed), &mut b),
        b" fallbacks ",
        hex(FALLBACKS.load(Ordering::Relaxed), &mut c),
        b" broken ",
        hex(BROKEN.load(Ordering::Relaxed) as u64, &mut d),
        b"\n",
    ]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vmplace::AREAS_MAX;

    fn reset(m: i32) {
        MODE.store(m as u32, Ordering::Relaxed);
        BROKEN.store(0, Ordering::Relaxed);
        vmm_vm_reserved_clear();
    }

    fn fill_reserved() -> i32 {
        for i in 0..AREAS_MAX {
            vmm_vm_reserved_push(0x1_0000_0000 + i * 0x20000, 0x10000);
        }
        vmm_vm_reserved_push(0x7f00_0000_0000, 0x10000)
    }

    /// The only test touching vm.rs's statics (MODE, BROKEN, AREAS, the verify counters): both
    /// findings of the V2 review in one sequence, so no other test sees the modes it sets.
    #[test]
    fn owned_flag_and_reserved_overflow() {
        // the default mode: owned until anything breaks the map, however it broke
        reset(MODE_ON);
        assert_eq!(vmm_vm_owned(), 1);
        broken(b"test", 0);
        assert_eq!(vmm_vm_owned(), 0);
        reset(MODE_ON);
        assert_eq!(fill_reserved(), 0);
        assert_eq!(BROKEN.load(Ordering::Relaxed), 1);
        assert_eq!(vmm_vm_owned(), 0);

        // verify: an overflowing copy stops only the reserved-area checks
        reset(MODE_VERIFY);
        assert_eq!(vmm_vm_owned(), 0);
        assert_eq!(fill_reserved(), 0);
        assert_eq!(BROKEN.load(Ordering::Relaxed), 0);
        let v = VERIFIED.load(Ordering::Relaxed);
        assert_eq!(vmm_vm_find_verify(2, 0x1_0000_0000, 0, 0), 0);
        assert_eq!(VERIFIED.load(Ordering::Relaxed), v);
        assert_eq!(vmm_vm_find_verify(0, 0x1234_0000, 0, 0), 0);
        assert_eq!(VERIFIED.load(Ordering::Relaxed), v + 1);
        // a refresh that fits checks them again (Wine says 0, the copy says 1: a mismatch)
        vmm_vm_reserved_clear();
        assert_eq!(vmm_vm_reserved_push(0x1_0000_0000, 0x10000), 0);
        assert_eq!(vmm_vm_find_verify(2, 0x1_0000_0000, 0, 1), 0);
        assert_eq!(vmm_vm_find_verify(2, 0x1_0000_0000, 0, 0), 1);
        assert_eq!(VERIFIED.load(Ordering::Relaxed), v + 3);

        reset(MODE_OFF);
    }
}
