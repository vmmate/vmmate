//! V8's lazy WebAssembly jump-table slot (Signal) under the mapping shapes V8
//! and Wine give its page: a code region reserved large and committed in 4 KiB steps, protection
//! flipped around a patch (and the read-write-execute case), a second thread running the slot
//! while the first patches it, a remap of the page, a double mapping. In each shape a thread
//! calls the slot (`jmp <lazy entry>`), the lazy entry jumps to the "builtin", which writes the
//! compiled function, patches the 8-byte slot (`jmp <code>; int3 x3`) and jumps to the slot
//! again: the second run of the slot must reach the new code (one compile), never the lazy
//! entry again (Signal compiled the same function for ever).
//!
//! Wine's side is modelled here: a 4 KiB protection table (`PROT4K`) whose union is each host
//! page's protection (what `vmm_vm_host_prot` answers), applied through the engine's host
//! filter (`Hook::Filter`, emu-12b) or without it (`Hook::Plain`), and the PE-side
//! notifications (NotifyMemoryAlloc, NotifyMemoryProtect) as `Jit::invalidate` of the exact
//! 4 KiB range. With 16 KiB host pages (the Mac) a 4 KiB step shares the slot's host page.
//!
//! Its own test binary: smc, the fault handler and the protection hook are process-wide.

use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use vmmate_x86::jit::{Config, JitThread, SharedJit, deferred, fault, smc};
use vmmate_x86::state::reg;
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Exit};

const SUB: u64 = 0x1000;
const REGION: u64 = 0x10_0000;
const SUBS: usize = (REGION / SUB) as usize;
/// Offsets in the region: the slot and its lazy entry in the third 4 KiB page of the first
/// 16 KiB host page, the compiled code in the
/// fourth, the builtin in a host page of its own.
const SLOT: u64 = 0x20f8;
const LAZY: u64 = 0x2400;
const TARGET: u64 = 0x3000;
const BUILTIN: u64 = 0x8_0000;
const RW: i32 = libc::PROT_READ | libc::PROT_WRITE;
const RX: i32 = libc::PROT_READ | libc::PROT_EXEC;
const RWX: i32 = RW | libc::PROT_EXEC;

static BASE: AtomicU64 = AtomicU64::new(0);
static PROT4K: [AtomicI32; SUBS] = [const { AtomicI32::new(0) }; SUBS];

/// The host protection Wine gives a host page: the union of its 4 KiB pages' protections, no
/// execute on the host (engine patch arm64/0021).
fn union(page: u64) -> Option<i32> {
    let base = BASE.load(Ordering::Acquire);
    if page < base || page >= base + REGION {
        return None;
    }
    let first = ((page - base) / SUB) as usize;
    let n = (smc::page_size() / SUB).max(1) as usize;
    Some((first..first + n).fold(0, |a, i| a | PROT4K[i].load(Ordering::Acquire) & RW))
}

/// `vmm_vm_host_prot` (engine patch 0057) for the region.
unsafe extern "C" fn wine_prot(page: usize) -> libc::c_int {
    union(page as u64).unwrap_or(-1)
}

/// The builtin: `entry` calls the slot twice; the lazy path reaches `compile`, which (thread A,
/// R13 = 0) counts in R12, gives up at 3, stops at `host1` (code space committed), writes
/// `mov eax, 42; ret` through RSI, stops at `host2`, patches the slot through RDI, stops at
/// `host3` and jumps to the slot (RBX). Thread B (R13 = 1) spins calling the slot until it
/// returns 42 or R14 runs out; its lazy path returns 0. Only local labels are referenced (Mach-O
/// relocations otherwise).
const SRC: &str = "
.globl _entry
_entry:
    call *%rbx
    call *%rbx
.globl _end
_end:
Lend:
    nop
.globl _compile
_compile:
    pop %r15
    cmp $1, %r13
    je Lspin_lazy
    inc %r12
    cmp $3, %r12
    jae Lend
.globl _host1
_host1:
    nop
    movl $0x00002ab8, (%rsi)
    movw $0xc300, 4(%rsi)
.globl _host2
_host2:
    nop
    mov %rbp, %rax
    sub %rbx, %rax
    sub $5, %rax
    mov %eax, %eax
    shl $8, %rax
    or $0xe9, %rax
    movabs $0xcccccc0000000000, %rcx
    or %rcx, %rax
    mov %rax, (%rdi)
.globl _host3
_host3:
    nop
    jmp *%rbx
Lspin_lazy:
    xor %eax, %eax
    ret
