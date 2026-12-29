// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K6e: system APCs never run on top of host library code a signal interrupted.
//!
//! The wineserver hands system APCs (another process mapping a view, allocating or freeing memory,
//! duplicating a handle in this one: `APC_MAP_VIEW`, `APC_VIRTUAL_*`, `APC_DUP_HANDLE`, ...) to a
//! thread that waits interruptibly or is suspended; with none, it sends a thread SIGUSR1, the
//! signal it also suspends threads with. Wine's SIGUSR1 handler (`wait_suspend`, a
//! `SELECT_INTERRUPTIBLE` select) then ran the APCs inside the handler, whatever the thread was
//! doing. Inside a system call the thread may be in the host allocator (`free` under `NtClose`'s
//! listing-cache release, `malloc` under a directory read) or in `snprintf` (`localeconv_l`): the
//! APC's own `malloc`/`snprintf` took the same `os_unfair_lock` again and macOS aborted the
//! process ("Trying to recursively lock an os_unfair_lock", 17 reports 10-27..10-30,
//! docs/compat/mac-crashes-20261030.md #1/#2).
//!
//! [`vmm_kapc_safe`] decides, from the interrupted thread's registers and frame chain, whether
//! running APCs there is safe. K6h (review of K6e-K6g): a deny list. The APCs' own code (ntdll.so,
//! vmmate-nt, the kernel traps, `pthread_create`) takes the locks of a few system libraries
//! only, so a point is unsafe when a frame (pc, lr, the frame records up to the syscall frame) is
//! in one of them: libsystem_malloc, libdyld, dyld, libobjc (these hold an internal lock across
//! their calls, kernel traps included: the allocator maps pages under its magazine lock), or in
//! libsystem_pthread, libsystem_c or libsystem_info above anything but a kernel trap (a
//! `pthread_cond_wait` blocked in `__psynch_cvwait`, a `nanosleep`, `getaddrinfo` waiting on a
//! Mach reply hold nothing an APC takes; `pthread_create` in the middle of its thread-list update,
//! `snprintf` in `localeconv_l` do). K6k (review): "in a kernel trap" is exact: the interrupted pc
//! is in libsystem_kernel right after an `svc #0x80` (the trap's return point), not anywhere in
//! that image. Everything else runs the APCs in place, as Wine
//! does: a unix library blocked in a framework (CoreAudio, CFRunLoop, Metal, IOKit, a socket
//! `poll`) holds that framework's locks, which an APC never takes. The first allow-list (only
//! ntdll.so, libsystem_kernel, libsystem_platform) deferred every such thread, and one that
//! went straight back into a long wait sat on a foreign VirtualAllocEx or CreateRemoteThread
//! until it ended; the wineserver now also moves a deferring thread's process-wide APCs to
//! another thread (engine patch patches-arm64ec/0023, `vmm_reroute_system_apcs`).
//!
//! An unsafe point: the handler still waits out a suspension (the context is reported,
//! `GetThreadContext` answers), but without `SELECT_INTERRUPTIBLE`, and the APCs run when the
//! system call or unix call returns (the dispatcher checks `thread_data->vmm_kapc_pending`) or
//! before the thread's next blocking wait ([`poll`]).
//!
//! K6f: a held thread (suspended in that non-interruptible wait) still answers an injector. When a
//! system APC has no other thread to go to (every thread of the process suspended: VirtualAllocEx
//! or CreateRemoteThread before ResumeThread), the wineserver ends the hold
//! (`VMM_STATUS_KAPC_ROLL`); the thread finishes its system call and waits the suspension out at
//! its end, with `SELECT_INTERRUPTIBLE` (design §11.1, `tests/engine/kapcinject.c`).
//!
//! `VMMATE_NT_KAPC=0` (or `VMMATE_NT=0`) restores Wine's behaviour. Before ntdll.so's table 0 is
//! installed (the first moments of a process) every point counts as safe, as in Wine.
//!
//! [`vmm_kapc_safe`] is async-signal-safe: it reads the interrupted stack and atomics only.

#[cfg(target_vendor = "apple")]
use core::sync::atomic::AtomicBool;
use core::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};

/// Image slots: ntdll.so itself (the dispatchers that call unix code), libsystem_kernel (the
/// traps), libsystem_pthread, then the deny list.
const OWN: usize = 0;
const KERNEL: usize = 1;
const PTHREAD: usize = 2;
const DENY: usize = 3;
/// Images that hold an internal lock a system APC's own code takes again (path suffixes; found
/// at [`init`] and as they load). dyld is not in dyld's image list: [`init`] finds it apart.
/// The first [`SOFT`] ones, like libsystem_pthread, only above anything but a kernel trap.
const DENY_NAMES: [&[u8]; 6] = [
    b"/libsystem_c.dylib",
    b"/libsystem_info.dylib",
    b"/libsystem_malloc.dylib",
    b"/libdyld.dylib",
    b"/libobjc.A.dylib",
    b"/usr/lib/dyld",
];
/// K6k (review): libsystem_c and libsystem_info hold the locks an APC takes (the locale lock under
/// `snprintf`) only between kernel traps; a thread blocked in one of their traps (`nanosleep`,
/// `usleep`, `system`, a libinfo lookup's Mach reply) runs the APCs in place.
///
/// Invariant (what makes that rule sound): APC code never takes a libc (libsystem_c) or
/// libinfo (libsystem_info) lock that one of their functions can hold across a kernel trap: no
/// `getaddrinfo`/`getpwnam`-style lookups, `system`/`popen`, stdio `FILE` locks or other
/// libsystem_c/libsystem_info calls that lock while they wait, from any system APC path
/// (ntdll.so's APC handlers, vmmate-nt, the server reroute). A new APC that needs such a call
/// must move libsystem_c/libsystem_info out of the first [`SOFT`] entries of [`DENY_NAMES`].
const SOFT: usize = 2;
#[cfg(target_vendor = "apple")]
const DYLD: usize = DENY + 5;
const IMAGES: usize = DENY + DENY_NAMES.len();
/// `[start, end)` of each image's `__TEXT` (0, 0: not found).
static RANGES: [[AtomicU64; 2]; IMAGES] =
    [const { [AtomicU64::new(0), AtomicU64::new(0)] }; IMAGES];
