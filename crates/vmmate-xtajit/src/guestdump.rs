//! Guest-level thread dump on demand (`VMMATE_X86_GUESTDUMP=1`; F-new-ffx): `kill -INFO <pid>`
//! (scripts/guestdump.py) writes, for every thread of an emulated x64 process:
//! - its Windows thread id, the host thread's run state and Mach suspend count;
//! - where it is: emulating (generated code), in the emulator's own code, or in native code
//!   (ARM64EC code, Wine's unix side, a system call), with the emulator's suspension bytes
//!   (a request recorded and not yet served shows as `pending 1`);
//! - its guest RIP (or native pc) and a guest stack walk: return addresses found on the guest
//!   stack after a call instruction (x64 CALL forms, ARM64 BL/BLR), named as module!export+off
//!   from the process's loader list;
//! - the host frame chain (Wine's unix side: which wait or server request it blocks in).
//!
//! Threads without emulator state (Wine's own unix threads) are listed with their host frames.
//! The file goes to `$WINEPREFIX/.vmmate-guestdump/<pid>-<n>.txt` (stderr without a prefix).
//! The listener is one thread blocked in kevent (no wake-ups until a dump is asked for).
//!
//! The stack walk is a scan, not an unwind: a stale return address left in the frame of a
//! function that already returned can appear. Frames are listed innermost first.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU32, Ordering};

use vmmate_x86::state::{PENDING_OWNED, reg};

use crate::XtThread;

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

/// Copy guest memory without faulting on a bad address.
fn read(addr: u64, buf: &mut [u8]) -> bool {
    if buf.is_empty()
        || addr
            .checked_add(buf.len() as u64)
            .is_none_or(|e| e > 1 << 48)
    {
        return false;
    }
    let mut n = 0usize;
    // SAFETY: the kernel copies into `buf` or fails without touching it.
    #[allow(deprecated, reason = "stable Mach ABI")]
    let r = unsafe {
        vm_read_overwrite(
            libc::mach_task_self(),
            addr as usize,
            buf.len(),
            buf.as_mut_ptr() as usize,
            &mut n,
        )
    };
    r == 0 && n == buf.len()
}

pub(crate) fn r64(addr: u64) -> Option<u64> {
    let mut b = [0u8; 8];
    read(addr, &mut b).then(|| u64::from_le_bytes(b))
}

fn r32(addr: u64) -> Option<u32> {
    let mut b = [0u8; 4];
    read(addr, &mut b).then(|| u32::from_le_bytes(b))
}

/// A loaded image: base, size, name, exports (rva, name) sorted by rva.
struct Module {
    base: u64,
    size: u64,
    name: String,
    exports: Vec<(u32, String)>,
}

/// The process's modules from the PEB's load-order list (read defensively: the loader may be
/// changing it).
fn modules(teb: u64) -> Vec<Module> {
    let mut budget = MAX_EXPORTS;
    let mut out = Vec::new();
    let Some(peb) = r64(teb.wrapping_add(0x60)) else {
        return out;
    };
    let Some(ldr) = r64(peb.wrapping_add(0x18)) else {
        return out;
    };
    let head = ldr.wrapping_add(0x10);
    let mut e = r64(head).unwrap_or(head);
    for _ in 0..1024 {
        if e == head || e == 0 {
            break;
        }
        let (Some(base), Some(size), Some(len), Some(buf)) = (
            r64(e.wrapping_add(0x30)),
            r32(e.wrapping_add(0x40)),
            r64(e.wrapping_add(0x58)).map(|v| (v & 0xffff) as usize),
            r64(e.wrapping_add(0x60)),
        ) else {
            break;
        };
        let mut nb = vec![0u8; len.min(512)];
        let name = if read(buf, &mut nb) {
            let w: Vec<u16> = nb
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            String::from_utf16_lossy(&w)
        } else {
            format!("{base:#x}")
        };
        out.push(Module {
            base,
            size: size as u64,
            exports: exports(base, &mut budget),
            name,
        });
        e = r64(e).unwrap_or(0);
    }
    out
}

/// The most export names read across all modules of one dump (guest-controlled counts).
const MAX_EXPORTS: usize = 200_000;