.globl _spin
_spin:
Lspin:
    xor %eax, %eax
    call *%rbx
    cmp $42, %eax
    je Lspun
    dec %r14
    jnz Lspin
Lspun:
.globl _spun
_spun:
    nop
";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hook {
    /// The engine's host filter and closing call (emu-12b).
    Filter,
    /// No host hook: Wine's `mprotect` alone.
    Plain,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Step {
    /// `host1`: the function is compiled, its code about to be written.
    Compiled,
    /// `host2`: the slot about to be patched.
    Patch,
    /// `host3`: the slot patched, about to be jumped to.
    Patched,
}

struct Env<'a> {
    j: Arc<SharedJit>,
    base: u64,
    hook: Hook,
    obj: &'a testkit::Object,
    /// Where the guest writes the slot and the code (another view when double-mapped).
    wbase: u64,
    /// The lazy entry's offset.
    lazy: u64,
}

fn poke(addr: u64, bytes: &[u8]) {
    for (i, &b) in bytes.iter().enumerate() {
        // SAFETY: inside a writable mapping of the test.
        unsafe { std::ptr::write_volatile((addr + i as u64) as *mut u8, b) };
    }
}

fn rel32(from_end: u64, to: u64) -> [u8; 4] {
    ((to as i64 - from_end as i64) as i32).to_le_bytes()
}

impl Env<'_> {
    fn sym(&self, name: &str) -> u64 {
        self.base + BUILTIN + (self.obj.sym(name) - self.obj.sym("entry")) as u64
    }

    /// Wine applies `prot` to the 4 KiB pages of `[addr, addr+len)`: each host page gets the
    /// union of its 4 KiB pages, through the host filter with `Hook::Filter`.
    fn apply(&self, addr: u64, len: u64, prot: i32) {
        for i in (addr - self.base) / SUB..(addr + len - self.base).div_ceil(SUB) {
            PROT4K[i as usize].store(prot, Ordering::Release);
        }
        let ps = smc::page_size();
        let lo = addr & !(ps - 1);
        let hi = (addr + len).next_multiple_of(ps);
        let f = if self.hook == Hook::Filter {
            smc::host_filter_begin(lo, hi)
        } else {
            smc::FILTER_OFF
        };
        let mut page = lo;
        while page < hi {
            let want = union(page).unwrap();
            let p = if f == smc::FILTER_PAGES {
                smc::host_filter_page(page, want)
            } else {
                want
            };
            // SAFETY: a host page of the test's reservation.
            let r = unsafe { libc::mprotect(page as *mut libc::c_void, ps as usize, p) };
            assert_eq!(r, 0);
            page += ps;
        }
        if f != smc::FILTER_OFF {
            smc::host_filter_end();
        } else if self.hook == Hook::Filter && smc::host_writable(lo, hi) {
            deferred::push(lo, hi - lo);
        }
    }

    /// A flush notification (`xt_flush`).
    fn flush(&self, addr: u64, len: u64) {
        self.j.lock().invalidate(addr, len);
    }

    /// VirtualAlloc(MEM_COMMIT) and its NotifyMemoryAlloc (`XT_FLUSH_IF_CODE`).
    fn commit(&self, off: u64, len: u64, prot: i32) {
        self.apply(self.base + off, len, prot);
        if smc::commit_may_matter(self.base + off, len) {
            self.flush(self.base + off, len);
        }
    }

    /// VirtualProtect and its NotifyMemoryProtect (writable, or not executable).
    fn protect(&self, off: u64, len: u64, prot: i32) {
        self.apply(self.base + off, len, prot);
        if prot & libc::PROT_WRITE != 0 || prot & libc::PROT_EXEC == 0 {
            self.flush(self.base + off, len);
        }
    }

    fn cpu(&self, rip: u64, stack: &mut [u64]) -> CpuState {
        let mut cpu = CpuState::new();
        cpu.rip = rip;
        cpu.gpr[reg::RSP] = stack.as_mut_ptr() as u64 + 8 * (stack.len() as u64 - 12);
        cpu.gpr[reg::RBX] = self.base + SLOT;
        cpu.gpr[reg::RDI] = self.wbase + SLOT;
        cpu.gpr[reg::RBP] = self.base + TARGET;
        cpu.gpr[reg::RSI] = self.wbase + TARGET;
        cpu
    }

    /// Thread A: call, compile and patch, call again. Ok when the second call ran the code.
    fn run_a(&self, at: fn(&Env, Step)) -> Result<(), String> {
        let mut th = JitThread::new(self.j.clone());
        let mut stack = vec![0u64; 512];
        let mut cpu = self.cpu(self.sym("entry"), &mut stack);
        let stops = [
            (self.sym("host1"), Step::Compiled),
            (self.sym("host2"), Step::Patch),
            (self.sym("host3"), Step::Patched),
        ];
        for _ in 0..32 {
            // SAFETY: the code lies in the test's mappings, the stack is ours.
            let e = unsafe { th.run(&mut cpu) };
            match e {
                Exit::Boundary(a) if a == self.sym("end") => {
                    let (eax, n) = (cpu.gpr[reg::RAX], cpu.gpr[reg::R12]);
                    return if eax == 42 && n == 1 {
                        Ok(())
                    } else {
                        Err(format!(
                            "eax {eax} compiles {n} (a stale slot compiles again)"
                        ))
                    };
                }
                Exit::Boundary(a) => {
                    let Some(&(_, s)) = stops.iter().find(|(h, _)| *h == a) else {
                        return Err(format!("exit at {a:#x}"));
                    };
                    at(self, s);
                    cpu.rip = a + 1;
                }
                e => return Err(format!("{e:?}")),
            }
        }
        Err("no end".into())
    }

    /// Thread B: spin on the slot until it returns 42 (Ok) or 400M calls went by.
    fn run_b(&self) -> Result<(), String> {
        let mut th = JitThread::new(self.j.clone());
        let mut stack = vec![0u64; 512];
        let mut cpu = self.cpu(self.sym("spin"), &mut stack);
        cpu.gpr[reg::R13] = 1;
        cpu.gpr[reg::R14] = 400_000_000;
        // SAFETY: as run_a.
        let e = unsafe { th.run(&mut cpu) };
        if e == Exit::Boundary(self.sym("spun")) && cpu.gpr[reg::RAX] == 42 {
            Ok(())
        } else {
            Err(format!(
                "spinner {e:?} eax {} left {}",
                cpu.gpr[reg::RAX],
                cpu.gpr[reg::R14]
            ))
        }
    }
}