/// 1 once [`init`] found the images and the switch is on.
static ON: AtomicU8 = AtomicU8::new(0);

/// Decisions: in place (safe), deferred (unsafe), walks cut at [`MAX_FRAMES`], in place because
/// the thread was in a wait's window ([`wait_begin`]), waits that polled again for a deferral
/// that came after their poll.
static STATS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
const IN_PLACE: usize = 0;
const DEFERRED: usize = 1;
const DEEP: usize = 2;
const WINDOW: usize = 3;
const REPOLL: usize = 4;

/// Two per-thread values the SIGUSR1 handler reads (pthread values: no lazy TLS in a
/// handler), their keys packed 16 bits each, | [`MADE`]; made by [`init`] (thread context),
/// before the first deferral can happen. `win`: nonzero while the thread is between a blocking
/// wait's last poll and its kernel trap ([`wait_begin`]..[`wait_end`]). `def`: 1 from a deferral
/// until the next [`poll`]. Each is written by one side only, with a constant or a saved value,
/// never read-modify-written across an interrupt (as in `sync::signals`).
static SLOTS: AtomicU64 = AtomicU64::new(0);
const MADE: u64 = 1 << 63;

#[derive(Clone, Copy)]
struct Slots {
    win: libc::pthread_key_t,
    def: libc::pthread_key_t,
}

/// The slots, once made (async-signal-safe: one load).
fn slots() -> Option<Slots> {
    let v = SLOTS.load(Ordering::Acquire);
    (v & MADE != 0).then_some(Slots {
        win: (v & 0xffff) as libc::pthread_key_t,
        def: (v >> 16 & 0xffff) as libc::pthread_key_t,
    })
}

/// Makes the slots' keys (once; thread context only).
fn make_slots() {
    if slots().is_some() {
        return;
    }
    let mut k: [libc::pthread_key_t; 2] = [0; 2];
    for i in 0..k.len() {
        // SAFETY: plain libc call, no destructor.
        let failed = unsafe { libc::pthread_key_create(&mut k[i], None) } != 0;
        if failed || k[i] > 0xffff {
            let made = if failed { i } else { i + 1 };
            for &key in &k[..made] {
                // SAFETY: our unused keys.
                unsafe { libc::pthread_key_delete(key) };
            }
            return;
        }
    }
    #[allow(
        clippy::unnecessary_cast,
        reason = "pthread_key_t is a u64 on Darwin, a u32 on Linux"
    )]
    let packed = k[0] as u64 | (k[1] as u64) << 16 | MADE;
    if SLOTS
        .compare_exchange(0, packed, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        for key in k {
            // SAFETY: our unused keys.
            unsafe { libc::pthread_key_delete(key) };
        }
    }
}

#[inline]
fn get(k: libc::pthread_key_t) -> usize {
    // SAFETY: a key made by make_slots; TSD access is async-signal-safe on Darwin.
    unsafe { libc::pthread_getspecific(k) as usize }
}

#[inline]
fn set(k: libc::pthread_key_t, v: usize) {
    // SAFETY: as above (a store into this thread's own slot).
    unsafe { libc::pthread_setspecific(k, core::ptr::without_provenance::<libc::c_void>(v)) };
}

/// Frame records followed before giving up (and deferring).
pub const MAX_FRAMES: usize = 128;

/// The lowest bytes of the kernel stack that may hold a frame record start this far above its
/// base: the guard page below it (16 KiB, the host page) is never read.
const GUARD: u64 = 0x4000;

/// Addresses as code pointers (no pointer-authentication bits: arm64, not arm64e, processes).
const ADDR_MASK: u64 = 0x0000_ffff_ffff_ffff;

fn inside(slot: usize, a: u64) -> bool {
    let r = &RANGES[slot];
    // K6k (review): the start with Acquire (`store` publishes it with Release after the end), so
    // a reader that sees a start sees its image's end, not a stale or zero one
    let s = r[0].load(Ordering::Acquire);
    let e = r[1].load(Ordering::Relaxed);
    s != 0 && a >= s && a < e
}

/// `svc #0x80`, the instruction of every Darwin kernel trap (BSD and Mach).
const SVC_0X80: u32 = 0xd400_1001;

/// K6k (review): the thread is in a kernel trap: `pc` is in libsystem_kernel right after an
/// `svc #0x80` (where a signal finds a thread a trap blocked). Anywhere else in that image (the
/// trap wrappers' error paths, `mach_msg`'s retry loop, the instruction before the trap) holds
/// no less than its caller does. Reads one instruction of libsystem_kernel's `__TEXT`.
fn in_trap(pc: u64) -> bool {
    let pc = pc & ADDR_MASK;
    let s = RANGES[KERNEL][0].load(Ordering::Acquire);
    if !inside(KERNEL, pc) || pc & 3 != 0 || pc < s.saturating_add(4) {
        return false;
    }
    // SAFETY: [pc - 4, pc) is inside libsystem_kernel's mapped __TEXT (checked just above).
    unsafe { core::ptr::read_volatile((pc - 4) as *const u32) == SVC_0X80 }
}

/// A frame at `a` holds a lock an APC may take: in a deny-listed image, or in libsystem_pthread,
/// libsystem_c or libsystem_info unless the thread is in a kernel trap (`trap`).
fn unsafe_at(a: u64, trap: bool) -> bool {
    let a = a & ADDR_MASK;
    (DENY + SOFT..IMAGES).any(|i| inside(i, a))
        || (!trap && (inside(PTHREAD, a) || (DENY..DENY + SOFT).any(|i| inside(i, a))))
}