/// The export names of the PE image at `base` (sorted by rva), at most `budget` of them
/// (decremented by the number read).
fn exports(base: u64, budget: &mut usize) -> Vec<(u32, String)> {
    let mut v = Vec::new();
    let Some(lfanew) = r32(base.wrapping_add(0x3c)) else {
        return v;
    };
    let nt = base.wrapping_add(lfanew as u64);
    let magic = r32(nt.wrapping_add(0x18)).unwrap_or(0) & 0xffff;
    let dir = nt.wrapping_add(if magic == 0x20b { 0x88 } else { 0x78 });
    let (Some(rva), Some(size)) = (r32(dir), r32(dir.wrapping_add(4))) else {
        return v;
    };
    if rva == 0 || size == 0 {
        return v;
    }
    let ed = base.wrapping_add(rva as u64);
    let at = |off: u64| r32(ed.wrapping_add(off));
    let (Some(nnames), Some(funcs), Some(names), Some(ords)) =
        (at(0x18), at(0x1c), at(0x20), at(0x24))
    else {
        return v;
    };
    let rel = |rva: u32, i: u64, w: u64| base.wrapping_add(rva as u64).wrapping_add(w * i);
    let n = (nnames as usize).min(20_000).min(*budget);
    *budget -= n;
    for i in 0..n as u64 {
        let (Some(np), Some(ord)) = (
            r32(rel(names, i, 4)),
            r32(rel(ords, i, 2)).map(|o| o & 0xffff),
        ) else {
            break;
        };
        let Some(f) = r32(rel(funcs, ord as u64, 4)) else {
            break;
        };
        let mut nb = [0u8; 96];
        if !read(base.wrapping_add(np as u64), &mut nb) {
            continue;
        }
        let end = nb.iter().position(|&b| b == 0).unwrap_or(nb.len());
        v.push((f, String::from_utf8_lossy(&nb[..end]).into_owned()));
    }
    v.sort();
    v
}

fn module_of(mods: &[Module], a: u64) -> Option<&Module> {
    mods.iter().find(|m| a >= m.base && a - m.base < m.size)
}

/// `module!export+off` (or `module+rva`), the host symbol outside every guest module.
fn name(mods: &[Module], a: u64) -> String {
    if let Some(m) = module_of(mods, a) {
        let rva = (a - m.base) as u32;
        let i = m.exports.partition_point(|(r, _)| *r <= rva);
        if i > 0 && rva - m.exports[i - 1].0 < 0x10000 {
            let (r, n) = &m.exports[i - 1];
            return format!("{}!{}+{:#x}", m.name, n, rva - r);
        }
        return format!("{}+{rva:#x}", m.name);
    }
    if vmmate_x86::jit::cache::contains(a) {
        return "<generated code>".into();
    }
    vmmate_x86::jit::profile::host_symbol(a)
}

/// Is `ret` a return address: after an x64 CALL, or after an ARM64 BL/BLR?
fn after_call(ret: u64) -> bool {
    let mut b = [0u8; 8];
    if ret < 8 || !read(ret - 8, &mut b) {
        return false;
    }
    // ARM64 (ARM64EC code): BL imm26 or BLR Xn
    let w = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
    if ret & 3 == 0 && (w & 0xfc00_0000 == 0x9400_0000 || w & 0xffff_fc1f == 0xd63f_0000) {
        return true;
    }
    // x64: E8 rel32; FF /2 forms: FF 15 disp32, FF 9x disp32, FF 5x disp8, FF 1x, FF Dx
    // (with or without a REX prefix)
    let at = |k: usize| b[8 - k];
    at(5) == 0xe8
        || (at(6) == 0xff && (at(5) == 0x15 || at(5) & 0xf8 == 0x90))
        || (at(7) == 0xff && at(6) == 0x94)
        || (at(3) == 0xff && (at(2) & 0xf8 == 0x50 || at(2) == 0x14))
        || (at(4) == 0xff && at(3) == 0x54)
        || (at(2) == 0xff && (at(1) & 0xf8 == 0xd0 || at(1) & 0xf8 == 0x10))
}

