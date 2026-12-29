//! macOS part of the profiler: the wall-clock sampler, the thread dumps and the on-demand
//! dump signal (Mach thread calls on our own task, dyld image callbacks). Linux has stubs
//! ([`super`]).

use std::sync::atomic::{AtomicU64, Ordering};

use super::{cache, host_symbol};

// Wall-clock sampler (`VMMATE_X86_WALLPROF=<interval us>[,<report after ms>]`): SIGPROF is
// delivered on the way back from the kernel, so the CPU-time sampler above sees mostly system
// call return sites. This one runs on its own thread, suspends each running thread of the
// process in turn and reads its registers (Mach thread calls on our own task, no debugger),
// then walks frame-pointer links. Counts: exact pc (tag 63), the caller (lr, tag 62) and,
// inclusively, every return address up the stack (tag 61), so "who is behind this trap" shows.

const WSLOTS: usize = 16384;
static WKEYS: [AtomicU64; WSLOTS] = [const { AtomicU64::new(0) }; WSLOTS];
static WCOUNTS: [AtomicU64; WSLOTS] = [const { AtomicU64::new(0) }; WSLOTS];
static WTOTAL: AtomicU64 = AtomicU64::new(0);
static WJIT: AtomicU64 = AtomicU64::new(0);
/// Generated-code samples not looked up because the translation lock was busy.
static WBUSY: AtomicU64 = AtomicU64::new(0);
/// The process's translation cache, for attributing samples to guest code (one per emulator
/// DLL; the i386 one when both run).
static WALL_JIT: std::sync::atomic::AtomicPtr<crate::jit::SharedJit> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// Register the process's translation cache with the wall sampler.
pub fn set_wall_jit(j: &std::sync::Arc<crate::jit::SharedJit>) {
    WALL_JIT.store(std::sync::Arc::as_ptr(j).cast_mut(), Ordering::Release);
}