/// A fresh reservation (PROT_NONE, 64 KiB aligned) with the builtin committed.
fn env(hook: Hook, obj: &testkit::Object) -> Env<'_> {
    // SAFETY: a fresh anonymous reservation of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            2 * REGION as usize,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    let base = (m as u64).next_multiple_of(0x1_0000);
    for p in &PROT4K {
        p.store(0, Ordering::Release);
    }
    BASE.store(base, Ordering::Release);
    let e = Env {
        j: SharedJit::new(Config::default()),
        base,
        hook,
        obj,
        wbase: base,
        lazy: LAZY,
    };
    e.commit(BUILTIN, 0x4000, RWX);
    poke(base + BUILTIN, &obj.text[obj.sym("entry")..]);
    for s in ["end", "host1", "host2", "host3", "spun"] {
        let a = e.sym(s);
        e.j.lock().add_exit(a);
    }
    e
}

/// The slot (`jmp lazy; int3 x3`) and its lazy entry (`push 7; jmp compile`) through `w`.
fn write_table(e: &Env, w: u64) {
    let mut slot = vec![0xe9];
    slot.extend(rel32(e.base + SLOT + 5, e.base + e.lazy));
    slot.extend([0xcc; 3]);
    poke(w + SLOT, &slot);
    let mut lazy = vec![0x68, 7, 0, 0, 0, 0xe9];
    lazy.extend(rel32(e.base + e.lazy + 10, e.sym("compile")));
    poke(w + e.lazy, &lazy);
}

struct Shape {
    name: &'static str,
    hook: Hook,
    threads: bool,
    setup: fn(&mut Env),
    at: fn(&Env, Step),
}

fn none(_: &Env, _: Step) {}

fn rwx_table(e: &mut Env) {
    e.commit(0, 0x4000, RWX);
    write_table(e, e.base);
}

/// V8's layout: the lazy-compile table in another page than the jump table (the slot
/// runs into its lazy entry 0xb600 bytes on). The slot's `jmp` is threaded into the
/// lazy entry's block, so the block's first byte lies in a page none of its translated
/// instructions does.
fn far_lazy(e: &mut Env) {
    e.commit(0, 0x4000, RWX);
    e.commit(0xc000, 0x4000, RWX);
    e.lazy = 0xd6f6;
    write_table(e, e.base);
}

fn table_only(e: &mut Env) {
    e.commit(0x2000, SUB, RWX);
    write_table(e, e.base);
}