/// Return addresses on the guest stack from `sp` up to `base` (at most 48, within 512 KiB).
fn scan(mods: &[Module], sp: u64, base: u64) -> Vec<(u64, u64)> {
    let mut v = Vec::new();
    if sp == 0 || base <= sp {
        return v;
    }
    let start = sp & !7;
    let end = base.min(start.saturating_add(512 << 10));
    let mut buf = vec![0u8; (end - start) as usize];
    if !read(start, &mut buf) {
        // partly unreadable: page by page (an unreadable page reads as zeros)
        let mut a = start;
        while a < end {
            let next = (a | 0x3fff).saturating_add(1).min(end);
            let chunk = &mut buf[(a - start) as usize..(next - start) as usize];
            if !read(a, chunk) {
                chunk.fill(0);
            }
            a = next;
        }
    }
    for (k, c) in buf.as_chunks::<8>().0.iter().enumerate() {
        let a = u64::from_le_bytes(*c);
        if a > 0x10000 && module_of(mods, a).is_some() && after_call(a) {
            v.push(((sp & !7) + 8 * k as u64, a));
            if v.len() >= 48 {
                break;
            }
        }
    }
    v
}

/// The host register state of a Mach thread: (x0..x28, fp, lr, sp, pc).
fn host_state(port: libc::mach_port_t) -> Option<[u64; 33]> {
    let mut st = [0u32; 68];
    let mut c = 68u32;
    // SAFETY: the thread is suspended only for the copy (nothing that may hold a lock we need
    // runs on this thread meanwhile).
    let ok = unsafe {
        thread_suspend(port) == 0 && {
            let r = thread_get_state(port, 6, st.as_mut_ptr(), &mut c) == 0;
            thread_resume(port);
            r
        }
    };
    ok.then(|| std::array::from_fn(|k| st[2 * k] as u64 | (st[2 * k + 1] as u64) << 32))
}

fn host_info(port: libc::mach_port_t) -> (i32, i32) {
    // SAFETY: plain query into a local.
    unsafe {
        let mut info: libc::thread_basic_info = std::mem::zeroed();
        let mut cnt = (std::mem::size_of::<libc::thread_basic_info>() / 4) as u32;
        #[allow(deprecated, reason = "stable Mach ABI")]
        libc::thread_info(
            port,
            libc::THREAD_BASIC_INFO as u32,
            &mut info as *mut _ as *mut i32,
            &mut cnt,
        );
        (info.run_state, info.suspend_count)
    }
}

/// The host frame chain from `fp` (pc first), at most 16 frames; the first frame pointer that
/// lies inside [lo, hi) (the guest stack) is returned too.
fn host_frames(s: &[u64; 33], lo: u64, hi: u64) -> (Vec<u64>, Option<u64>) {
    let mut v = vec![s[32]];
    let mut on_guest = (lo..hi).contains(&s[31]).then_some(s[31]);
    let mut f = s[29];
    for _ in 0..16 {
        if f == 0 || f & 7 != 0 {
            break;
        }
        if on_guest.is_none() && (lo..hi).contains(&f) {
            on_guest = Some(f);
        }
        let (Some(next), Some(ret)) = (r64(f), r64(f.wrapping_add(8))) else {
            break;
        };
        let ret = ret & 0x0000_ffff_ffff_fffc;
        if ret == 0 {
            break;
        }
        v.push(ret);
        if next <= f {
            break;
        }
        f = next;
    }
    (v, on_guest)
}

/// The VM region holding `a` (start, end, current/max protection, share mode, user tag), or
/// None for an address no region holds at or above.
fn region(a: u64) -> Option<String> {
    if a < 0x10000 || a >> 47 != 0 {
        return None;
    }
    unsafe extern "C" {
        fn mach_vm_region(
            task: libc::mach_port_t,
            addr: *mut u64,
            size: *mut u64,
            flavor: libc::c_int,
            info: *mut libc::c_int,
            count: *mut u32,
            obj: *mut libc::mach_port_t,
        ) -> libc::c_int;
    }
    // vm_region_extended_info (flavor 13): protection, user_tag, pages resident, ...,
    // share_mode; read as raw ints
    let (mut addr, mut size) = (a, 0u64);
    let mut info = [0i32; 16];
    let mut count = 9u32;
    let mut obj: libc::mach_port_t = 0;
    // SAFETY: plain query into locals.
    #[allow(deprecated, reason = "stable Mach ABI")]
    let r = unsafe {
        mach_vm_region(
            libc::mach_task_self(),
            &mut addr,
            &mut size,
            13,
            info.as_mut_ptr(),
            &mut count,
            &mut obj,
        )
    };
    if r != 0 {
        return None;
    }
    Some(format!(
        "region {addr:#x}-{:#x}{} prot {} user_tag {} resident {} depth/pager/share {:#x}",
        addr.wrapping_add(size),
        if addr > a {
            " (starts above it: unmapped)"
        } else {
            ""
        },
        info[0],
        info[1],
        info[2],
        info[7]
    ))
}