fn wbump(key: u64) {
    let h = ((key ^ (key >> 17)).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 50) as usize % WSLOTS;
    for k in 0..128 {
        let i = (h + k) % WSLOTS;
        let cur = WKEYS[i].load(Ordering::Relaxed);
        if cur == key
            || (cur == 0
                && WKEYS[i]
                    .compare_exchange(0, key, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok())
        {
            WCOUNTS[i].fetch_add(1, Ordering::Relaxed);
            return;
        }
    }
}

unsafe extern "C" {
    fn thread_suspend(t: libc::mach_port_t) -> libc::c_int;
    fn thread_resume(t: libc::mach_port_t) -> libc::c_int;
    fn thread_get_state(
        t: libc::mach_port_t,
        flavor: libc::c_int,
        state: *mut u32,
        count: *mut u32,
    ) -> libc::c_int;
    fn mach_port_deallocate(task: libc::mach_port_t, name: libc::mach_port_t) -> libc::c_int;
    fn vm_read_overwrite(
        task: libc::mach_port_t,
        addr: usize,
        size: usize,
        data: usize,
        out: *mut usize,
    ) -> libc::c_int;
}

fn read_u64(task: libc::mach_port_t, addr: u64) -> Option<u64> {
    let mut v = 0u64;
    let mut n = 0usize;
    // SAFETY: the kernel copies 8 bytes into `v` or fails without touching it.
    let r =
        unsafe { vm_read_overwrite(task, addr as usize, 8, &mut v as *mut u64 as usize, &mut n) };
    (r == 0 && n == 8).then_some(v)
}

#[allow(
    deprecated,
    reason = "libc marks its Mach bindings deprecated in favour of the mach2 crate; these calls are stable kernel ABI"
)]
fn wall_sample_once(me: libc::mach_port_t) {
    // SAFETY: Mach calls on our own task's threads; every port and the array are released.
    unsafe {
        let task = libc::mach_task_self();
        let mut list: *mut libc::mach_port_t = std::ptr::null_mut();
        let mut n: libc::mach_msg_type_number_t = 0;
        if libc::task_threads(task, &mut list, &mut n) != 0 {
            return;
        }
        for i in 0..n as usize {
            let t = *list.add(i);
            if t != me {
                let mut info: libc::thread_basic_info = std::mem::zeroed();
                let mut cnt = (std::mem::size_of::<libc::thread_basic_info>() / 4) as u32;
                let running = libc::thread_info(
                    t,
                    libc::THREAD_BASIC_INFO as u32,
                    &mut info as *mut _ as *mut i32,
                    &mut cnt,
                ) == 0
                    && info.run_state == 1; // TH_STATE_RUNNING
                if running && thread_suspend(t) == 0 {
                    let mut st = [0u32; 68];
                    let mut c = 68u32;
                    // ARM_THREAD_STATE64
                    let ok = thread_get_state(t, 6, st.as_mut_ptr(), &mut c) == 0;
                    thread_resume(t);
                    if ok {
                        let g = |k: usize| st[2 * k] as u64 | (st[2 * k + 1] as u64) << 32;
                        // x0..x28, fp (29), lr (30), sp (31), pc (32)
                        let (fp, lr, pc) = (g(29), g(30) & 0x0000_ffff_ffff_fffc, g(32));
                        WTOTAL.fetch_add(1, Ordering::Relaxed);
                        if cache::contains(pc) {
                            WJIT.fetch_add(1, Ordering::Relaxed);
                            // the guest instruction (tag 60) and block (tag 59), through the
                            // process's translation cache when it is free (the sampled thread
                            // runs again already: no wait on a lock it may hold)
                            let j = WALL_JIT.load(Ordering::Acquire);
                            if !j.is_null()
                                && let Some(g) = (*j).try_lock()
                            {
                                if let Some((blk, rip)) = g.guest_at(pc as usize) {
                                    wbump(rip | 1 << 60);
                                    wbump(blk | 1 << 59);
                                }
                                // VMMATE_X86_WALLPROF_TAGS: the word's cause and class
                                if let Some((c, k)) = g.wall_tag(pc as usize) {
                                    wbump(super::TAG_KEY | (c as u64) << 8 | k as u64);
                                }
                            } else if !j.is_null() {
                                WBUSY.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        wbump(pc | 1 << 63);
                        wbump(lr | 1 << 62);
                        let mut seen = [0u64; 16];
                        let mut f = fp;
                        for d in 0..16 {
                            if f == 0 || f & 7 != 0 {
                                break;
                            }
                            let Some(ret) = read_u64(task, f + 8) else {
                                break;
                            };
                            let ret = ret & 0x0000_ffff_ffff_fffc;
                            if ret == 0 {
                                break;
                            }
                            if !seen[..d].contains(&ret) {
                                wbump(ret | 1 << 61);
                            }
                            seen[d] = ret;
                            let Some(next) = read_u64(task, f) else {
                                break;
                            };
                            if next <= f {
                                break;
                            }
                            f = next;
                        }
                    }
                }
            }
            mach_port_deallocate(task, t);
        }
        libc::vm_deallocate(
            task,
            list as usize,
            n as usize * std::mem::size_of::<libc::mach_port_t>(),
        );
    }
}

/// Thread dump (`VMMATE_X86_THREADDUMP=<after ms>[,<every ms>]`): every thread of the process,
/// running or blocked, with its state, pc, lr, x16 (the system call number at an `svc`) and
/// frame-pointer return chain, symbolized where dyld knows the image. For hangs: where each
/// thread of a stuck process waits.
#[allow(
    deprecated,
    reason = "libc marks its Mach bindings deprecated in favour of the mach2 crate; these calls are stable kernel ABI"
)]
pub fn start_thread_dump(after_ms: u64, every_ms: u64) {
    let _ = std::thread::Builder::new()
        .name("vmmate-threaddump".into())
        .spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(after_ms));
            loop {
                // SAFETY: our own thread port.
                dump_threads(unsafe { libc::mach_thread_self() });
                if every_ms == 0 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(every_ms));
            }
        });
}