/// The walk itself: `Ok` when no frame (pc, lr, every frame record's return address between `fp`
/// and `hi`, the syscall frame) is unsafe. Frame records must lie in `[lo + GUARD, hi)`, 16-byte
/// aligned, each above the previous one. The chain may leave the kernel stack only out of a
/// function the dispatcher called (its return address in ntdll.so), or at once (the interrupted
/// code is the dispatcher's or a leaf it called: pc and lr decided); anywhere else it is not a
/// chain to trust. K6k (review): a frame pointer into the stack's lowest [`GUARD`] bytes (the
/// guard page, or a stack about to overflow into it) is not one either: deferred, never read.
///
/// # Safety
/// `[lo + GUARD, hi)` is readable memory (the thread's kernel stack below its syscall frame).
unsafe fn walk(pc: u64, lr: u64, fp: u64, lo: u64, hi: u64) -> Result<(), usize> {
    let trap = in_trap(pc);
    if unsafe_at(pc, trap) || unsafe_at(lr, trap) {
        return Err(DEFERRED);
    }
    let low = lo.saturating_add(GUARD);
    let guard = |fp: u64| fp >= lo && fp < low;
    let record = |fp: u64| fp >= low && fp < hi && fp & 15 == 0 && hi - fp >= 16;
    if guard(fp) {
        return Err(DEFERRED);
    }
    if !record(fp) {
        return Ok(()); // the dispatcher's own code or a leaf it called: pc and lr decided
    }
    let mut fp = fp;
    for _ in 0..MAX_FRAMES {
        // SAFETY: [fp, fp + 16) is inside [lo, hi) (caller contract).
        let (next, ret) = unsafe { (*(fp as *const u64), *((fp + 8) as *const u64)) };
        if unsafe_at(ret, trap) {
            return Err(DEFERRED);
        }
        if next == 0 {
            return Ok(()); // the end of the chain (a thread's first frame)
        }
        if guard(next) {
            return Err(DEFERRED);
        }
        if !record(next) {
            // leaving the kernel stack: only out of a function the dispatcher called
            return if inside(OWN, ret & ADDR_MASK) {
                Ok(())
            } else {
                Err(DEFERRED)
            };
        }
        if next <= fp {
            return Err(DEFERRED); // a record that does not lead up: not a chain to trust
        }
        fp = next;
    }
    Err(DEEP)
}

/// K6h: `VMMATE_NT_KAPC=all` (probes): every point counts as unsafe, so a probe can put a
/// deferring thread into any blocking call (`tests/engine/kapcunix.c`).
static ALL: AtomicU8 = AtomicU8::new(0);

/// K6h: sets the probes' defer-everywhere switch (with [`init`] on).
pub fn set_defer_all(all: bool) {
    ALL.store(u8::from(all), Ordering::Relaxed);
}

/// From the SIGUSR1 handler of a thread inside a system call: 1 when the system APCs may run
/// in the handler (Wine's way), 0 when the handler must wait without them and leave them to the
/// system call's return. `pc`, `lr`, `fp` are the interrupted registers, `[lo, hi)` the
/// thread's kernel stack up to its syscall frame (its lowest [`GUARD`] bytes are not read).
///
/// # Safety
/// `[lo, hi)` is readable memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_kapc_safe(pc: u64, lr: u64, fp: u64, lo: u64, hi: u64) -> u32 {
    // K6k (review): Acquire, paired with `init`'s Release: the ranges it stored are seen
    if ON.load(Ordering::Acquire) == 0 {
        return 1;
    }
    let all = ALL.load(Ordering::Relaxed) != 0;
    // Between a wait's last poll and its trap the thread runs only vmmate-nt's code and
    // the trap's wrapper (libsystem_kernel), which hold no lock an APC takes: in place, as in the
    // trap itself. A deferral there waited for the wait's end (the server sends no second
    // signal), and a wait with no end hung the APC's caller (apcinit under load).
    let slots = slots();
    if !all && slots.is_some_and(|s| get(s.win) != 0) {
        STATS[WINDOW].fetch_add(1, Ordering::Relaxed);
        return 1;
    }
    let decided = if all {
        Err(DEFERRED)
    } else {
        // SAFETY: caller contract ([lo + GUARD, hi) is part of [lo, hi)).
        unsafe { walk(pc, lr, fp, lo, hi) }
    };
    match decided {
        Ok(()) => {
            STATS[IN_PLACE].fetch_add(1, Ordering::Relaxed);
            1
        }
        Err(k) => {
            STATS[DEFERRED].fetch_add(1, Ordering::Relaxed);
            if k == DEEP {
                STATS[DEEP].fetch_add(1, Ordering::Relaxed);
            }
            if let Some(s) = slots {
                set(s.def, 1);
            }
            0
        }
    }
}

/// K6f: ntdll's `vmm_kapc_poll` (runs a thread's deferred system APCs when it has some), set by
/// ntdll at the first deferral; 0 until then.
static POLL: AtomicUsize = AtomicUsize::new(0);

/// K6f: ntdll registers its poll (idempotent; null clears it).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_kapc_set_poll(f: Option<unsafe extern "C" fn()>) {
    POLL.store(f.map_or(0, |f| f as usize), Ordering::Release);
}

/// K6f: a thread about to block in one of K3's waits runs the system APCs a signal deferred
/// (a deferral on the way into a long wait would otherwise wait for the wait's end). Thread
/// waits only (`os::blocking`), never the dispatcher lock's waits or a signal handler.
/// K6h (review): never inside K3's dispatcher lock or a port fetch either (`sync::signals`
/// holds Wine's signals back there; an APC's own sync calls would take the lock again).
/// K6h: `VMMATE_NT_KAPC=all` also turns the poll off: a deferring thread's blocking wait then
/// stands for a unix library's (a probe's model of a thread that never comes back by itself).
pub fn poll() {
    if crate::sync::signals::inside() || ALL.load(Ordering::Relaxed) != 0 {
        return;
    }
    if let Some(s) = slots() {
        set(s.def, 0);
    }
    let p = POLL.load(Ordering::Acquire);
    if p != 0 {
        // SAFETY: only `vmm_kapc_set_poll` stores here, from an `unsafe extern "C" fn()`.
        let f: unsafe extern "C" fn() =
            unsafe { core::mem::transmute::<usize, unsafe extern "C" fn()>(p) };
        // SAFETY: ntdll's poll, on a thread outside any handler (K3 thread waits).
        unsafe { f() };
    }
}