/// The outermost frame pointer of the host chain (Wine's syscall dispatcher's frame for a
/// thread in a system call).
fn last_fp(s: &[u64; 33]) -> u64 {
    let mut f = s[29];
    for _ in 0..16 {
        match r64(f) {
            Some(next)
                if next > f
                    && next & 7 == 0
                    && r64(next.wrapping_add(8)).is_some_and(|r| r != 0) =>
            {
                f = next
            }
            _ => break,
        }
    }
    f
}

static SEQ: AtomicU32 = AtomicU32::new(0);

/// Runs its argument on the registered threads with the thread list held.
pub type WithThreads = fn(&mut dyn FnMut(&[usize]));

/// The first registered thread's TEB (0 without one).
fn first_teb(threads: &[usize]) -> u64 {
    threads
        .iter()
        // SAFETY: registered threads stay alive while the caller holds the thread list.
        .map(|&tp| unsafe { (*(tp as *const XtThread)).teb })
        .find(|&t| t != 0)
        .unwrap_or(0)
}

/// One dump: the module list is read without the thread list held (it can take a while: up
/// to MAX_EXPORTS names), then the threads with it held.
fn dump_all(lock: WithThreads) -> String {
    let mut teb = 0;
    lock(&mut |th| teb = first_teb(th));
    // the TEB's thread may end meanwhile: every read below is guarded
    let mods = if teb != 0 { modules(teb) } else { Vec::new() };
    let mut text = String::new();
    lock(&mut |th| text = dump(th, &mods));
    text
}