#[allow(
    deprecated,
    reason = "libc marks its Mach bindings deprecated in favour of the mach2 crate; these calls are stable kernel ABI"
)]
fn dump_threads(me: libc::mach_port_t) {
    let sym = |a: u64| {
        if cache::contains(a) {
            String::from("<generated code>")
        } else {
            host_symbol(a)
        }
    };
    // SAFETY: as wall_sample_once (every thread, suspended only while reading its registers).
    unsafe {
        let task = libc::mach_task_self();
        let mut list: *mut libc::mach_port_t = std::ptr::null_mut();
        let mut n: libc::mach_msg_type_number_t = 0;
        if libc::task_threads(task, &mut list, &mut n) != 0 {
            return;
        }
        eprintln!(
            "vmmate-x86: threaddump pid {}: {n} threads",
            std::process::id()
        );
        for i in 0..n as usize {
            let t = *list.add(i);
            if t != me {
                let mut info: libc::thread_basic_info = std::mem::zeroed();
                let mut cnt = (std::mem::size_of::<libc::thread_basic_info>() / 4) as u32;
                libc::thread_info(
                    t,
                    libc::THREAD_BASIC_INFO as u32,
                    &mut info as *mut _ as *mut i32,
                    &mut cnt,
                );
                let mut st = [0u32; 68];
                let mut c = 68u32;
                let ok = thread_suspend(t) == 0 && {
                    let r = thread_get_state(t, 6, st.as_mut_ptr(), &mut c) == 0;
                    thread_resume(t);
                    r
                };
                if ok {
                    let g = |k: usize| st[2 * k] as u64 | (st[2 * k + 1] as u64) << 32;
                    let (fp, lr, pc) = (g(29), g(30) & 0x0000_ffff_ffff_fffc, g(32));
                    eprintln!(
                        "vmmate-x86: thread {i} state {} pc {pc:#x} {} lr {lr:#x} {} x16 {} x0 {:#x} x1 {:#x}",
                        info.run_state,
                        sym(pc),
                        sym(lr),
                        g(16) as i64,
                        g(0),
                        g(1)
                    );
                    let mut f = fp;
                    for _ in 0..24 {
                        if f == 0 || f & 7 != 0 {
                            break;
                        }
                        let (Some(next), Some(ret)) = (read_u64(task, f), read_u64(task, f + 8))
                        else {
                            break;
                        };
                        let ret = ret & 0x0000_ffff_ffff_fffc;
                        if ret == 0 {
                            break;
                        }
                        eprintln!("vmmate-x86:     {ret:#x} {}", sym(ret));
                        if next <= f {
                            break;
                        }
                        f = next;
                    }
                }
            }
            mach_port_deallocate(task, t);
        }
        libc::vm_deallocate(
            task,
            list as usize,
            n as usize * std::mem::size_of::<libc::mach_port_t>(),
        );
    }
}