fn commit_target(e: &Env, s: Step) {
    if s == Step::Compiled {
        e.commit(TARGET, SUB, RWX);
    }
}

fn recommit_both(e: &Env, s: Step) {
    if s == Step::Compiled {
        e.commit(0x2000, 2 * SUB, RWX);
    }
}

fn wx_table(e: &mut Env) {
    e.commit(0x2000, SUB, RW);
    write_table(e, e.base);
    e.protect(0x2000, SUB, RX);
}

fn wx_flip(e: &Env, s: Step) {
    match s {
        Step::Compiled => e.commit(TARGET, SUB, RW),
        Step::Patch => {
            e.protect(TARGET, SUB, RX);
            e.protect(0x2000, SUB, RW);
        }
        Step::Patched => e.protect(0x2000, SUB, RX),
    }
}

fn split_table(e: &mut Env) {
    rwx_table(e);
    e.commit(0x4000, 0x4000, RW);
}

fn split_merge(e: &Env, s: Step) {
    if s != Step::Compiled {
        return;
    }
    e.protect(0x4000, SUB, libc::PROT_READ);
    e.protect(0x5000, SUB, RW);
    e.protect(0x4000, 0x4000, RW);
    e.protect(0x1000, SUB, libc::PROT_READ);
    e.protect(0x1000, SUB, RWX);
    e.commit(TARGET, SUB, RWX);
}

/// Wine's decommit and recommit of a whole host page (`mmap` over it) with the bytes put back:
/// our write protection goes with the old mapping. `contents`: the engine's host hook reports
/// it (VMM_HOST_CONTENTS, a deferred invalidation of the host page).
fn remap(e: &Env, contents: bool) {
    let ps = smc::page_size();
    let lo = e.base;
    let mut keep = vec![0u8; ps as usize];
    // SAFETY: the readable host page of the table.
    unsafe { std::ptr::copy_nonoverlapping(lo as *const u8, keep.as_mut_ptr(), keep.len()) };
    // SAFETY: replacing a host page of our own reservation.
    let m = unsafe {
        libc::mmap(
            lo as *mut libc::c_void,
            ps as usize,
            RW,
            libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
            -1,
            0,
        )
    };
    assert_eq!(m as u64, lo);
    if contents && smc::host_change_matters(lo, lo + ps, true) {
        deferred::push(lo, ps);
    }
    poke(lo, &keep);
    e.commit(TARGET, SUB, RWX);
}

fn remap_reported(e: &Env, s: Step) {
    if s == Step::Compiled {
        remap(e, true);
    }
}

fn remap_unreported(e: &Env, s: Step) {
    if s == Step::Compiled {
        remap(e, false);
    }
}

fn flush_code(e: &Env, s: Step) {
    if s == Step::Patch {
        e.flush(e.base + TARGET, SUB);
    }
}

const SHAPES: &[Shape] = &[
    Shape {
        name: "lazy entry in another page (the slot's jmp threaded)",
        hook: Hook::Filter,
        threads: false,
        setup: far_lazy,
        at: none,
    },
    Shape {
        name: "lazy entry in another page, second thread spinning",
        hook: Hook::Filter,
        threads: true,
        setup: far_lazy,
        at: none,
    },
    Shape {
        name: "rwx, committed whole",
        hook: Hook::Filter,
        threads: false,
        setup: rwx_table,
        at: none,
    },
    Shape {
        name: "rwx, code committed next to the slot",
        hook: Hook::Filter,
        threads: false,
        setup: table_only,
        at: commit_target,
    },
    Shape {
        name: "rwx, code committed next to the slot, no host hook",
        hook: Hook::Plain,
        threads: false,
        setup: table_only,
        at: commit_target,
    },
    Shape {
        name: "rwx, slot page committed again with the code",
        hook: Hook::Filter,
        threads: false,
        setup: table_only,
        at: recommit_both,
    },
    Shape {
        name: "w^x flip around the patch",
        hook: Hook::Filter,
        threads: false,
        setup: wx_table,
        at: wx_flip,
    },
    Shape {
        name: "w^x flip around the patch, no host hook",
        hook: Hook::Plain,
        threads: false,
        setup: wx_table,
        at: wx_flip,
    },
    Shape {
        name: "protection calls split and merge entries",
        hook: Hook::Filter,
        threads: false,
        setup: split_table,
        at: split_merge,
    },
    Shape {
        name: "slot host page remapped, contents reported",
        hook: Hook::Filter,
        threads: false,
        setup: rwx_table,
        at: remap_reported,
    },
    Shape {
        name: "slot host page remapped, only the 4 KiB commit notified",
        hook: Hook::Filter,
        threads: false,
        setup: rwx_table,
        at: remap_unreported,
    },
    Shape {
        name: "instruction-cache flush of the new code",
        hook: Hook::Filter,
        threads: false,
        setup: rwx_table,
        at: flush_code,
    },
    Shape {
        name: "second thread runs the slot while it is patched",
        hook: Hook::Filter,
        threads: true,
        setup: table_only,
        at: commit_target,
    },
];