/// Write one dump of every thread.
#[allow(deprecated, reason = "mach_absolute_time: stable Mach ABI")]
fn dump(threads: &[usize], mods: &[Module]) -> String {
    let mut o = String::new();
    let (mut ts, me) = (
        libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        // SAFETY: plain query.
        unsafe { libc::pthread_mach_thread_np(libc::pthread_self()) },
    );
    // SAFETY: a clock read into a local.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    let _ = writeln!(
        o,
        "guestdump pid {} at {}.{:06} (CLOCK_MONOTONIC), mach_absolute_time {:#x}: {} emulated threads",
        std::process::id(),
        ts.tv_sec,
        ts.tv_nsec / 1000,
        // SAFETY: plain clock read.
        unsafe { libc::mach_absolute_time() },
        threads.len()
    );
    {
        use vmmate_x86::jit::{fault::HOOK_SIGNALS, xcopy::RECOVERED};
        let _ = writeln!(
            o,
            "faults: Wine hook SIGSEGV {} SIGBUS {} SIGILL {}; guest-code copies recovered {}",
            HOOK_SIGNALS[libc::SIGSEGV as usize].load(Ordering::Relaxed),
            HOOK_SIGNALS[libc::SIGBUS as usize].load(Ordering::Relaxed),
            HOOK_SIGNALS[libc::SIGILL as usize].load(Ordering::Relaxed),
            RECOVERED.load(Ordering::Relaxed)
        );
    }
    let mut known = Vec::new();
    for &tp in threads {
        // SAFETY: registered threads stay alive while the caller holds the thread list.
        let t = unsafe { &*(tp as *const XtThread) };
        known.push(t.mach);
        let tid = crate::suspend::tid_of(t);
        let (stack_base, stack_limit) = (
            r64(t.teb.wrapping_add(8)).unwrap_or(0),
            r64(t.teb.wrapping_add(0x10)).unwrap_or(0),
        );
        let (run, susp) = host_info(t.mach);
        let pend = [
            t.cpu.pending_byte(0),
            t.cpu.pending_byte(1),
            t.cpu.pending_byte(PENDING_OWNED),
        ];
        let _ = write!(
            o,
            "\nthread tid {tid:#x} (teb {:#x}, mach {}) host run_state {run} suspend_count {susp}; pending {} in_emu {} owned {}",
            t.teb, t.mach, pend[0], pend[1], pend[2]
        );
        if t.cpu.bits32 != 0 {
            let _ = write!(o, " (i386)");
        }
        let Some(s) = (if t.mach == me {
            None
        } else {
            host_state(t.mach)
        }) else {
            let _ = writeln!(o, "\n  no register state");
            continue;
        };
        let pc = s[32];
        let in_cache = vmmate_x86::jit::cache::contains(pc);
        let (where_, rip, rsp) = if pend[2] != 0 {
            (
                "emulator run loop (state owned)",
                t.cpu.rip,
                t.cpu.gpr[reg::RSP],
            )
        } else if pend[1] != 0 && in_cache {
            // generated code: RSP lives in its register; RIP is the last one stored
            ("emulating (generated code)", t.cpu.rip, s[15])
        } else if pend[1] != 0 {
            (
                "emulator runtime (helper, translation)",
                t.cpu.rip,
                t.cpu.gpr[reg::RSP],
            )
        } else if module_of(mods, pc).is_some() {
            ("native ARM64EC code", pc, s[31])
        } else {
            ("host code (Wine unix side, a system call)", pc, 0)
        };
        let (hf, on_guest) = host_frames(&s, stack_limit, stack_base);
        // a system call: Wine's dispatcher saved the user registers in its frame at the top of
        // the kernel stack (x0-x28, fp, lr, sp, pc): the first (sp, pc) pair there with sp on the
        // guest stack and pc in a module is where the guest called
        let mut sys = String::new();
        let rsp = if rsp != 0 {
            rsp
        } else if let Some(g) = on_guest {
            g
        } else {
            let top = last_fp(&s);
            let mut found = 0;
            for k in 0..128u64 {
                let at = top.wrapping_add(8 * k);
                let (Some(sp), Some(p)) = (r64(at), r64(at.wrapping_add(8))) else {
                    break;
                };
                if (stack_limit..stack_base).contains(&sp) && module_of(mods, p).is_some() {
                    found = sp;
                    sys = format!("  system call from {p:#x} {}\n", name(mods, p));
                    break;
                }
            }
            found
        };
        let _ = writeln!(
            o,
            "\n  {where_}: rip {rip:#x} {} rsp {rsp:#x} (stack {stack_limit:#x}-{stack_base:#x}); last guest rip {:#x} {}",
            name(mods, rip),
            t.cpu.rip,
            name(mods, t.cpu.rip)
        );
        o.push_str(&sys);
        // (__ulock_wait2: x3 = the timeout in ns, 0 = none; os_sync_wait_on_address_with_deadline:
        // x5 = the mach-absolute deadline)
        let _ = writeln!(
            o,
            "  host pc {pc:#x} x0 {:#x} x1 {:#x} x2 {:#x} x3 {:#x} x4 {:#x} x5 {:#x} x16 {} sp {:#x}",
            s[0], s[1], s[2], s[3], s[4], s[5], s[16] as i64, s[31]
        );
        // the deadline the thread sleeps until, relative to now: a kevent with one change (an
        // EVFILT_TIMER of vmmate-nt's Kq::sleep: data = the Mach-absolute deadline), a ulock
        // wait (x3 = ns)
        let sym = vmmate_x86::jit::profile::host_symbol(pc);
        if pend[1] != 0 && !in_cache {
            // the emulator's own code (a translation): the regions its pointer registers point
            // into (a guest-code copy that cannot finish shows its source page here)
            for r in [1usize, 9, 13] {
                if let Some(desc) = region(s[r]) {
                    let _ = writeln!(o, "  x{r} {:#x}: {desc}", s[r]);
                }
            }
        }
        if sym.contains("!kevent") && s[2] == 1 {
            let mut ch = [0u8; 32];
            if read(s[1], &mut ch) && i16::from_le_bytes([ch[8], ch[9]]) == libc::EVFILT_TIMER {
                let d = u64::from_le_bytes(ch[16..24].try_into().unwrap());
                // SAFETY: plain clock read.
                #[allow(deprecated, reason = "stable Mach ABI")]
                let now = unsafe { libc::mach_absolute_time() };
                let _ = writeln!(
                    o,
                    "  sleeps until a timer: {:.1} ms from now",
                    (d as i64 - now as i64) as f64 / 24_000.0
                );
            }
        } else if sym.contains("__ulock_wait2") {
            let _ = writeln!(
                o,
                "  ulock timeout {}",
                if s[3] == 0 {
                    "none".to_string()
                } else {
                    format!("{:.1} ms", s[3] as f64 / 1e6)
                }
            );
        }
        for a in &hf {
            let _ = writeln!(o, "    host {a:#x} {}", name(mods, *a));
        }
        for (at, a) in scan(mods, rsp, stack_base) {
            let _ = writeln!(o, "    guest [{at:#x}] {a:#x} {}", name(mods, a));
        }
    }
    // the other threads (Wine's unix threads, this one)
    // SAFETY: the task's own thread list, deallocated below.
    #[allow(deprecated, reason = "stable Mach ABI")]
    unsafe {
        let task = libc::mach_task_self();
        let mut list: *mut libc::mach_port_t = std::ptr::null_mut();
        let mut n: libc::mach_msg_type_number_t = 0;
        if libc::task_threads(task, &mut list, &mut n) == 0 {
            for i in 0..n as usize {
                let p = *list.add(i);
                if p != me && !known.contains(&p) {
                    let (run, susp) = host_info(p);
                    let _ = writeln!(
                        o,
                        "\nhost thread mach {p} run_state {run} suspend_count {susp}"
                    );
                    if let Some(s) = host_state(p) {
                        for a in host_frames(&s, 0, 0).0 {
                            let _ = writeln!(o, "    host {a:#x} {}", name(mods, a));
                        }
                    }
                }
                mach_port_deallocate(task, p);
            }
            libc::vm_deallocate(
                task,
                list as usize,
                n as usize * std::mem::size_of::<libc::mach_port_t>(),
            );
        }
    }
    o
}