/// Start the wall-clock sampler: after `delay_ms`, every `us` microseconds for `ms` milliseconds,
/// then print the top entries to stderr.
#[allow(
    deprecated,
    reason = "libc marks its Mach bindings deprecated in favour of the mach2 crate; these calls are stable kernel ABI"
)]
pub fn start_wall(us: u64, ms: u64, delay_ms: u64) {
    let _ = std::thread::Builder::new()
        .name("vmmate-wallprof".into())
        .spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            // (counted from here on: the window's helper forms; off again after it unless
            // something else, VMMATE_X86_HELPER_PROFILE, had it on)
            let helpers = std::env::var_os("VMMATE_X86_WALLPROF_HELPERS").is_some();
            let helpers_were_on = crate::jit::HELPER_PROFILE.load(Ordering::Relaxed);
            if helpers {
                crate::jit::HELPER_PROFILE.store(true, Ordering::Relaxed);
            }
            // SAFETY: our own thread port.
            let me = unsafe { libc::mach_thread_self() };
            let t0 = std::time::Instant::now();
            while t0.elapsed().as_millis() < ms as u128 {
                wall_sample_once(me);
                std::thread::sleep(std::time::Duration::from_micros(us));
            }
            if helpers && !helpers_were_on {
                crate::jit::HELPER_PROFILE.store(false, Ordering::Relaxed);
            }
            let mut v: Vec<(u64, u64)> = (0..WSLOTS)
                .filter_map(|i| {
                    let k = WKEYS[i].load(Ordering::Relaxed);
                    (k != 0).then(|| (k, WCOUNTS[i].load(Ordering::Relaxed)))
                })
                .collect();
            v.sort_by_key(|e| std::cmp::Reverse(e.1));
            eprintln!(
                "vmmate-x86: wallprof pid {}: {} running-thread samples, {} in generated code",
                std::process::id(),
                WTOTAL.load(Ordering::Relaxed),
                WJIT.load(Ordering::Relaxed)
            );
            // VMMATE_X86_WALLPROF_TOP: how many pcs to list (default 40)
            let npc = std::env::var("VMMATE_X86_WALLPROF_TOP")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(40);
            for (tag, name, top) in [
                (60u32, "guest", npc),
                (59, "block", npc),
                (63, "pc", npc),
                (62, "caller", 30),
                (61, "stack", 100),
            ] {
                for &(k, c) in v.iter().filter(|e| e.0 >> tag == 1).take(top) {
                    let a = k & !(1 << tag);
                    if (59..=60).contains(&tag) {
                        let j = WALL_JIT.load(Ordering::Acquire);
                        // SAFETY: the process's cache lives as long as the process.
                        let size = (tag == 59 && !j.is_null())
                            .then(|| unsafe { (*j).lock().block_size(a) })
                            .flatten();
                        match size {
                            Some((n, bytes)) => eprintln!(
                                "vmmate-x86: wallprof {name} {a:#x} {c} insts {n} host-words {}",
                                bytes / 4
                            ),
                            None => eprintln!("vmmate-x86: wallprof {name} {a:#x} {c}"),
                        }
                        continue;
                    }
                    let what = if cache::contains(a) {
                        // the guest instruction whose code holds it (a caller here is a
                        // helper call's return address: the instruction the helper ran)
                        let j = WALL_JIT.load(Ordering::Acquire);
                        let found = if j.is_null() {
                            None
                        } else {
                            // SAFETY: the process's cache lives as long as the process.
                            let g = unsafe { (*j).lock() };
                            g.guest_at(a as usize)
                                .map(|(_, rip)| (rip, g.guest_hex(rip)))
                        };
                        match found {
                            Some((rip, hex)) => format!("<generated code> guest {rip:#x} {hex}"),
                            None => String::from("<generated code>"),
                        }
                    } else {
                        host_symbol(a)
                    };
                    eprintln!("vmmate-x86: wallprof {name} {a:#x} {c} {what}");
                }
            }
            // VMMATE_X86_WALLPROF_HELPERS=1: the helper forms counted meanwhile
            if helpers {
                let h = crate::jit::helper_profile();
                let total: u64 = h.iter().map(|e| e.1).sum();
                eprintln!("vmmate-x86: wallprof helpers: {total} calls");
                for (k, n) in h.iter().take(30) {
                    eprintln!("vmmate-x86: wallprof helper {k}: {n}");
                }
            }
            // VMMATE_X86_WALLPROF_TAGS=1: the window's generated-code samples by cause and
            // opcode class (x86-emulator.md 10.46)
            if super::wall_tags_on() {
                let tagged: Vec<(u8, u8, u64)> = v
                    .iter()
                    .filter(|e| e.0 >> 58 == 1)
                    .map(|&(k, c)| ((k >> 8) as u8, k as u8, c))
                    .collect();
                for l in super::cause_lines(&tagged, WBUSY.load(Ordering::Relaxed)) {
                    eprintln!("{l}");
                }
            }
            // VMMATE_X86_WALLPROF_DUMP=<n>: the n hottest blocks' host code with each word's
            // samples and their guest bytes (x86-emulator.md 10.37), for reading the code the
            // samples land in
            let ndump = std::env::var("VMMATE_X86_WALLPROF_DUMP")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0usize);
            let j = WALL_JIT.load(Ordering::Acquire);
            if ndump > 0 && !j.is_null() {
                let pcs: std::collections::HashMap<u64, u64> = v
                    .iter()
                    .filter(|e| e.0 >> 63 == 1)
                    .map(|&(k, c)| (k & !(1 << 63), c))
                    .collect();
                let samples = |pc: u64| pcs.get(&pc).copied().unwrap_or(0);
                for &(k, c) in v.iter().filter(|e| e.0 >> 59 == 1).take(ndump) {
                    let rip = k & !(1 << 59);
                    // SAFETY: the process's cache lives as long as the process.
                    let (text, tags) = unsafe {
                        let g = (*j).lock();
                        (
                            g.dump_block(rip, &samples),
                            g.block_tags(rip).map(|r| super::tags_line(rip, r)),
                        )
                    };
                    if let Some(text) = text {
                        eprintln!("// wallprof block samples {c}\n{text}");
                        if let Some(t) = tags {
                            eprintln!("{t}");
                        }
                    }
                }
            }
        });
}

