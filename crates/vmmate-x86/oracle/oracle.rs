//! x86-64 conformance/benchmark oracle. Built by vmmate-x86's build.rs for
//! x86_64-apple-darwin and run under Rosetta 2 (testing only: Rosetta is the reference CPU), or
//! for x86_64-unknown-linux-gnu beside the aarch64 Linux test build (the host CPU is the
//! reference there).
//!
//! Protocol on stdin/stdout (little endian):
//!   request : u32 cmd (0 = end, 1 = run case, 2 = bench case, 3 = bench AOT kernel)
//!   cmd 1/2 : u64 code_addr, u32 code_len, code, u64 data_addr, u32 data_len, data, Snap,
//!             (cmd 2: u32 reps)
//!   cmd 3   : u32 kernel id, u64 a0, a1, a2, a3, u32 buf_len, u32 reps
//!   reply 1 : u32 status (0, or the signal the snippet raised: then the oracle exits), Snap, data
//!   reply 2 : u32 status, Snap, data, u64 best ns
//!   reply 3 : u64 result, u64 best ns
//!
//! Snippets run with every register (incl. RSP, RFLAGS, XMM, MXCSR) loaded from the snapshot and
//! end by falling through to code_addr + code_len, where a stub captures the full state.

use std::io::{Read, Write};
use std::time::Instant;

#[repr(C)]
#[derive(Clone, Copy)]
struct Snap {
    gpr: [u64; 16],
    rflags: u64,
    mxcsr: u64,
    xmm: [[u64; 2]; 16],
}
const SNAP: usize = 400;
const REGION: usize = 0x10000;
const STUB: usize = 0xf000;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    static mach_task_self_: u32;
    fn mach_vm_allocate(task: u32, addr: *mut u64, size: u64, flags: i32) -> i32;
}
#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
}
unsafe extern "C" {
    fn munmap(addr: *mut u8, len: usize) -> i32;
    fn mprotect(addr: *mut u8, len: usize, prot: i32) -> i32;
    fn sigaction(sig: i32, act: *const SigAction, old: *mut SigAction) -> i32;
    fn sigaltstack(ss: *const StackT, old: *mut StackT) -> i32;
    fn write(fd: i32, buf: *const u8, n: usize) -> isize;
    fn _exit(code: i32) -> !;
}
const PROT_RX: i32 = 5;
const PROT_RW: i32 = 3;

std::arch::global_asm!(include_str!("kernels.s"), options(att_syntax));
// kernels.s names its symbols the Mach-O way (leading underscore); ELF names them without
#[cfg(target_os = "linux")]
std::arch::global_asm!(
    ".globl mvk_intloop", ".set mvk_intloop, _mvk_intloop",
    ".globl mvk_copy", ".set mvk_copy, _mvk_copy",
    ".globl mvk_sse", ".set mvk_sse, _mvk_sse",
    ".globl mvk_fib", ".set mvk_fib, _mvk_fib",
    ".globl mvk_sieve", ".set mvk_sieve, _mvk_sieve",
);
unsafe extern "win64" {
    fn mvk_intloop(n: u64) -> u64;
    fn mvk_copy(dst: u64, src: u64, n: u64) -> u64;
    fn mvk_sse(dst: u64, a: u64, b: u64, n: u64) -> u64;
    fn mvk_fib(n: u64) -> u64;
    fn mvk_sieve(buf: u64, n: u64) -> u64;
}

fn rd<const N: usize>(r: &mut impl Read) -> Option<[u8; N]> {
    let mut b = [0u8; N];
    r.read_exact(&mut b).ok()?;
    Some(b)
}
fn u32r(r: &mut impl Read) -> Option<u32> {
    Some(u32::from_le_bytes(rd(r)?))
}
fn u64r(r: &mut impl Read) -> Option<u64> {
    Some(u64::from_le_bytes(rd(r)?))
}
fn bytes(r: &mut impl Read, n: usize) -> Option<Vec<u8>> {
    let mut v = vec![0u8; n];
    r.read_exact(&mut v).ok()?;
    Some(v)
}