/// A thread about to block (K3's waits, msync's ulock waits), after its idle hook,
/// right before the call: opens the wait's window, in which a SIGUSR1 runs the system APCs in
/// place ([`vmm_kapc_safe`]). A deferral that came after the thread's last [`poll`] (`def`) is
/// polled first: [`poll`] ran before it, and the server sends no second signal for it. Returns
/// the window's previous value for [`wait_end`] (a wait nested in an APC the handler ran in
/// place restores its caller's window).
pub fn wait_begin() -> usize {
    let Some(s) = slots() else { return 0 };
    let prev = get(s.win);
    if ALL.load(Ordering::Relaxed) != 0 {
        return prev;
    }
    loop {
        set(s.win, 1);
        if get(s.def) == 0 {
            return prev;
        }
        set(s.win, prev);
        STATS[REPOLL].fetch_add(1, Ordering::Relaxed);
        if crate::sync::signals::inside() {
            return prev;
        }
        poll();
    }
}

/// The wait's call returned: its window closes.
pub fn wait_end(prev: usize) {
    if let Some(s) = slots() {
        set(s.win, prev);
    }
}

/// [`wait_begin`] for ntdll's own blocking waits (msync's ulock waits).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_kapc_wait_begin() -> usize {
    wait_begin()
}

/// [`wait_end`] for ntdll's own blocking waits.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_kapc_wait_end(prev: usize) {
    wait_end(prev)
}

/// The counters: in place, deferred, deferred because the chain was deeper than
/// [`MAX_FRAMES`], in place in a wait's window, waits that polled again (5 values).
///
/// # Safety
/// `out` writable for 5 values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_kapc_stats(out: *mut u64) {
    for (i, s) in STATS.iter().enumerate() {
        // SAFETY: caller contract.
        unsafe { *out.add(i) = s.load(Ordering::Relaxed) };
    }
}

/// `__TEXT` of the Mach-O image loaded at `base`: `(start, end)`.
///
/// # Safety
/// `base` is a loaded image's `mach_header_64`.
#[cfg(target_vendor = "apple")]
unsafe fn text_range(base: *const u8) -> Option<(u64, u64)> {
    const MH_MAGIC_64: u32 = 0xfeed_facf;
    const LC_SEGMENT_64: u32 = 0x19;
    // SAFETY: caller contract (a mach_header_64: magic, cputype, cpusubtype, filetype, ncmds,
    // sizeofcmds, flags, reserved; then the load commands).
    unsafe {
        let h = base as *const u32;
        if *h != MH_MAGIC_64 {
            return None;
        }
        let ncmds = *h.add(4);
        let mut lc = base.add(32);
        for _ in 0..ncmds.min(256) {
            let cmd = *(lc as *const u32);
            let size = *(lc as *const u32).add(1);
            if cmd == LC_SEGMENT_64 {
                let name = core::slice::from_raw_parts(lc.add(8), 16);
                if name.starts_with(b"__TEXT\0") {
                    // the header is the segment's start: its slid address is `base`
                    let vmsize = *(lc.add(32) as *const u64);
                    return Some((base as u64, base as u64 + vmsize));
                }
            }
            if size < 8 {
                return None;
            }
            lc = lc.add(size as usize);
        }
        None
    }
}

/// The image containing `addr`: its `__TEXT` range and file name.
#[cfg(target_vendor = "apple")]
fn image_of(addr: *const libc::c_void) -> Option<(u64, u64, &'static [u8])> {
    // SAFETY: Dl_info is plain data (pointers and integers); all zeroes is a valid value.
    let mut info: libc::Dl_info = unsafe { core::mem::zeroed() };
    // SAFETY: dladdr with an out struct; not a signal handler (process set-up).
    if unsafe { libc::dladdr(addr, &mut info) } == 0 || info.dli_fbase.is_null() {
        return None;
    }
    // SAFETY: dli_fbase is the image's mach header; dli_fname a NUL-terminated path owned by dyld.
    unsafe {
        let (s, e) = text_range(info.dli_fbase as *const u8)?;
        let name = if info.dli_fname.is_null() {
            &b""[..]
        } else {
            core::ffi::CStr::from_ptr(info.dli_fname).to_bytes()
        };
        Some((s, e, name))
    }
}

#[cfg(target_vendor = "apple")]
fn sym(name: &core::ffi::CStr) -> *const libc::c_void {
    // SAFETY: dlsym of a NUL-terminated name in the default search scope.
    unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) as *const libc::c_void }
}

#[cfg(target_vendor = "apple")]
fn store(slot: usize, (s, e): (u64, u64)) {
    // end first: a reader that sees the start sees a range no wider than the image
    RANGES[slot][1].store(e, Ordering::Relaxed);
    RANGES[slot][0].store(s, Ordering::Release);
}

#[cfg(target_vendor = "apple")]
unsafe extern "C" {
    fn _dyld_register_func_for_add_image(f: extern "C" fn(*const u8, isize));
    fn _dyld_image_count() -> u32;
    fn _dyld_get_image_header(i: u32) -> *const u8;
    fn _dyld_get_image_name(i: u32) -> *const libc::c_char;
    static mach_task_self_: u32;
    fn task_info(task: u32, flavor: u32, info: *mut u32, count: *mut u32) -> i32;
}

/// A deny-listed image by its path: its slot gets the image's `__TEXT`.
///
/// # Safety
/// `header` is a loaded image's mach header.
#[cfg(target_vendor = "apple")]
unsafe fn note_image(header: *const u8, path: &[u8]) {
    if header.is_null() {
        return;
    }
    if let Some(i) = DENY_NAMES[..DYLD - DENY]
        .iter()
        .position(|n| path.ends_with(n))
    {
        // SAFETY: caller contract.
        if let Some(r) = unsafe { text_range(header) } {
            store(DENY + i, r);
        }
    }
}