// On-demand thread dump (`kill -INFO <pid>`): every thread's run state, pc, lr and
// frame-pointer chain, named image+offset, plus the guest RIP of each emulated thread, to
// stderr. Opt-in (`VMMATE_X86_DUMP_SIGNAL=1`); nothing runs until the signal comes (no
// thread, no timer). The handler does the dump itself with async-signal-safe means only:
// Mach thread calls, reads through vm_read_overwrite, a table of loaded images kept by a dyld
// callback, ports recorded when threads first run, a stack line buffer and write(2).

/// A line under construction, written with one write(2).
struct Line {
    buf: [u8; 512],
    n: usize,
}

impl Line {
    fn new() -> Line {
        Line {
            buf: [0; 512],
            n: 0,
        }
    }
    fn s(&mut self, b: &[u8]) -> &mut Self {
        let k = b.len().min(self.buf.len() - self.n);
        self.buf[self.n..self.n + k].copy_from_slice(&b[..k]);
        self.n += k;
        self
    }
    fn hex(&mut self, v: u64) -> &mut Self {
        let mut d = [0u8; 18];
        d[0] = b'0';
        d[1] = b'x';
        let digits = if v == 0 {
            1
        } else {
            (67 - v.leading_zeros() as usize) / 4
        };
        for i in 0..digits {
            let x = (v >> (4 * (digits - 1 - i))) & 15;
            d[2 + i] = if x < 10 {
                b'0' + x as u8
            } else {
                b'a' + x as u8 - 10
            };
        }
        self.s(&d[..2 + digits])
    }
    fn dec(&mut self, mut v: u64) -> &mut Self {
        let mut d = [0u8; 20];
        let mut i = d.len();
        loop {
            i -= 1;
            d[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        self.s(&d[i..])
    }
    /// ` <generated code>` or ` image!symbol+off` (or ` image+off`).
    fn sym(&mut self, pc: u64) -> &mut Self {
        if cache::contains(pc) {
            return self.s(b" <generated code>");
        }
        // the image with the highest load address at or below pc (the IMG_ table: filled in
        // normal context as dyld loads images, read here lock-free)
        let n = IMG_N.load(Ordering::Acquire).min(IMG_MAX);
        let (mut best, mut slot) = (0u64, usize::MAX);
        for (i, b) in IMG_BASE.iter().enumerate().take(n) {
            let b = b.load(Ordering::Acquire);
            if b > IMG_CLAIMED && b <= pc && b > best {
                (best, slot) = (b, i);
            }
        }
        if slot == usize::MAX {
            return self;
        }
        // the slot's name, unless it was reused meanwhile (its sequence moved or its base
        // changed after the copy)
        let seq = IMG_SEQ[slot].load(Ordering::Acquire);
        let mut name = [0u8; IMG_NAME_LEN];
        let mut len = 0;
        for (d, c) in name.iter_mut().zip(IMG_NAME[slot].iter()) {
            *d = c.load(Ordering::Relaxed);
            if *d == 0 {
                break;
            }
            len += 1;
        }
        std::sync::atomic::fence(Ordering::Acquire);
        if seq & 1 != 0
            || IMG_SEQ[slot].load(Ordering::Relaxed) != seq
            || IMG_BASE[slot].load(Ordering::Relaxed) != best
        {
            return self.s(b" ?+").hex(pc - best);
        }
        self.s(b" ").s(&name[..len]).s(b"+").hex(pc - best)
    }
    fn flush(&mut self) {
        self.s(b"\n");
        // SAFETY: write(2) of our own buffer.
        unsafe { libc::write(2, self.buf.as_ptr().cast(), self.n) };
        self.n = 0;
    }
}

/// One thread's line and its frame-pointer chain (16 frames at most).
fn dump_one(task: libc::mach_port_t, i: usize, state: i32, pc: u64, lr: u64, fp: u64) {
    let mut l = Line::new();
    l.s(b"vmmate-x86: dump thread ")
        .dec(i as u64)
        .s(b" state ")
        .dec(state as u64);
    l.s(b" pc ").hex(pc).sym(pc).s(b" lr ").hex(lr).sym(lr);
    l.flush();
    let mut f = fp;
    for _ in 0..16 {
        if f == 0 || f & 7 != 0 {
            break;
        }
        let (Some(next), Some(ret)) = (read_u64(task, f), read_u64(task, f + 8)) else {
            break;
        };
        let ret = ret & 0x0000_ffff_ffff_fffc;
        if ret == 0 {
            break;
        }
        l.s(b"vmmate-x86:     ").hex(ret).sym(ret).flush();
        if next <= f {
            break;
        }
        f = next;
    }
}

#[allow(
    deprecated,
    reason = "libc marks its Mach bindings deprecated in favour of the mach2 crate; these calls are stable kernel ABI"
)]
extern "C" fn on_dump_signal(
    _sig: libc::c_int,
    _info: *mut libc::siginfo_t,
    ctx: *mut libc::c_void,
) {
    // SAFETY: Mach calls on our own task's threads (each suspended only while its registers are
    // read), our own signal context; every port and the thread array are released.
    unsafe {
        let task = libc::mach_task_self();
        let me = libc::mach_thread_self();
        let mut list: *mut libc::mach_port_t = std::ptr::null_mut();
        let mut n: libc::mach_msg_type_number_t = 0;
        Line::new()
            .s(b"vmmate-x86: dump pid ")
            .dec(libc::getpid() as u64)
            .flush();
        if libc::task_threads(task, &mut list, &mut n) == 0 {
            for i in 0..n as usize {
                let t = *list.add(i);
                let mut info: libc::thread_basic_info = std::mem::zeroed();
                let mut cnt = (std::mem::size_of::<libc::thread_basic_info>() / 4) as u32;
                libc::thread_info(
                    t,
                    libc::THREAD_BASIC_INFO as u32,
                    &mut info as *mut _ as *mut i32,
                    &mut cnt,
                );
                if t == me {
                    let ss = (*(*(ctx as *mut libc::ucontext_t)).uc_mcontext).__ss;
                    let lr = ss.__lr & 0x0000_ffff_ffff_fffc;
                    dump_one(task, i, info.run_state, ss.__pc, lr, ss.__fp);
                } else if thread_suspend(t) == 0 {
                    let mut st = [0u32; 68];
                    let mut c = 68u32;
                    let ok = thread_get_state(t, 6, st.as_mut_ptr(), &mut c) == 0;
                    thread_resume(t);
                    if ok {
                        let g = |k: usize| st[2 * k] as u64 | (st[2 * k + 1] as u64) << 32;
                        let lr = g(30) & 0x0000_ffff_ffff_fffc;
                        dump_one(task, i, info.run_state, g(32), lr, g(29));
                    }
                }
                mach_port_deallocate(task, t);
            }
            libc::vm_deallocate(
                task,
                list as usize,
                n as usize * std::mem::size_of::<libc::mach_port_t>(),
            );
        }
        mach_port_deallocate(task, me);
        crate::jit::fault::for_each_guest_thread(|port, cpu| {
            let how: &[u8] = if (*cpu).pending_byte(1) != 0 {
                b" emulating"
            } else {
                b" in native code"
            };
            Line::new()
                .s(b"vmmate-x86: dump guest thread port ")
                .dec(port as u64)
                .s(b" rip ")
                .hex((*cpu).rip)
                .s(b" rsp ")
                .hex((*cpu).gpr[crate::state::reg::RSP])
                .s(how)
                .flush();
        });
        Line::new().s(b"vmmate-x86: dump end").flush();
    }
}

