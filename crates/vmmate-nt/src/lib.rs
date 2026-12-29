// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! `vmmate-nt`: VMMate's own NT kernel (docs/designs/own-runtime.md), step K1: the skeleton
//! every later family plugs into (docs/designs/vmmate-nt.md).
//!
//! Linked into Wine's `ntdll.so` through vmmate-ntmem's staticlib (engine patch 0059):
//! - [`table`]: the dispatcher. When ntdll.so (table 0) and win32u.so (table 1) install their
//!   system-call tables, the calls Rust serves get their Rust handler in a copy of the table;
//!   everything else keeps Wine's function pointer (zero added cost). A served handler can
//!   still hand a call to Wine (`Entry::wine`, one indirect call).
//! - [`config`]: kill switches (`VMMATE_NT=0`, per family, per call), verify mode, counters and
//!   tracer switches, from the Unix environment (engine manifests may set the switches).
//! - [`stats`]: per-thread counters per system call (all / Rust / fallback / verify differences)
//!   in a shared file per process (scripts/nt-stats.py).
//! - [`trace`]: the A/B tracer, a compact binary log of every call's arguments, result and time
//!   (scripts/nt-trace.py diffs two runs).
//! - [`sys`]: the served system calls. K1 serves `NtQueryPerformanceCounter`,
//!   `NtQuerySystemTime` and `NtYieldExecution` end to end.
//! - [`obj`]: K2, the handle table (docs/designs/k2-handles.md): the wineserver's handle mirror
//!   (writer side linked into the wineserver), descriptors keyed by handle generation, closes
//!   queued in process.
//! - [`section`]: K5, sections and image mapping (docs/designs/k5-sections.md): the committed
//!   pages of `SEC_RESERVE` sections in a bitmap shared through the section's backing file.
//! - [`fault`]: K6, the host fault rules (docs/designs/k6-threads-signals.md): W^X flips,
//!   guard pages, write watches, BRK/SIGTRAP and SIGILL decoding, behind `VMMATE_NT_FAULT`.
//! - [`relief`]: idle malloc relief, a background thread that hands libmalloc's freed-but-dirty
//!   pages back when the process goes idle (docs/designs/footprint.md).
//! - [`msgq`]: the in-process message queue (docs/designs/inproc-msgqueue-afd.md §5): posted
//!   messages between threads of the process and a thread's own timers.
//! - [`io`]: IO1, counters of the overlapped file I/O Wine serves synchronously
//!   (`VMMATE_IO_STATS=1`, docs/designs/k4-file-io.md "IO1").
//! - [`layout`]: K7e, where the low layout ends under the two-stage loader (8 GB page zero,
//!   docs/designs/k7e-two-stage-loader.md).
//!
//! `no_std`, no malloc (statics and mmap only): every entry point is safe in Wine's unix code,
//! including signal context, except `vmm_nt_install` for table 0, which also starts the relief
//! thread (`pthread_create`; its only caller is start_main_thread, outside any signal
//! handler). LGPL-2.1-or-later: written from documented NT behaviour with Wine as a test oracle
//! only.
#![cfg_attr(not(test), no_std)]

pub mod abi;
pub mod acpi;
pub mod appname;
pub mod appnap;
pub mod audiowg;
pub mod config;
pub mod cpus;
pub mod family;
pub mod fault;
pub mod file;
pub mod host;
pub mod io;
pub mod layout;
pub mod log;
pub mod mach;
pub mod memstatus;
pub mod mmcss;
pub mod msgq;
pub mod msledger;
pub mod net;
pub mod obj;
pub mod qstat;
pub mod relief;
pub mod reqlog;
pub mod section;
pub mod shm;
pub mod shmobj;
pub mod sig;
pub mod srvwatch;
pub mod start;
pub mod stats;
pub mod sync;
pub mod sys;
pub mod table;
pub mod thread;
pub mod trace;
pub mod xproc;

use config::Config;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU8, Ordering};
use table::Entry;