/// dyld's callback for each image loaded (and, at registration, each one loaded before).
#[cfg(target_vendor = "apple")]
extern "C" fn image_added(header: *const u8, _slide: isize) {
    // SAFETY: Dl_info is plain data; all zeroes is a valid value.
    let mut info: libc::Dl_info = unsafe { core::mem::zeroed() };
    // SAFETY: dladdr of the image's own header (dyld allows it from this callback).
    if unsafe { libc::dladdr(header as *const libc::c_void, &mut info) } == 0
        || info.dli_fname.is_null()
    {
        return;
    }
    // SAFETY: a NUL-terminated path owned by dyld; `header` is the loaded image's header.
    unsafe { note_image(header, core::ffi::CStr::from_ptr(info.dli_fname).to_bytes()) };
}

/// dyld's own mach header (`TASK_DYLD_INFO`: `dyld_all_image_infos.dyldImageLoadAddress`).
#[cfg(target_vendor = "apple")]
fn dyld_header() -> *const u8 {
    const TASK_DYLD_INFO: u32 = 17;
    // all_image_info_addr (u64), all_image_info_size (u64), format (i32): 5 natural_t
    let mut info = [0u32; 6];
    let mut count: u32 = 5;
    // SAFETY: task_info writes at most `count` words into `info`; mach_task_self_ is the task port.
    let kr = unsafe {
        task_info(
            mach_task_self_,
            TASK_DYLD_INFO,
            info.as_mut_ptr(),
            &mut count,
        )
    };
    if kr != 0 {
        return core::ptr::null();
    }
    let addr = info[0] as u64 | (info[1] as u64) << 32;
    if addr == 0 {
        return core::ptr::null();
    }
    // SAFETY: dyld_all_image_infos (version 15+): dyldImageLoadAddress at offset 32.
    unsafe { *((addr + 32) as *const *const u8) }
}

/// Registered with dyld (once a process: a registration cannot be undone).
#[cfg(target_vendor = "apple")]
static REGISTERED: AtomicBool = AtomicBool::new(false);