/// Loaded images for naming frames in the signal handler: base (0: free, [`IMG_CLAIMED`]:
/// being filled), a copy of the file name (dyld's path string goes away with the image), and a
/// sequence that is odd while the name is rewritten (a reader that saw the slot change does
/// not trust the name it copied). Slots of removed images are reused.
const IMG_MAX: usize = 2048;
const IMG_NAME_LEN: usize = 48;
const IMG_CLAIMED: u64 = 1;
static IMG_BASE: [AtomicU64; IMG_MAX] = [const { AtomicU64::new(0) }; IMG_MAX];
static IMG_SEQ: [std::sync::atomic::AtomicU32; IMG_MAX] =
    [const { std::sync::atomic::AtomicU32::new(0) }; IMG_MAX];
static IMG_NAME: [[std::sync::atomic::AtomicU8; IMG_NAME_LEN]; IMG_MAX] =
    [const { [const { std::sync::atomic::AtomicU8::new(0) }; IMG_NAME_LEN] }; IMG_MAX];
static IMG_N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A free slot (a removed image's, else a new one), claimed.
fn img_claim() -> Option<usize> {
    let n = IMG_N.load(Ordering::Acquire).min(IMG_MAX);
    for (i, b) in IMG_BASE.iter().enumerate().take(n) {
        if b.compare_exchange(0, IMG_CLAIMED, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            return Some(i);
        }
    }
    loop {
        let i = IMG_N.fetch_add(1, Ordering::AcqRel);
        if i >= IMG_MAX {
            return None;
        }
        if IMG_BASE[i]
            .compare_exchange(0, IMG_CLAIMED, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            return Some(i);
        }
    }
}

/// dyld's add-image callback (normal context): record the image's load address and file name.
extern "C" fn image_added(mh: *const libc::c_void, _slide: isize) {
    // SAFETY: dladdr of the image's own header gives its path, read here while it is loaded.
    let path = unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        if libc::dladdr(mh, &mut info) == 0 || info.dli_fname.is_null() {
            return;
        }
        std::ffi::CStr::from_ptr(info.dli_fname).to_bytes()
    };
    let file = path.rsplit(|&c| c == b'/').next().unwrap_or(path);
    let Some(i) = img_claim() else {
        return;
    };
    IMG_SEQ[i].fetch_add(1, Ordering::AcqRel);
    std::sync::atomic::fence(Ordering::Release);
    for (k, c) in IMG_NAME[i].iter().enumerate() {
        // the last byte stays the terminator
        let b = if k + 1 < IMG_NAME_LEN {
            file.get(k).copied().unwrap_or(0)
        } else {
            0
        };
        c.store(b, Ordering::Relaxed);
    }
    IMG_SEQ[i].fetch_add(1, Ordering::Release);
    IMG_BASE[i].store(mh as u64, Ordering::Release);
}