/// Write `text` to a new `<pid>-<n>.txt` in `dir`: never through a symbolic link, never over
/// an existing file, never blocking on a FIFO planted under that name (mode 0600).
fn write_new(dir: &std::path::Path, text: &str) -> bool {
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
    let _ = std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir);
    for _ in 0..64 {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(dir.join(format!("{}-{n}.txt", std::process::id())));
        match f {
            Ok(mut f) => return f.write_all(text.as_bytes()).is_ok(),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return false,
        }
    }
    false
}

/// Start the SIGINFO listener (once per process) when `VMMATE_X86_GUESTDUMP` is set; `lock`
/// runs its argument on the registered threads with the thread list held (no thread ends
/// meanwhile).
pub fn start(lock: WithThreads) {
    if std::env::var_os("VMMATE_X86_GUESTDUMP").is_none() {
        return;
    }
    let dir = std::env::var_os("WINEPREFIX")
        .map(|p| std::path::PathBuf::from(p).join(".vmmate-guestdump"));
    let _ = std::thread::Builder::new()
        .name("vmmate-guestdump".into())
        .spawn(move || {
            // SAFETY: a private kqueue watching SIGINFO (whose default action is to discard
            // it: the process is not disturbed, kqueue still records the delivery).
            unsafe {
                let kq = libc::kqueue();
                if kq < 0 {
                    return;
                }
                let mut ev: libc::kevent = std::mem::zeroed();
                ev.ident = libc::SIGINFO as usize;
                ev.filter = libc::EVFILT_SIGNAL;
                ev.flags = libc::EV_ADD;
                if libc::kevent(kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) < 0 {
                    return;
                }
                loop {
                    let mut got: libc::kevent = std::mem::zeroed();
                    let r = libc::kevent(kq, std::ptr::null(), 0, &mut got, 1, std::ptr::null());
                    if r != 1 {
                        if r < 0
                            && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                        {
                            continue;
                        }
                        // a kqueue that fails otherwise keeps failing: stop listening
                        libc::close(kq);
                        return;
                    }
                    let text = dump_all(lock);
                    let written = dir.as_ref().is_some_and(|d| write_new(d, &text));
                    if !written {
                        eprint!("{text}");
                    }
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    const PG: usize = 0x4000;

    /// `n` pages, read-write, with page `none` made inaccessible.
    fn pages(n: usize, none: Option<usize>) -> *mut u8 {
        // SAFETY: a private anonymous mapping, leaked for the test.
        unsafe {
            let p = libc::mmap(
                std::ptr::null_mut(),
                n * PG,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            );
            assert_ne!(p, libc::MAP_FAILED);
            let p = p as *mut u8;
            if let Some(k) = none {
                libc::mprotect(p.add(k * PG) as *mut _, PG, libc::PROT_NONE);
            }
            p
        }
    }

    #[test]
    fn guarded_reads() {
        let p = pages(2, Some(1)) as u64;
        assert_eq!(r64(p), Some(0));
        // a NOACCESS page (a guest's NOACCESS TEB): no fault
        assert_eq!(r64(p + PG as u64 + 0x48), None);
        // a read straddling into it, and addresses that wrap
        assert_eq!(r64(p + PG as u64 - 4), None);
        assert_eq!(r64(u64::MAX - 3), None);
        assert_eq!(r32(u64::MAX), None);
        assert!(!read(p, &mut []));
    }

    #[test]
    fn module_bounds_wrap() {
        let m = [Module {
            base: u64::MAX - 0xfff,
            size: 0x1_0000,
            name: "m".into(),
            exports: Vec::new(),
        }];
        assert!(module_of(&m, u64::MAX - 0x10).is_some());
        assert!(module_of(&m, 0x10).is_none());
        assert!(!after_call(3));
    }

    /// A PE export directory claiming 0xffffffff names.
    fn fake_pe() -> u64 {
        let p = pages(16, None);
        // SAFETY: inside the mapping.
        unsafe {
            let w32 = |off: usize, v: u32| (p.add(off) as *mut u32).write_unaligned(v);
            w32(0x3c, 0x80);
            w32(0x80 + 0x18, 0x20b);
            w32(0x80 + 0x88, 0x1000); // export directory rva
            w32(0x80 + 0x8c, 0x100);
            w32(0x1000 + 0x18, u32::MAX); // NumberOfNames
            w32(0x1000 + 0x1c, 0x2000); // functions
            w32(0x1000 + 0x20, 0x3000); // names
            w32(0x1000 + 0x24, 0x2000); // ordinals
        }
        p as u64
    }

    #[test]
    fn export_budget_is_shared() {
        let base = fake_pe();
        let mut budget = 25_000;
        let a = exports(base, &mut budget);
        // one module reads at most 20k, the next only what is left
        assert_eq!(a.len(), 20_000);
        assert_eq!(budget, 5_000);
        let b = exports(base, &mut budget);
        assert_eq!(b.len(), 5_000);
        assert_eq!(budget, 0);
        assert!(exports(base, &mut budget).is_empty());
        // a header that points at an unreadable page (an address 4 GB away may be mapped by
        // another test's allocation: the last page of the image is made inaccessible instead)
        // SAFETY: inside the mapping (16 pages, the last one unused by fake_pe).
        unsafe {
            libc::mprotect((base + 15 * PG as u64) as *mut _, PG, libc::PROT_NONE);
            ((base + 0x3c) as *mut u32).write((15 * PG) as u32);
        }
        let mut budget = 10;
        assert!(exports(base, &mut budget).is_empty());
    }

    #[test]
    fn scan_skips_unreadable_pages() {
        // stack: pages 0..3 with page 1 inaccessible; a "module" with a CALL before `ret`
        let st = pages(3, Some(1)) as u64;
        let code = pages(1, None) as u64;
        let ret = code + 0x105;
        // SAFETY: inside the mappings.
        unsafe {
            *((code + 0x100) as *mut u8) = 0xe8;
            ((st + 8) as *mut u64).write(ret);
            ((st + 2 * PG as u64 + 16) as *mut u64).write(ret);
        }
        let m = [Module {
            base: code,
            size: PG as u64,
            name: "m".into(),
            exports: Vec::new(),
        }];
        let v = scan(&m, st, st + 3 * PG as u64);
        assert_eq!(v, vec![(st + 8, ret), (st + 2 * PG as u64 + 16, ret)]);
        // a stack near the top of the address space
        assert!(scan(&m, u64::MAX - 64, u64::MAX).is_empty());
    }

    #[test]
    fn dump_file_is_new_and_not_followed() {
        let d = std::env::temp_dir().join(format!("vmm-guestdump-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // the names the next dumps would take: a symlink, a FIFO, a regular file
        let next = SEQ.load(Ordering::Relaxed);
        let pid = std::process::id();
        let at = |k: u32| d.join(format!("{pid}-{}.txt", next + k));
        let victim = d.join("victim");
        std::fs::write(&victim, "keep").unwrap();
        std::os::unix::fs::symlink(&victim, at(0)).unwrap();
        let fifo = std::ffi::CString::new(at(1).to_str().unwrap()).unwrap();
        // SAFETY: a plain mkfifo.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        std::fs::write(at(2), "old").unwrap();
        assert!(write_new(&d, "dump"));
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        assert_eq!(std::fs::read_to_string(at(2)).unwrap(), "old");
        assert_eq!(std::fs::read_to_string(at(3)).unwrap(), "dump");
        std::fs::remove_dir_all(&d).unwrap();
    }
}