/// Finds the images (from `vmm_nt_install` table 0, before any other Win32 thread runs; the
/// deny-listed ones loaded later as dyld adds them). `on` false (`VMMATE_NT_KAPC=0`,
/// `VMMATE_NT=0`) keeps Wine's behaviour. Returns the number of images found (0: off).
pub fn init(on: bool) -> usize {
    ON.store(0, Ordering::Relaxed);
    if !on {
        return 0;
    }
    #[cfg(target_vendor = "apple")]
    {
        // this library's own image (ntdll.so, which links vmmate-nt in), then the system
        // libraries by a symbol each and by name
        let own = image_of(init as *const libc::c_void);
        let kernel = image_of(sym(c"read")).filter(|i| i.2.ends_with(b"libsystem_kernel.dylib"));
        let pthread =
            image_of(sym(c"pthread_create")).filter(|i| i.2.ends_with(b"libsystem_pthread.dylib"));
        let (Some(own), Some(kernel)) = (own, kernel) else {
            return 0;
        };
        store(OWN, (own.0, own.1));
        store(KERNEL, (kernel.0, kernel.1));
        if let Some(p) = pthread {
            store(PTHREAD, (p.0, p.1));
        }
        // the deny list: the images loaded now, and (registered once) each one loaded later
        // SAFETY: dyld's image list; header and name of each index below the count.
        unsafe {
            for i in 0.._dyld_image_count() {
                let name = _dyld_get_image_name(i);
                if !name.is_null() {
                    note_image(
                        _dyld_get_image_header(i),
                        core::ffi::CStr::from_ptr(name).to_bytes(),
                    );
                }
            }
        }
        if !REGISTERED.swap(true, Ordering::AcqRel) {
            // SAFETY: a callback that lives as long as the process (a static function).
            unsafe { _dyld_register_func_for_add_image(image_added) };
        }
        let dyld = dyld_header();
        if !dyld.is_null() {
            // SAFETY: dyld's mach header.
            if let Some(r) = unsafe { text_range(dyld) } {
                store(DYLD, r);
            }
        }
        make_slots();
        ON.store(1, Ordering::Release);
        RANGES
            .iter()
            .filter(|r| r[0].load(Ordering::Relaxed) != 0)
            .count()
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::AtomicU32;
    use std::sync::Mutex;

    /// The ranges are process-wide: the tests that set them run one at a time.
    static LOCK: Mutex<()> = Mutex::new(());

    fn set(ranges: &[(usize, u64, u64)]) {
        for r in &RANGES {
            r[0].store(0, Ordering::Relaxed);
            r[1].store(0, Ordering::Relaxed);
        }
        for &(slot, s, e) in ranges {
            RANGES[slot][0].store(s, Ordering::Relaxed);
            RANGES[slot][1].store(e, Ordering::Relaxed);
        }
        ON.store(1, Ordering::Relaxed);
    }

    const SIZE: u64 = 0x1_0000;
    const OWN_A: u64 = 0x1_0000_1000; // ntdll.so
    const MALLOC_A: u64 = 0x2_0000_1000; // a deny-listed image (libsystem_malloc)
    const LIBC_A: u64 = 0x3_0000_1000; // a soft deny-listed image (libsystem_c)
    const PTHREAD_A: u64 = 0x4_0000_1000; // libsystem_pthread
    const OTHER: u64 = 0x5_0000_1000; // a unix library or a framework
    const NOP: u32 = 0xd503_201f;

    /// A fake libsystem_kernel: real memory (K6k: [`in_trap`] reads the instruction before pc).
    static KCODE: [u32; 8] = [NOP, SVC_0X80, NOP, NOP, SVC_0X80, NOP, NOP, NOP];

    /// The return point of a trap in the fake libsystem_kernel.
    fn trap_a() -> u64 {
        KCODE.as_ptr() as u64 + 8
    }

    /// Elsewhere in the fake libsystem_kernel: at the svc itself, after a nop.
    fn kernel_not_trap() -> [u64; 3] {
        let k = KCODE.as_ptr() as u64;
        [k + 4, k + 12, k] // the svc itself, after a nop, the image's first instruction
    }

    fn layout() {
        let k = KCODE.as_ptr() as u64;
        set(&[
            (OWN, OWN_A & !0xffff, (OWN_A & !0xffff) + SIZE),
            (DENY + 2, MALLOC_A & !0xffff, (MALLOC_A & !0xffff) + SIZE),
            (DENY, LIBC_A & !0xffff, (LIBC_A & !0xffff) + SIZE),
            (KERNEL, k, k + core::mem::size_of_val(&KCODE) as u64),
            (PTHREAD, PTHREAD_A & !0xffff, (PTHREAD_A & !0xffff) + SIZE),
        ]);
    }

    /// A fake kernel stack: frame records 32 bytes apart, chained upward, each with its return
    /// address; the last one's next is `last` (0: the end of the chain). [`GUARD`] bytes below
    /// the records; returns (stack, first record, lo, hi).
    fn stack(rets: &[u64], last: u64) -> (Vec<u64>, u64, u64, u64) {
        let pad = (GUARD / 8) as usize;
        let mut s = vec![0u64; pad + 64 + rets.len() * 4];
        let lo = s.as_ptr() as u64;
        let base = (lo + GUARD + 15) & !15;
        let first = ((base - lo) / 8) as usize;
        for (k, &r) in rets.iter().enumerate() {
            let at = first + k * 4;
            let next = if k + 1 < rets.len() {
                base + ((k + 1) * 32) as u64
            } else {
                last
            };
            s[at] = next;
            s[at + 1] = r;
        }
        let hi = lo + (s.len() * 8) as u64;
        (s, base, lo, hi)
    }

    fn safe(pc: u64, lr: u64, fp: u64, lo: u64, hi: u64) -> u32 {
        // SAFETY: [lo, hi) is a live stack image the test owns (or the walk leaves it).
        unsafe { vmm_kapc_safe(pc, lr, fp, lo, hi) }
    }

    #[test]
    fn walk_defers_on_denied_frames_only() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        layout();
        // a unix library blocked in a framework (pthread_cond_wait in a trap): in place
        let (_s, fp, lo, hi) = stack(&[OTHER, OTHER, OWN_A], 0);
        assert_eq!(safe(trap_a(), PTHREAD_A, fp, lo, hi), 1);
        // pthread code itself (not in a trap): deferred
        assert_eq!(safe(PTHREAD_A, OTHER, fp, lo, hi), 0);
        assert_eq!(safe(OTHER, PTHREAD_A, fp, lo, hi), 0);
        // the interrupted pc in the allocator, a leaf called from it, further up the chain
        assert_eq!(safe(MALLOC_A, OWN_A, fp, lo, hi), 0);
        assert_eq!(safe(trap_a(), MALLOC_A, fp, lo, hi), 0);
        let (_s, fp, lo, hi) = stack(&[OWN_A, MALLOC_A, OWN_A], 0);
        assert_eq!(safe(trap_a(), OWN_A, fp, lo, hi), 0);
        // a pthread frame under a trap, up the chain: in place; above other code: deferred
        let (_s, fp, lo, hi) = stack(&[PTHREAD_A, OTHER, OWN_A], 0);
        assert_eq!(safe(trap_a(), OTHER, fp, lo, hi), 1);
        assert_eq!(safe(OTHER, OTHER, fp, lo, hi), 0);
        // VMMATE_NT_KAPC=all (probes): everything deferred, and no poll
        set_defer_all(true);
        assert_eq!(safe(trap_a(), OTHER, fp, lo, hi), 0);
        set_defer_all(false);
        assert_eq!(safe(trap_a(), OTHER, fp, lo, hi), 1);
        ON.store(0, Ordering::Relaxed);
        // off: always Wine's way
        assert_eq!(safe(MALLOC_A, MALLOC_A, fp, lo, hi), 1);
    }

    /// K6k (review): libsystem_c / libsystem_info frames defer only outside a trap; the
    /// allocator always; "in a trap" is pc right after an svc in libsystem_kernel, nothing else.
    #[test]
    fn soft_deny_and_trap_exactness() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        layout();
        assert!(in_trap(trap_a()));
        for pc in kernel_not_trap() {
            assert!(!in_trap(pc), "{pc:#x}");
        }
        assert!(!in_trap(OTHER) && !in_trap(PTHREAD_A));
        // libsystem_c blocked in a trap (nanosleep): in place; libsystem_c itself running
        // (snprintf in localeconv_l): deferred
        let (_s, fp, lo, hi) = stack(&[LIBC_A, OTHER, OWN_A], 0);
        assert_eq!(safe(trap_a(), LIBC_A, fp, lo, hi), 1);
        assert_eq!(safe(LIBC_A, OTHER, fp, lo, hi), 0);
        assert_eq!(safe(OTHER, LIBC_A, fp, lo, hi), 0);
        // in libsystem_kernel but not at a trap's return point: no exemption
        for pc in kernel_not_trap() {
            assert_eq!(safe(pc, LIBC_A, fp, lo, hi), 0, "{pc:#x}");
            assert_eq!(safe(pc, PTHREAD_A, fp, lo, hi), 0, "{pc:#x}");
            assert_eq!(safe(pc, OTHER, fp, lo, hi), 0, "{pc:#x}"); // the libc frame up the chain
        }
        // the allocator stays denied in a trap (it maps pages under its magazine lock)
        let (_s, fp, lo, hi) = stack(&[MALLOC_A, OTHER, OWN_A], 0);
        assert_eq!(safe(trap_a(), MALLOC_A, fp, lo, hi), 0);
        assert_eq!(safe(trap_a(), OTHER, fp, lo, hi), 0);
        ON.store(0, Ordering::Relaxed);
    }

    #[test]
    fn walk_edges() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        layout();
        // the chain leaves the kernel stack out of a function the dispatcher called: in place
        let (_s, fp, lo, hi) = stack(&[OTHER, OWN_A], 0x10);
        assert_eq!(safe(trap_a(), OTHER, fp, lo, hi), 1);
        // anywhere else: deferred (a frame pointer out of range on a later record)
        let (_s, fp, lo, hi) = stack(&[OTHER, OTHER], 0x10);
        assert_eq!(safe(trap_a(), OTHER, fp, lo, hi), 0);
        let (_s, fp, lo, hi) = stack(&[OTHER, OWN_A, OTHER], 0x18); // misaligned, below
        assert_eq!(safe(trap_a(), OTHER, fp, lo, hi), 0);
        // the first fp out of the stack or misaligned (the dispatcher itself): pc and lr decide
        assert_eq!(safe(OWN_A, OWN_A, 0x10, lo, hi), 1);
        assert_eq!(safe(OWN_A, OWN_A, fp + 8, lo, hi), 1);
        // K6k: a frame pointer into the guard region (the stack's lowest GUARD bytes) is not
        // read and not trusted: deferred, first or later in the chain
        assert_eq!(safe(OWN_A, OWN_A, lo, lo, hi), 0);
        assert_eq!(safe(OWN_A, OWN_A, lo + GUARD - 16, lo, hi), 0);
        let (_s, fp, lo, hi) = stack(&[OTHER, OWN_A], 0);
        let i = ((fp - lo) / 8) as usize;
        let mut s2 = _s;
        s2[i] = lo + 0x100; // the next record in the guard region
        assert_eq!(safe(trap_a(), OTHER, fp, lo, hi), 0);
        s2[i] = 0x10; // leaving the kernel stack out of a non-ntdll function: deferred as before
        assert_eq!(safe(trap_a(), OTHER, fp, lo, hi), 0);
        drop(s2);
        ON.store(0, Ordering::Relaxed);
    }

    #[test]
    fn walk_stops_on_loops_and_depth() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        layout();
        // a record pointing to itself
        let (mut s, fp, lo, hi) = stack(&[OTHER], 0);
        let i = ((fp - lo) / 8) as usize;
        s[i] = fp;
        assert_eq!(safe(trap_a(), OTHER, fp, lo, hi), 0);
        drop(s);
        // deeper than MAX_FRAMES: deferred
        let rets = [OTHER; MAX_FRAMES + 2];
        let (_s, fp, lo, hi) = stack(&rets, 0);
        let mut before = [0u64; 5];
        // SAFETY: a writable array of 5 values.
        unsafe { vmm_kapc_stats(before.as_mut_ptr()) };
        assert_eq!(safe(trap_a(), OTHER, fp, lo, hi), 0);
        let mut after = [0u64; 5];
        // SAFETY: a writable array of 5 values.
        unsafe { vmm_kapc_stats(after.as_mut_ptr()) };
        assert_eq!(after[DEEP] - before[DEEP], 1);
        ON.store(0, Ordering::Relaxed);
    }

    #[cfg(target_vendor = "apple")]
    #[test]
    fn init_finds_the_images() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(init(false), 0);
        assert_eq!(ON.load(Ordering::Relaxed), 0);
        let n = init(true);
        assert!(n >= 6, "{n}");
        let at = |s: &core::ffi::CStr| sym(s) as u64 & ADDR_MASK;
        // this test binary's code (vmmate-nt is linked in), a trap, pthread
        assert!(inside(OWN, init as *const () as usize as u64));
        assert!(inside(KERNEL, at(c"read")));
        assert!(inside(PTHREAD, at(c"pthread_mutex_lock")));
        // the allocator, libc's formatting, libinfo, dyld: denied; the trap and pthread under a
        // trap are not
        assert!(unsafe_at(at(c"malloc"), true));
        assert!(unsafe_at(at(c"snprintf"), false));
        assert!(unsafe_at(at(c"getpwuid"), false));
        // K6k: libc and libinfo under a trap (nanosleep, a lookup's Mach reply): in place
        assert!(!unsafe_at(at(c"nanosleep"), true));
        assert!(!unsafe_at(at(c"getpwuid"), true));
        assert!(RANGES[DYLD][0].load(Ordering::Relaxed) != 0);
        assert!(!unsafe_at(at(c"read"), false));
        assert!(!unsafe_at(at(c"pthread_mutex_lock"), true));
        assert!(unsafe_at(at(c"pthread_mutex_lock"), false));
        assert!(!unsafe_at(init as *const () as usize as u64, false));
        ON.store(0, Ordering::Relaxed);
        for r in &RANGES {
            r[0].store(0, Ordering::Relaxed);
            r[1].store(0, Ordering::Relaxed);
        }
    }

    /// K6k (review): where a signal really finds a thread a kernel trap blocked (macOS arm64):
    /// the handler's interrupted pc is a trap's return point ([`in_trap`]), for a BSD trap
    /// (`read` on an empty pipe) and the psynch one under `pthread_cond_wait`.
    #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
    #[test]
    fn in_trap_matches_a_blocked_thread() {
        use std::sync::atomic::AtomicU64 as A;
        static PC: A = A::new(0);
        extern "C" fn handler(_: i32, _: *mut libc::siginfo_t, uc: *mut libc::c_void) {
            // SAFETY: the kernel's ucontext for this signal (SA_SIGINFO), arm64 mcontext.
            let pc = unsafe { (*(*(uc as *mut libc::ucontext_t)).uc_mcontext).__ss.__pc };
            PC.store(pc, Ordering::SeqCst);
        }
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert!(init(true) >= 3);
        // SAFETY: a plain SA_SIGINFO handler for SIGUSR2 (async-signal-safe: one atomic store).
        unsafe {
            let mut sa: libc::sigaction = core::mem::zeroed();
            sa.sa_sigaction = handler as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO;
            assert_eq!(
                libc::sigaction(libc::SIGUSR2, &sa, core::ptr::null_mut()),
                0
            );
        }
        // runs `block` on a new thread, signals it once blocked: (the thread, the interrupted pc)
        let probe = |block: Box<dyn FnOnce() + Send>| {
            PC.store(0, Ordering::SeqCst);
            let (tx, rx) = std::sync::mpsc::channel();
            let t = std::thread::spawn(move || {
                // SAFETY: pthread_self of this thread.
                tx.send(unsafe { libc::pthread_self() } as usize).unwrap();
                block();
            });
            let th = rx.recv().unwrap() as libc::pthread_t;
            std::thread::sleep(std::time::Duration::from_millis(200)); // blocked by now
            // SAFETY: a live thread of this process (blocked until it is woken below).
            unsafe { libc::pthread_kill(th, libc::SIGUSR2) };
            for _ in 0..400 {
                if PC.load(Ordering::SeqCst) != 0 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            (t, PC.load(Ordering::SeqCst))
        };
        // a read on an empty pipe (woken by closing the write end)
        let mut fds = [0i32; 2];
        // SAFETY: a pipe into a two-int array.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let rd = fds[0];
        let (t, pc_read) = probe(Box::new(move || {
            let mut b = [0u8; 1];
            // SAFETY: read into a one-byte buffer; EINTR goes back into the trap.
            while unsafe { libc::read(rd, b.as_mut_ptr().cast(), 1) } < 0 {}
        }));
        // SAFETY: our own pipe's write end.
        unsafe { libc::close(fds[1]) };
        t.join().unwrap();
        // pthread_cond_wait (__psynch_cvwait), woken after the signal
        let pair = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let p2 = pair.clone();
        let (t, pc_cond) = probe(Box::new(move || {
            let mut go = p2.0.lock().unwrap();
            while !*go {
                go = p2.1.wait(go).unwrap();
            }
        }));
        *pair.0.lock().unwrap() = true;
        pair.1.notify_all();
        t.join().unwrap();
        assert!(in_trap(pc_read), "read: pc {pc_read:#x}");
        assert!(in_trap(pc_cond), "cond wait: pc {pc_cond:#x}");
        // SAFETY: our own pipe's read end; SIGUSR2 back to its default action.
        unsafe {
            libc::close(fds[0]);
            libc::signal(libc::SIGUSR2, libc::SIG_DFL);
        }
        ON.store(0, Ordering::Relaxed);
        for r in &RANGES {
            r[0].store(0, Ordering::Relaxed);
            r[1].store(0, Ordering::Relaxed);
        }
    }

    std::thread_local! {
        static POLLS: core::cell::Cell<u32> = const { core::cell::Cell::new(0) };
    }

    unsafe extern "C" fn count_poll() {
        POLLS.with(|c| c.set(c.get() + 1));
    }

    /// K6f: no hook, no call; a registered hook runs on each poll (and before each K3 thread
    /// wait); null clears it. Counted per thread: other tests' waits may run the hook meanwhile.
    /// K6h: not inside the dispatcher lock (signals held back).
    #[test]
    fn poll_hook() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        vmm_kapc_set_poll(None);
        poll();
        assert_eq!(POLLS.with(|c| c.get()), 0);
        vmm_kapc_set_poll(Some(count_poll));
        vmm_kapc_set_poll(Some(count_poll)); // idempotent
        poll();
        poll();
        assert_eq!(POLLS.with(|c| c.get()), 2);
        // a thread wait (word 1 != 0: returns at once, after the poll) and a lock wait (no poll)
        let w = AtomicU32::new(1);
        crate::sync::os::wait(&w, 0, false, None);
        assert_eq!(POLLS.with(|c| c.get()), 3);
        crate::sync::os::wait_internal(&w, 0, false, None);
        assert_eq!(POLLS.with(|c| c.get()), 3);
        // inside the dispatcher lock: none
        crate::sync::signals::enter();
        poll();
        crate::sync::signals::leave();
        assert_eq!(POLLS.with(|c| c.get()), 3);
        vmm_kapc_set_poll(None);
        poll();
        assert_eq!(POLLS.with(|c| c.get()), 3);
    }

    /// A deferral marks the thread; a wait begun after it polls it first, then opens its
    /// window, where a SIGUSR1 runs the APCs in place whatever the frames; a wait nested in an APC
    /// run there keeps the window open; no deferral since the last poll, no second poll; with
    /// VMMATE_NT_KAPC=all no window opens.
    #[test]
    fn wait_window() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        layout();
        make_slots();
        let s = slots().expect("slots");
        vmm_kapc_set_poll(Some(count_poll));
        let polls = || POLLS.with(|c| c.get());
        let (_st, fp, lo, hi) = stack(&[OWN_A], 0);
        poll();
        assert_eq!(super::get(s.def), 0);
        assert_eq!(safe(MALLOC_A, OWN_A, fp, lo, hi), 0);
        assert_eq!(super::get(s.def), 1);
        let n = polls();
        let prev = wait_begin();
        assert_eq!(prev, 0);
        assert_eq!(
            polls(),
            n + 1,
            "the late deferral is polled before the wait"
        );
        assert_eq!(super::get(s.def), 0);
        assert_eq!(super::get(s.win), 1);
        assert_eq!(safe(MALLOC_A, OWN_A, fp, lo, hi), 1);
        assert_eq!(super::get(s.def), 0);
        let inner = wait_begin();
        assert_eq!(inner, 1);
        wait_end(inner);
        assert_eq!(super::get(s.win), 1);
        wait_end(prev);
        assert_eq!(super::get(s.win), 0);
        assert_eq!(safe(MALLOC_A, OWN_A, fp, lo, hi), 0);
        poll();
        let n = polls();
        wait_end(wait_begin());
        assert_eq!(polls(), n, "nothing deferred since the poll");
        set_defer_all(true);
        let prev = wait_begin();
        assert_eq!(super::get(s.win), 0);
        assert_eq!(safe(trap_a(), OTHER, fp, lo, hi), 0);
        wait_end(prev);
        set_defer_all(false);
        poll();
        assert_eq!(super::get(s.def), 0);
        vmm_kapc_set_poll(None);
        ON.store(0, Ordering::Relaxed);
    }
}