/// Every served system call. A family lane adds its `Entry` statics here (one line each).
pub static ENTRIES: &[&Entry] = &[
    &sys::time::QUERY_PERFORMANCE_COUNTER,
    &sys::time::QUERY_SYSTEM_TIME,
    &sys::time::YIELD_EXECUTION,
    &sys::obj::QUERY_OBJECT,
    &sys::obj::COMPARE_OBJECTS,
    // K3 (docs/designs/k3-sync.md): sync objects, waits, timers
    &sys::sync::CREATE_EVENT,
    &sys::sync::SET_EVENT,
    &sys::sync::RESET_EVENT,
    &sys::sync::PULSE_EVENT,
    &sys::sync::CLEAR_EVENT,
    &sys::sync::QUERY_EVENT,
    &sys::sync::CREATE_SEMAPHORE,
    &sys::sync::RELEASE_SEMAPHORE,
    &sys::sync::QUERY_SEMAPHORE,
    &sys::sync::CREATE_MUTANT,
    &sys::sync::RELEASE_MUTANT,
    &sys::sync::QUERY_MUTANT,
    &sys::sync::CREATE_TIMER,
    &sys::sync::SET_TIMER,
    &sys::sync::CANCEL_TIMER,
    &sys::sync::QUERY_TIMER,
    &sys::sync::CREATE_IO_COMPLETION,
    &sys::sync::CREATE_KEYED_EVENT,
    &sys::wait::WAIT_SINGLE,
    &sys::wait::WAIT_MULTIPLE,
    &sys::wait::SIGNAL_AND_WAIT,
    &sys::wait::DELAY,
    // IO1 part a (src/io): counters only, installed with VMMATE_IO_STATS=1
    &io::READ_FILE,
    &io::WRITE_FILE,
    &io::SET_INFORMATION_FILE,
    &io::REMOVE_IO_COMPLETION,
    &io::REMOVE_IO_COMPLETION_EX,
    // NPIPE (docs/designs/npipe-ring.md): pipes' data path in the process; NtReadFile and
    // NtWriteFile are io's entries above
    &file::npipe::client::FS_CONTROL_FILE,
    &file::npipe::client::FLUSH_BUFFERS_FILE,
    &file::npipe::client::CANCEL_IO_FILE_EX,
    &file::npipe::client::CANCEL_SYNCHRONOUS_IO_FILE,
    &file::npipe::client::DEVICE_IO_CONTROL_FILE,
    // OPT-PLAT-RT (fault/lsus.rs): ThreadSuspendCount includes local suspfast holds
    &fault::lsus::QUERY_INFORMATION_THREAD,
];

/// Wine system calls handlers call themselves ([`table::Import`]), resolved at each install.
pub static IMPORTS: &[&table::Import] = &[
    // NPIPE: events of synchronous ring I/O, the thread a cancel names
    &file::npipe::client::SET_EVENT,
    &file::npipe::client::RESET_EVENT,
    &file::npipe::client::QUERY_INFORMATION_THREAD,
    // suspfast: the validated learn of a thread object (fault/lsus.rs)
    &fault::lsus::QUERY_THREAD,
];

struct ConfigCell(UnsafeCell<Config>);
// SAFETY: written once by `config()` under STATE's guard before it is published (STATE = 2),
// read-only afterwards.
unsafe impl Sync for ConfigCell {}
static CONFIG: ConfigCell = ConfigCell(UnsafeCell::new(Config::default()));
static STATE: AtomicU8 = AtomicU8::new(0);
static HOOKS: AtomicU8 = AtomicU8::new(0);

fn getenv(name: &str) -> Option<&'static [u8]> {
    let mut buf = [0u8; 64];
    if name.len() >= buf.len() {
        return None;
    }
    buf[..name.len()].copy_from_slice(name.as_bytes());
    // SAFETY: NUL-terminated name; the environment strings live for the process (ntdll.so
    // reads them before any thread could change the environment).
    unsafe {
        let p = libc::getenv(buf.as_ptr().cast());
        (!p.is_null()).then(|| core::ffi::CStr::from_ptr(p).to_bytes())
    }
}

/// Whether `path` names a directory or file (`stat` succeeds).
fn is_dir(path: &[u8]) -> bool {
    let mut buf = [0u8; config::PATH_MAX + 1];
    if path.len() >= buf.len() {
        return false;
    }
    buf[..path.len()].copy_from_slice(path);
    // SAFETY: NUL-terminated path, a zeroed stat buffer.
    unsafe {
        let mut st: libc::stat = core::mem::zeroed();
        libc::stat(buf.as_ptr().cast(), &mut st) == 0
    }
}