/// dyld's remove-image callback: the image's entry no longer names addresses.
extern "C" fn image_removed(mh: *const libc::c_void, _slide: isize) {
    let n = IMG_N.load(Ordering::Acquire).min(IMG_MAX);
    for b in IMG_BASE.iter().take(n) {
        let _ = b.compare_exchange(mh as u64, 0, Ordering::AcqRel, Ordering::Relaxed);
    }
}

unsafe extern "C" {
    fn _dyld_register_func_for_add_image(f: extern "C" fn(*const libc::c_void, isize));
    fn _dyld_register_func_for_remove_image(f: extern "C" fn(*const libc::c_void, isize));
}

/// Install the on-demand dump on SIGINFO (`kill -INFO <pid>`) when asked for
/// (`VMMATE_X86_DUMP_SIGNAL=1`: Ctrl+T in a terminal sends SIGINFO to the whole foreground
/// group, so it is not on by default), unless something else handles that signal already.
/// Frames are named image+offset from a table of loaded images kept from now on (no dladdr in
/// the handler).
pub fn install_dump_signal() {
    if !std::env::var("VMMATE_X86_DUMP_SIGNAL").is_ok_and(|v| v == "1") {
        return;
    }
    // SAFETY: dyld calls back for every image loaded now and later.
    unsafe {
        _dyld_register_func_for_add_image(image_added);
        _dyld_register_func_for_remove_image(image_removed);
    }
    // SAFETY: a process-wide handler for a signal nobody else handles (checked first).
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(libc::SIGINFO, std::ptr::null(), &mut old) != 0
            || old.sa_sigaction != libc::SIG_DFL
        {
            return;
        }
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_dump_signal as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGINFO, &sa, std::ptr::null_mut());
    }
}