struct Asm(Vec<u8>);
impl Asm {
    fn b(&mut self, x: &[u8]) {
        self.0.extend_from_slice(x);
    }
    fn d32(&mut self, v: i32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    /// RIP-relative disp32 to absolute `target`, for an instruction starting at `base + len`
    /// whose remaining bytes after the disp are `tail`.
    fn riprel(&mut self, base: u64, target: u64, tail: usize) {
        let next = base + self.0.len() as u64 + 4 + tail as u64;
        self.d32((target as i64 - next as i64) as i32);
    }
}

/// Emits the entry stub at `region + STUB` and the exit stub right after it; writes a
/// `jmp exit` at `code_end`. Slots live in the page at `region + REGION`.
unsafe fn build_stubs(region: u64, code_end: u64) -> u64 {
    let base = region + STUB as u64;
    // Slots live in a read/write page after the (read/execute) code region.
    let slots = region + REGION as u64;
    let slot_host_rsp = slots;
    let slot_state = slots + 8;
    let slot_rax = slots + 0x10;
    let slot_target = slots + 0x18;
    let slot_mxcsr = slots + 0x20;
    let mut a = Asm(Vec::new());
    // entry(state: rdi) sysv64
    a.b(&[0x53, 0x55, 0x41, 0x54, 0x41, 0x55, 0x41, 0x56, 0x41, 0x57]);
    a.b(&[0x48, 0x89, 0x25]);
    a.riprel(base, slot_host_rsp, 0);
    a.b(&[0x48, 0x89, 0x3d]);
    a.riprel(base, slot_state, 0);
    a.b(&[0xff, 0xb7]);
    a.d32(128);
    a.b(&[0x9d]);
    for n in 0..16u8 {
        a.b(&[0xf3]);
        if n >= 8 {
            a.b(&[0x44]);
        }
        a.b(&[0x0f, 0x6f, 0x80 | ((n & 7) << 3) | 7]);
        a.d32(144 + 16 * n as i32);
    }
    a.b(&[0x0f, 0xae, 0x97]);
    a.d32(136);
    for n in 0..16u8 {
        if n == 7 {
            continue;
        }
        a.b(&[0x48 | if n >= 8 { 4 } else { 0 }, 0x8b, 0x80 | ((n & 7) << 3) | 7]);
        a.d32(8 * n as i32);
    }
    a.b(&[0x48, 0x8b, 0xbf]);
    a.d32(56);
    a.b(&[0xff, 0x25]);
    a.riprel(base, slot_target, 0);
    // exit stub
    let exit = base + a.0.len() as u64;
    a.b(&[0x48, 0x89, 0x05]);
    a.riprel(base, slot_rax, 0);
    a.b(&[0x48, 0x8b, 0x05]);
    a.riprel(base, slot_state, 0);
    for n in 1..16u8 {
        a.b(&[0x48 | if n >= 8 { 4 } else { 0 }, 0x89, 0x80 | ((n & 7) << 3)]);
        a.d32(8 * n as i32);
    }
    a.b(&[0x48, 0x8b, 0x0d]);
    a.riprel(base, slot_rax, 0);
    a.b(&[0x48, 0x89, 0x88]);
    a.d32(0);
    for n in 0..16u8 {
        a.b(&[0xf3]);
        if n >= 8 {
            a.b(&[0x44]);
        }
        a.b(&[0x0f, 0x7f, 0x80 | ((n & 7) << 3)]);
        a.d32(144 + 16 * n as i32);
    }
    a.b(&[0x0f, 0xae, 0x98]);
    a.d32(136);
    a.b(&[0x48, 0x8b, 0x25]);
    a.riprel(base, slot_host_rsp, 0);
    a.b(&[0x9c, 0x59, 0x48, 0x89, 0x88]);
    a.d32(128);
    a.b(&[0xfc]); // cld
    a.b(&[0x0f, 0xae, 0x15]); // ldmxcsr [rip+slot_mxcsr]
    a.riprel(base, slot_mxcsr, 0);
    a.b(&[0x41, 0x5f, 0x41, 0x5e, 0x41, 0x5d, 0x41, 0x5c, 0x5d, 0x5b, 0xc3]);
    assert!(a.0.len() < 0x800);
    unsafe {
        std::ptr::copy_nonoverlapping(a.0.as_ptr(), base as *mut u8, a.0.len());
        *(slot_target as *mut u64) = region;
        *(slot_mxcsr as *mut u32) = 0x1f80;
        // jmp rel32 exit at code_end
        let rel = (exit as i64 - (code_end as i64 + 5)) as i32;
        *(code_end as *mut u8) = 0xe9;
        (code_end as *mut u8).add(1).cast::<i32>().write_unaligned(rel);
    }
    base
}

#[cfg(target_os = "macos")]
unsafe fn fixed(addr: u64, len: usize) -> bool {
    // VM_FLAGS_FIXED: fails rather than replacing anything Rosetta has mapped there.
    let mut a = addr;
    unsafe { mach_vm_allocate(mach_task_self_, &mut a, len as u64, 0) == 0 && a == addr }
}

#[cfg(target_os = "linux")]
unsafe fn fixed(addr: u64, len: usize) -> bool {
    // MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE: fails rather than replacing anything
    const FLAGS: i32 = 0x02 | 0x20 | 0x10_0000;
    unsafe { mmap(addr as *mut u8, len, PROT_RW, FLAGS, -1, 0) as u64 == addr }
}

unsafe fn map(addr: u64, len: usize, prot: i32) {
    unsafe {
        if !fixed(addr, len) || mprotect(addr as *mut u8, len, prot) != 0 {
            eprintln!("oracle: mmap {addr:#x} prot {prot} failed: {}", std::io::Error::last_os_error());
            std::process::exit(2);
        }
    }
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct SigAction {
    handler: usize,
    mask: u32,
    flags: i32,
}
#[cfg(target_os = "macos")]
#[repr(C)]
struct StackT {
    sp: *mut u8,
    size: usize,
    flags: i32,
}
#[cfg(target_os = "macos")]
const SA_ONSTACK: i32 = 1;
/// glibc's struct sigaction (x86_64): handler, a 1024-bit mask, flags, restorer.
#[cfg(target_os = "linux")]
#[repr(C)]
struct SigAction {
    handler: usize,
    mask: [u64; 16],
    flags: i32,
    restorer: usize,
}
#[cfg(target_os = "linux")]
#[repr(C)]
struct StackT {
    sp: *mut u8,
    flags: i32,
    size: usize,
}
#[cfg(target_os = "linux")]
const SA_ONSTACK: i32 = 0x0800_0000;
/// SIGILL, SIGTRAP, SIGFPE, SIGBUS, SIGSEGV
#[cfg(target_os = "macos")]
const FAULTS: [i32; 5] = [4, 5, 8, 10, 11];
#[cfg(target_os = "linux")]
const FAULTS: [i32; 5] = [4, 5, 8, 7, 11];

/// A snippet faulted: report the signal as the case status and exit (the client restarts us).
extern "C" fn on_fault(sig: i32) {
    let b = (sig as u32).to_le_bytes();
    unsafe {
        write(1, b.as_ptr(), 4);
        _exit(0);
    }
}

fn main() {
    // Faults are handled on an alternate stack: the snippet's RSP points into the small
    // data region, too small for a signal frame.
    let alt: &'static mut [u8] = Box::leak(vec![0u8; 1 << 20].into_boxed_slice());
    let ss = StackT { sp: alt.as_mut_ptr(), size: alt.len(), flags: 0 };
    unsafe { sigaltstack(&ss, std::ptr::null_mut()) };
    for sig in FAULTS {
        #[cfg(target_os = "macos")]
        let act = SigAction { handler: on_fault as *const () as usize, mask: 0, flags: SA_ONSTACK };
        #[cfg(target_os = "linux")]
        let act = SigAction { handler: on_fault as *const () as usize, mask: [0; 16], flags: SA_ONSTACK, restorer: 0 };
        unsafe { sigaction(sig, &act, std::ptr::null_mut()) };
    }
    let stdin = std::io::stdin();
    let mut r = std::io::BufReader::new(stdin.lock());
    let stdout = std::io::stdout();
    let mut w = std::io::BufWriter::new(stdout.lock());
    loop {
        let Some(cmd) = u32r(&mut r) else { break };
        match cmd {
            1 | 2 => {
                let code_addr = u64r(&mut r).unwrap();
                let code_len = u32r(&mut r).unwrap() as usize;
                let code = bytes(&mut r, code_len).unwrap();
                let data_addr = u64r(&mut r).unwrap();
                let data_len = u32r(&mut r).unwrap() as usize;
                let data = bytes(&mut r, data_len).unwrap();
                let snap_b = bytes(&mut r, SNAP).unwrap();
                let reps = if cmd == 2 { u32r(&mut r).unwrap() } else { 1 };
                assert!(code_len + 5 <= STUB);
                let mut best = u64::MAX;
                let mut out = [0u8; SNAP];
                w.flush().unwrap();
                let mut dout = vec![0u8; data_len];
                unsafe {
                    // W^X: write the code and stubs, then make the region read/execute.
                    map(code_addr, REGION + 0x4000, PROT_RW);
                    std::ptr::copy_nonoverlapping(code.as_ptr(), code_addr as *mut u8, code_len);
                    let entry = build_stubs(code_addr, code_addr + code_len as u64);
                    if mprotect(code_addr as *mut u8, REGION, PROT_RX) != 0 {
                        eprintln!("oracle: mprotect failed: {}", std::io::Error::last_os_error());
                        std::process::exit(2);
                    }
                    let f: extern "sysv64" fn(*mut Snap) = std::mem::transmute(entry as usize);
                    if data_len > 0 {
                        map(data_addr, data_len, PROT_RW);
                    }
                    for _ in 0..reps {
                        std::ptr::copy_nonoverlapping(data.as_ptr(), data_addr as *mut u8, data_len);
                        let mut s: Snap = std::ptr::read_unaligned(snap_b.as_ptr().cast());
                        let t = Instant::now();
                        f(&mut s);
                        best = best.min(t.elapsed().as_nanos() as u64);
                        std::ptr::copy_nonoverlapping((&s as *const Snap).cast::<u8>(), out.as_mut_ptr(), SNAP);
                    }
                    std::ptr::copy_nonoverlapping(data_addr as *const u8, dout.as_mut_ptr(), data_len);
                    munmap(code_addr as *mut u8, REGION + 0x4000);
                    if data_len > 0 {
                        munmap(data_addr as *mut u8, data_len);
                    }
                }
                w.write_all(&0u32.to_le_bytes()).unwrap();
                w.write_all(&out).unwrap();
                w.write_all(&dout).unwrap();
                if cmd == 2 {
                    w.write_all(&best.to_le_bytes()).unwrap();
                }
            }
            3 => {
                let id = u32r(&mut r).unwrap();
                let raw: Vec<u64> = (0..4).map(|_| u64r(&mut r).unwrap()).collect();
                let buf_len = u32r(&mut r).unwrap() as usize;
                let reps = u32r(&mut r).unwrap();
                // Arguments with bit 63 set are offsets into a zeroed, 64-byte aligned buffer.
                let mut buf = vec![0u64; buf_len / 8 + 8];
                let base = (buf.as_mut_ptr() as u64 + 63) & !63;
                let a: Vec<u64> = raw.iter().map(|&x| if x >> 63 != 0 { base + (x & !(1 << 63)) } else { x }).collect();
                let mut best = u64::MAX;
                let mut res = 0;
                for _ in 0..reps {
                    let t = Instant::now();
                    res = unsafe {
                        match id {
                            0 => mvk_intloop(a[0]),
                            1 => mvk_copy(a[0], a[1], a[2]),
                            2 => mvk_sse(a[0], a[1], a[2], a[3]),
                            3 => mvk_fib(a[0]),
                            _ => mvk_sieve(a[0], a[1]),
                        }
                    };
                    best = best.min(t.elapsed().as_nanos() as u64);
                }
                w.write_all(&res.to_le_bytes()).unwrap();
                w.write_all(&best.to_le_bytes()).unwrap();
            }
            _ => break,
        }
        w.flush().unwrap();
    }
}