/// The process's configuration, read from the environment on first use (ntdll.so's first
/// install, on the main thread before any other thread exists).
///
/// Starts no thread: the wineserver links this crate and reads the configuration before it
/// daemonizes with fork(), and a thread there makes the daemon a fork child of a threaded process.
/// Threads start from ntdll-only entry points such as [`vmm_nt_install`].
pub fn config() -> &'static Config {
    if STATE.load(Ordering::Acquire) != 2 {
        if STATE
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            // kill-safe: the other threads spin until STATE is 2
            let _held = sync::signals::Held::new();
            let mut c = Config::from_env(&getenv);
            if let Some(prefix) = getenv("WINEPREFIX") {
                c.apply_prefix_dirs(prefix, &is_dir);
            }
            // SAFETY: only this thread passed the 0 -> 1 transition.
            unsafe { *CONFIG.0.get() = c };
            open_outputs(&c);
            #[cfg(not(test))]
            file::inst::start(&c);
            STATE.store(2, Ordering::Release);
        } else {
            while STATE.load(Ordering::Acquire) != 2 {
                core::hint::spin_loop();
            }
        }
    }
    // SAFETY: published (STATE = 2), never written again.
    unsafe { &*CONFIG.0.get() }
}

fn open_outputs(c: &Config) {
    let mut hooks = false;
    if !c.stats_dir.is_empty() {
        let flags = (c.count_all as u32) | (c.enabled as u32) << 1;
        if stats::open(c.stats_dir.as_bytes(), flags) {
            stats::pseudo_names();
            hooks |= c.count_all;
        } else {
            log::line(format_args!(
                "cannot create counters in {}",
                log::Bytes(c.stats_dir.as_bytes())
            ));
        }
    }
    if !c.trace_dir.is_empty() {
        if trace::open(c.trace_dir.as_bytes(), c.trace_mb) {
            hooks = true;
        } else {
            log::line(format_args!(
                "cannot create a trace in {}",
                log::Bytes(c.trace_dir.as_bytes())
            ));
        }
    }
    if stats::enabled() || trace::enabled() {
        thread::init(release_thread);
    }
    HOOKS.store(hooks as u8, Ordering::Relaxed);
}

/// ntdll's boundary counters (`VMMATE_BOUNDARY_STATS=1`), opened from ntdll's first install and
/// never from [`config`]: the wineserver links this crate too and reads the configuration before
/// it daemonizes with fork(), so a sampler thread started there made the daemon the child of a
/// threaded process, and its first CoreFoundation call (the MC1 topology read) a fatal objc
/// fork-safety error.
fn open_boundary(c: &Config) {
    if c.boundary
        && vmmate_bstats::unix::open_from_env(vmmate_bstats::module::NTDLL)
        && c.boundary_sys
    {
        HOOKS.store(1, Ordering::Relaxed);
    }
}

fn release_thread(t: &mut thread::Inner) {
    stats::release_row(t.row);
    trace::release(t);
}

/// Installs system-call table `index` (0 = ntdll, 1 = win32u): `table` is its
/// `SYSTEM_SERVICE_TABLE` as the dispatcher reads it, `names` its calls' names. Returns 1 when
/// the dispatcher must call the per-call hooks (`thread_data->syscall_trace`), else 0.
///
/// # Safety
/// As [`table::install`]: called by patch 0059 from `start_main_thread` (table 0) and
/// `ntdll_add_syscall_debug_info` (win32u's table).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_nt_install(
    index: u32,
    table: *mut libc::c_void,
    names: *const *const libc::c_char,
) -> i32 {
    let c = config();
    if index == 0 {
        open_boundary(c);
    }
    // SAFETY: caller contract (before the install, so the imports are Wine's own functions).
    unsafe { table::resolve_imports(index as usize, table.cast(), names, IMPORTS) };
    // SAFETY: caller contract.
    unsafe { table::install(index as usize, table.cast(), names, c, ENTRIES) };
    if index == 0 {
        fault::set_mode(c.fault);
        fault::suspend::set_mode(c.suspend);
        fault::settle::set_budget(c.suspend_wait_ms);
        fault::lsus::set_on(fault::lsus::enable_for_install(
            c,
            &fault::lsus::QUERY_INFORMATION_THREAD,
        ));
        fault::context::set_mode(c.context);
        let images = fault::kapc::init(c.kapc);
        fault::kapc::set_defer_all(c.kapc_all);
        if c.log {
            log::line(format_args!("kapc: {images} images"));
        }
        if !c.fault_log.is_empty() {
            fault::open_log(c.fault_log.as_bytes());
        }
    }
    // (with the relief off, the thread still runs for INST1's deferred closes when `reg` is on)
    let flush_only = !c.malloc_relief && c.install_fast & file::inst::INST_REG != 0;
    if index == 0
        && (c.malloc_relief || flush_only)
        && !relief::start(c.relief_log, flush_only)
        && c.relief_log
    {
        log::line(format_args!("malloc relief: no thread"));
    }
    vmm_nt_hooks()
}