fn report(e: &Env, name: &str, err: &str) -> String {
    let slot = e.base + SLOT;
    format!(
        "[{name}] {err}: slot {}{}",
        smc::audit(slot),
        if smc::tracked(slot) {
            String::new()
        } else {
            format!("; {}", smc::why(slot))
        }
    )
}

fn drop_env(e: Env) {
    let base = e.base;
    drop(e);
    // SAFETY: the reservation of this shape.
    unsafe { libc::munmap(base as *mut libc::c_void, REGION as usize) };
}

#[test]
fn a_patched_slot_is_reached_in_every_mapping_shape() {
    // SAFETY: set before any other thread of this binary reads the environment.
    unsafe { std::env::set_var("VMMATE_X86_UNTRACKED", "1") };
    smc::enable();
    fault::install_guest_faults();
    smc::set_wine_prot_for_tests(Some(wine_prot));
    let obj = testkit::assemble(SRC).expect("assemble");
    let mut failures = Vec::new();
    for s in SHAPES {
        let mut e = env(s.hook, &obj);
        (s.setup)(&mut e);
        let res = if s.threads {
            std::thread::scope(|sc| {
                let b = sc.spawn(|| e.run_b());
                std::thread::sleep(std::time::Duration::from_millis(30));
                let a = e.run_a(s.at);
                let b = b.join().unwrap();
                a.and(b)
            })
        } else {
            e.run_a(s.at)
        };
        match res {
            Ok(()) => eprintln!("[{}] ok", s.name),
            Err(err) => {
                let r = report(&e, s.name, &err);
                eprintln!("{r}");
                failures.push(r);
            }
        }
        drop_env(e);
    }
    failures.extend(double_map(&obj));
    failures.extend(table_full(&obj));
    smc::set_wine_prot_for_tests(None);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The slot's host page gets no slot (its probe window full): a write there faults nowhere.
fn table_full(obj: &testkit::Object) -> Option<String> {
    let mut e = env(Hook::Filter, obj);
    rwx_table(&mut e);
    let filled = smc::fill_window_for_tests(e.base);
    let res = e.run_a(none);
    let out = match res {
        Ok(()) => {
            eprintln!("[table full] ok");
            None
        }
        Err(err) => {
            let r = report(&e, "table full", &err);
            eprintln!("{r}");
            Some(r)
        }
    };
    smc::empty_slots_for_tests(filled);
    drop_env(e);
    out
}

/// The table's host page double-mapped (a shared file): run through a read-only view, written
/// through a read-write one, as .NET's W^X does.
fn double_map(obj: &testkit::Object) -> Option<String> {
    let dir = std::env::temp_dir().join(format!("vmm-smc-shapes-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("section");
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    f.set_len(0x4000).unwrap();
    let mut e = env(Hook::Filter, obj);
    // SAFETY: mapping the file over the table's 16 KiB of our reservation, and a second view.
    let (x, w) = unsafe {
        let x = libc::mmap(
            e.base as *mut libc::c_void,
            0x4000,
            libc::PROT_READ,
            libc::MAP_SHARED | libc::MAP_FIXED,
            f.as_raw_fd(),
            0,
        );
        let w = libc::mmap(
            std::ptr::null_mut(),
            0x4000,
            RW,
            libc::MAP_SHARED,
            f.as_raw_fd(),
            0,
        );
        (x as u64, w as u64)
    };
    assert_eq!(x, e.base);
    assert_ne!(w, libc::MAP_FAILED as u64);
    for p in &PROT4K[..4] {
        p.store(RX, Ordering::Release);
    }
    e.wbase = w;
    write_table(&e, w);
    let out = match e.run_a(none) {
        Ok(()) => {
            eprintln!("[double map] ok");
            None
        }
        Err(err) => {
            let r = report(&e, "double map", &err);
            eprintln!("{r}");
            Some(r)
        }
    };
    drop_env(e);
    // SAFETY: the second view.
    unsafe { libc::munmap(w as *mut libc::c_void, 0x4000) };
    let _ = std::fs::remove_dir_all(&dir);
    out
}