/// 1 when the dispatcher must call [`vmm_nt_syscall_enter`]/[`vmm_nt_syscall_exit`] (every
/// call counted, or traced): patch 0059 ORs it into each thread's `syscall_trace`.
///
/// It is also the first thing `start_thread` runs, still with Wine's server signals blocked, so it
/// sets up this thread's thread-local storage of ntdll.so here ([`tlv_first`], R60-REGRESS).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_hooks() -> i32 {
    tlv_first();
    HOOKS.load(Ordering::Relaxed) as i32
}

// R60-REGRESS: dyld gives a thread its copy of an image's `__thread` variables at the first access
// to any of them (one malloc for the whole image). ntdll.so's own (server.c's vmm_batch, read by
// every wine_server_call and again by abort_thread's vmm_batch_thread_exit) were first touched by
// a new thread's first server call. Since VMMATE_CPU_TOPO is on by default that call is
// vmm_prio_refresh's, in the window where K8b's folded start has SIGQUIT and the suspend signal
// open: a TerminateThread right after CreateThread(CREATE_SUSPENDED) interrupted that malloc, the
// handler's vmm_batch_thread_exit asked dyld for the same storage again and malloc trapped on its
// own lock (lifeterm's `term` test, EXC_BREAKPOINT then SIGKILL on r60, every PE side). One
// `__thread` variable of ours, read here, makes dyld allocate the image's block while the signals
// are still blocked.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
core::arch::global_asm!(
    ".tbss _vmm_nt_tlv_first$tlv$init, 4, 2",
    ".section __DATA,__thread_vars,thread_local_variables",
    ".globl _vmm_nt_tlv_first",
    ".private_extern _vmm_nt_tlv_first",
    ".p2align 3",
    "_vmm_nt_tlv_first:",
    ".quad __tlv_bootstrap",
    ".quad 0",
    ".quad _vmm_nt_tlv_first$tlv$init",
    ".section __TEXT,__text,regular,pure_instructions",
);

/// This thread's `_vmm_nt_tlv_first` (zero in a new thread), set to 1: the access gives the thread
/// its storage for every `__thread` variable of the image this crate is linked into.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn tlv_first() -> u32 {
    let p: *mut u32;
    // SAFETY: the descriptor above is a regular Mach-O TLV; its thunk (dyld's tlv_get_addr) takes
    // the descriptor in x0 and returns this thread's address of the variable in x0.
    unsafe {
        core::arch::asm!(
            "adrp x0, _vmm_nt_tlv_first@TLVPPAGE",
            "ldr x0, [x0, _vmm_nt_tlv_first@TLVPPAGEOFF]",
            "ldr x8, [x0]",
            "blr x8",
            out("x0") p,
            out("x8") _,
            clobber_abi("C"),
        );
        let was = p.read_volatile();
        p.write_volatile(1);
        was
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn tlv_first() -> u32 {
    0
}

/// Engine glue (lane patch ntdll-srv-pipe-boundary-counter, Wine's server_call_unlocked_nolog):
/// the start of one request on Wine's pipe transport (monotonic ns), 0 when the boundary
/// counters are off (one relaxed load; the glue then skips [`vmm_nt_srv_pipe_end`]).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_srv_pipe_begin() -> u64 {
    if !vmmate_bstats::enabled() {
        return 0;
    }
    vmmate_bstats::unix::mono_ns().max(1)
}

/// Engine glue: the request begun at `start` ([`vmm_nt_srv_pipe_begin`]) has its reply:
/// counted in `srv_pipe`, its time in `srv_pipe_ns`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_srv_pipe_end(start: u64) {
    if start == 0 {
        return;
    }
    let ns = vmmate_bstats::unix::mono_ns().saturating_sub(start);
    vmmate_bstats::unix::add(vmmate_bstats::col::SRV_PIPE, 1);
    vmmate_bstats::unix::add(vmmate_bstats::col::SRV_PIPE_NS, ns);
}

/// Engine glue (patches-arm64ec ntdll-srv-pipe-request-census, OPT-LAUNCH): as
/// [`vmm_nt_srv_pipe_end`], and the request's code (Wine's request number, read before the reply
/// overwrote it) goes into the pipe census's `boundary-req:` lines. Signal safe (atomic adds only):
/// server_select sends from the suspend handler.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_srv_pipe_end_req(start: u64, code: u32) {
    if start == 0 {
        return;
    }
    let ns = vmmate_bstats::unix::mono_ns().saturating_sub(start);
    vmmate_bstats::unix::add(vmmate_bstats::col::SRV_PIPE, 1);
    vmmate_bstats::unix::add(vmmate_bstats::col::SRV_PIPE_NS, ns);
    vmmate_bstats::unix::add_req(code, ns);
}

/// The dispatcher's entry hook (Wine's `trace_syscall`): `args` holds `len` bytes of arguments.
///
/// # Safety
/// `args` points to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_nt_syscall_enter(id: u32, args: *const u64, len: u32) {
    if HOOKS.load(Ordering::Relaxed) == 0 {
        return;
    }
    if config().count_all {
        stats::bump(id, stats::CALLS);
    }
    vmmate_bstats::unix::add(vmmate_bstats::col::SYS, 1);
    if trace::enabled() {
        let Some(t) = thread::current() else {
            trace::drop_record();
            return;
        };
        let n = (len as usize / 8).min(trace::MAX_ARGS);
        let a = if args.is_null() || n == 0 {
            &[][..]
        } else {
            // SAFETY: caller contract.
            unsafe { core::slice::from_raw_parts(args, n) }
        };
        let d = t.push(id);
        trace::enter(t, id, d, a);
    }
}

/// The dispatcher's return hook (Wine's `trace_sysret`).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_syscall_exit(id: u32, ret: u64) {
    if HOOKS.load(Ordering::Relaxed) == 0 || !trace::enabled() {
        return;
    }
    match thread::current() {
        Some(t) => {
            let d = t.pop(id);
            trace::exit(t, id, d, ret);
        }
        None => trace::drop_record(),
    }
}

/// The Windows main executable (NUL-terminated UTF-16), recorded in the counters and trace
/// headers so the readers can name each process.
///
/// # Safety
/// `name` is NULL or NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_nt_set_image_name(name: *const u16) {
    if name.is_null() || !(stats::enabled() || trace::enabled()) {
        return;
    }
    let mut len = 0;
    // SAFETY: NUL-terminated (caller contract); bounded.
    while len < 4096 && unsafe { *name.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `len` readable code units.
    let w = unsafe { core::slice::from_raw_parts(name, len) };
    let mut out = [0u8; shm::IMAGE_LEN];
    let n = shm::image_ascii(w, &mut out);
    stats::set_image(&out[..n]);
    trace::set_image(&out[..n]);
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
mod tlv_first_tests {
    #[test]
    fn hooks_touch_this_threads_tlv() {
        let after = std::thread::spawn(|| {
            super::vmm_nt_hooks();
            super::tlv_first()
        })
        .join()
        .unwrap();
        assert_eq!(after, 1, "vmm_nt_hooks set this thread's variable");
        let fresh = std::thread::spawn(super::tlv_first).join().unwrap();
        assert_eq!(fresh, 0, "a new thread starts with its own zeroed copy");
    }
}

#[cfg(test)]
mod tests {
    /// The threads of this process.
    fn threads() -> usize {
        #[cfg(target_os = "macos")]
        {
            // SAFETY: a zeroed plain C struct filled by proc_pidinfo for our own pid.
            unsafe {
                let mut info: libc::proc_taskinfo = core::mem::zeroed();
                let size = core::mem::size_of::<libc::proc_taskinfo>() as i32;
                let n = libc::proc_pidinfo(
                    libc::getpid(),
                    libc::PROC_PIDTASKINFO,
                    0,
                    (&raw mut info).cast(),
                    size,
                );
                assert_eq!(n, size, "proc_pidinfo");
                info.pti_threadnum as usize
            }
        }
        #[cfg(not(target_os = "macos"))]
        std::fs::read_dir("/proc/self/task").unwrap().count()
    }

    /// config() starts no thread, with the boundary counters on: the wineserver runs it before it
    /// daemonizes with fork(). Runs in a child of the test binary, where it is the only
    /// test and config() has not run yet.
    #[test]
    fn config_starts_no_thread() {
        const CHILD: &str = "VMM_NT_TEST_CONFIG_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let before = threads();
            assert!(super::config().boundary, "the switch reached config()");
            assert_eq!(threads(), before, "config() started a thread");
            return;
        }
        let dir = std::env::temp_dir().join(format!("vmm-nt-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::config_starts_no_thread",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .env("VMMATE_BOUNDARY_STATS", "1")
            .env("WINEPREFIX", &dir)
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            out.status.success(),
            "child: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
    }
}
