//! Behavioral tests for i386 T0 short-count and SList intrinsics (`native.rs` / `translate.rs`):
//! `CrtCount0`, `Memchr0`, `Memcmp`, `Memchr`, `Wcslen`, `WcscmpSign`, `WcscmpDiff`, `Wcsnicmp`,
//! medium `Memset` (`65..=256`), and `SListFlushEmpty`.
//!
//! Uses direct decoy callees in the i386 window (`testkit::window32`), checking exact results,
//! zero-size and invalid/wrapping pointer declines, guard-page-adjacent reads, sign vs diff,
//! ASCII-only folding and non-ASCII/long fallbacks, memset canaries, empty/nonempty SLists,
//! post-call ESP, and preserved arithmetic flags.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use vmmate_x86::jit::native::{Intrinsic, NativeBind, WINDOW_PRE};
use vmmate_x86::jit::{Config, fault};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode};

/// Sentinel returned by every decoy x86 body when T0 declines (falls through).
const DECOY: u32 = 0x1357_2468;

/// Arithmetic EFLAGS mask (CF | PF | AF | ZF | SF | OF).
const ARITH_FLAGS: u64 = 0x8d5;

/// Flag-setting `(esi, edi, expected_arith_flags)` inputs for `add %esi, %edi`:
/// - `0x7fff_ffff + 1 = 0x8000_0000`: OF=1, SF=1, AF=1, PF=1, ZF=0, CF=0 -> 0x894
/// - `0xffff_ffff + 1 = 0x0000_0000`: OF=0, SF=0, ZF=1, AF=1, PF=1, CF=1 -> 0x55
const FLAG_CASES: [(u32, u32, u64); 2] = [(0x7fff_ffff, 1, 0x894), (0xffff_ffff, 1, 0x55)];

/// Direct cdecl 3-arg call site: args in `ebx`, `ecx`, `edx`; lazy flags produced right before
/// `call Lf` by `add %esi, %edi`; captures post-call `esp` in `ebp` and `eflags` in `edi`.
const SRC_CDECL3: &str = ".code32\n_p:\npush %edx\npush %ecx\npush %ebx\nadd %esi,%edi\n\
    call Lf\nmov %esp,%ebp\npushf\npop %edi\nlea 12(%esp),%esp\njmp 7f\n\
    .p2align 6\nnop\nnop\nnop\nnop\nnop\nLf: mov $0x13572468,%eax\nret\n\
    nop\nnop\nnop\nnop\nnop\nnop\n7: nop\n_e:\n";

/// Direct stdcall 1-arg call site (pops 4 bytes): arg0 in `ebx`; lazy flags produced right
/// before `call Lf` by `add %esi, %edi`; captures post-call `esp` in `ebp` and `eflags` in `edi`.
const SRC_STDCALL1: &str = ".code32\n_p:\npush %ebx\nadd %esi,%edi\ncall Lf\n\
    mov %esp,%ebp\npushf\npop %edi\njmp 7f\n\
    .p2align 6\nnop\nnop\nnop\nnop\nnop\nLf: mov $0x13572468,%eax\nret $4\n\
    nop\nnop\nnop\nnop\nnop\nnop\n7: nop\n_e:\n";

struct Harness {
    emu: Emulator,
    code_base: u64,
    end: u64,
    stack_top: u64,
    stdcall1: bool,
}

impl Harness {
    fn new(intrinsic: Intrinsic, stdcall1: bool) -> Self {
        let (src, pat): (&str, &[u8]) = if stdcall1 {
            (
                SRC_STDCALL1,
                &[0xb8, 0x68, 0x24, 0x57, 0x13, 0xc2, 0x04, 0x00],
            )
        } else {
            (SRC_CDECL3, &[0xb8, 0x68, 0x24, 0x57, 0x13, 0xc3])
        };
        let code = testkit::assemble(src).expect("assemble").func("p").to_vec();
        let w = testkit::window32();
        // SAFETY: the i386 window is mapped read/write for the life of the process; `lock`
        // callers are its only users.
        let mem = unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, 0x1000) };
        mem.fill(0xcc);
        mem[..code.len()].copy_from_slice(&code);
        let f = code.windows(pat.len()).position(|b| b == pat).expect("Lf") as u64;
        let lo = (f - WINDOW_PRE) as usize;
        let head = u128::from_le_bytes(mem[lo..lo + 16].try_into().unwrap());
        let cfg = Config {
            bits32: true,
            ..Config::default()
        };
        let mut emu = Emulator::with_config(Mode::Jit, cfg);
        let end = w.code + code.len() as u64;
        emu.add_exit(end);
        let nb = NativeBind {
            f: None,
            ctx: 0,
            intrinsic,
            leaf: false,
            head,
            keep: u128::MAX,
            aux: 0,
            thunk: 0,
            thunk_expect: 0,
            stable_id: 0,
        };
        assert!(emu.bind_native(w.code + f, nb));
        Self {
            emu,
            code_base: w.code,
            end,
            stack_top: w.data + 0x8000,
            stdcall1,
        }
    }

    /// Run one call, asserting exact post-call ESP, preserved arithmetic flags, and untouched
    /// callee-saved registers (`ebx`, `esi`). Returns EAX.
    fn call_flags(&mut self, a0: u32, a1: u32, a2: u32, flag_case: usize) -> u32 {
        let (esi, edi, want_flags) = FLAG_CASES[flag_case];
        let mut cpu = CpuState::new();
        cpu.bits32 = 1;
        cpu.rip = self.code_base;
        cpu.gpr[4] = self.stack_top;
        cpu.mxcsr = 0x1f80;
        cpu.gpr[3] = a0 as u64;
        cpu.gpr[1] = a1 as u64;
        cpu.gpr[2] = a2 as u64;
        cpu.gpr[6] = esi as u64;
        cpu.gpr[7] = edi as u64;
        // SAFETY: the code, stack, and test buffers live in the i386 window.
        let exit = unsafe { self.emu.run(&mut cpu) };
        assert_eq!(exit, Exit::Boundary(self.end));
        let want_esp = if self.stdcall1 {
            self.stack_top
        } else {
            self.stack_top - 12
        };
        assert_eq!(
            cpu.gpr[5] & 0xffff_ffff,
            want_esp & 0xffff_ffff,
            "post-call ESP mismatch"
        );
        assert_eq!(
            cpu.gpr[4] & 0xffff_ffff,
            self.stack_top & 0xffff_ffff,
            "final ESP mismatch"
        );
        assert_eq!(
            cpu.gpr[7] & ARITH_FLAGS,
            want_flags,
            "post-call EFLAGS mismatch"
        );
        assert_eq!(cpu.gpr[3] & 0xffff_ffff, a0 as u64, "EBX clobbered");
        assert_eq!(cpu.gpr[6] & 0xffff_ffff, esi as u64, "ESI clobbered");
        (cpu.gpr[0] & 0xffff_ffff) as u32
    }

    fn call(&mut self, a0: u32, a1: u32, a2: u32) -> u32 {
        let r0 = self.call_flags(a0, a1, a2, 0);
        let r1 = self.call_flags(a0, a1, a2, 1);
        assert_eq!(r0, r1, "result differed across flag states");
        r0
    }
}

/// Temporarily marks one host page inside `window32().data` as `PROT_NONE`, restoring
/// `PROT_READ | PROT_WRITE` on drop.
struct GuardPage {
    addr: u64,
    len: usize,
}

impl GuardPage {
    fn new(addr: u64) -> Self {
        // SAFETY: plain libc query for host page size.
        let len = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        assert!(len >= 0x1000 && addr.is_multiple_of(len as u64));
        // SAFETY: `addr..addr+len` lies inside `window32().data` under `testkit::lock()`,
        // and `Drop` restores read/write permissions.
        let rc = unsafe { libc::mprotect(addr as *mut libc::c_void, len, libc::PROT_NONE) };
        assert_eq!(rc, 0, "mprotect PROT_NONE failed");
        Self { addr, len }
    }
}

impl Drop for GuardPage {
    fn drop(&mut self) {
        // SAFETY: restoring the mapping's original read/write protection.
        let rc = unsafe {
            libc::mprotect(
                self.addr as *mut libc::c_void,
                self.len,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        };
        assert_eq!(rc, 0, "mprotect restore failed");
    }
}

fn write_bytes(addr: u64, bytes: &[u8]) {
    // SAFETY: caller passes a writable range inside `window32().data` under `testkit::lock()`.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), addr as *mut u8, bytes.len());
    }
}

fn read_bytes(addr: u64, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    // SAFETY: caller passes a readable range inside `window32().data` under `testkit::lock()`.
    unsafe {
        std::ptr::copy_nonoverlapping(addr as *const u8, out.as_mut_ptr(), len);
    }
    out
}

fn write_u16s(addr: u64, units: &[u16]) {
    for (i, &u) in units.iter().enumerate() {
        write_bytes(addr + (i * 2) as u64, &u.to_le_bytes());
    }
}

fn write_u64(addr: u64, val: u64) {
    write_bytes(addr, &val.to_le_bytes());
}

fn read_u64(addr: u64) -> u64 {
    let b = read_bytes(addr, 8);
    u64::from_le_bytes(b.try_into().unwrap())
}

#[test]
fn crt_count0_and_memchr0_zero_and_fallback() {
    if testkit::skip_i386() {
        return;
    }
    let _g = testkit::lock();
    for intr in [Intrinsic::CrtCount0, Intrinsic::Memchr0] {
        let mut h = Harness::new(intr, false);
        // count == 0 returns 0 with NULL/invalid pointers (no memory access)
        assert_eq!(h.call(0, 0, 0), 0);
        assert_eq!(h.call(0x123, 0xffff_ffff, 0), 0);
        // nonzero count declines to the decoy body
        assert_eq!(h.call(0, 0, 1), DECOY);
        assert_eq!(h.call(0x10000, 0x10000, 8), DECOY);
    }
}

#[test]
fn memcmp_short_guard_and_declines() {
    if testkit::skip_i386() {
        return;
    }
    let _g = testkit::lock();
    let w = testkit::window32();
    let guard_a = w.data + 0x40000;
    let guard_b = w.data + 0x80000;
    let _ga = GuardPage::new(guard_a);
    let _gb = GuardPage::new(guard_b);
    let mut h = Harness::new(Intrinsic::Memcmp, false);

    // n == 0 never touches pointers
    assert_eq!(h.call(0, 0, 0), 0);
    assert_eq!(h.call(guard_a as u32, guard_b as u32, 0), 0);

    // declines: > 16, < 64K, 32-bit wrap
    let ok = (w.data + 0x10000) as u32;
    assert_eq!(h.call(ok, ok, 17), DECOY);
    assert_eq!(h.call(0, ok, 4), DECOY);
    assert_eq!(h.call(ok, 0xfff0, 4), DECOY);
    assert_eq!(h.call(0xffff_fff8, ok, 8), DECOY);
    assert_eq!(h.call(ok, 0xffff_fff8, 8), DECOY);

    // guard-page-adjacent exact byte-ordered unsigned sign across n = 1..=16
    for n in 1..=16usize {
        let a = guard_a - n as u64;
        let b = guard_b - n as u64;
        let base: Vec<u8> = (0..n).map(|i| 0x40 + i as u8).collect();
        write_bytes(a, &base);
        write_bytes(b, &base);
        assert_eq!(h.call(a as u32, b as u32, n as u32), 0, "eq n={n}");

        for pos in 0..n {
            // high-bit unsigned comparison: 0x80 > 0x7f, and later bytes reversed to catch
            // little-endian word-order bugs
            let mut x = base.clone();
            let mut y = base.clone();
            x[pos] = 0x80;
            y[pos] = 0x7f;
            if pos + 1 < n {
                x[pos + 1] = 0x00;
                y[pos + 1] = 0xff;
            }
            write_bytes(a, &x);
            write_bytes(b, &y);
            assert_eq!(
                h.call(a as u32, b as u32, n as u32),
                1,
                "gt n={n} pos={pos}"
            );
            assert_eq!(
                h.call(b as u32, a as u32, n as u32),
                u32::MAX,
                "lt n={n} pos={pos}"
            );
        }
    }

    // early mismatch before a guard page (range straddles 4 KiB into PROT_NONE): must stop
    // in byte order without faulting on the guard page
    for &n in &[4u32, 8, 16] {
        // pointers at guard - 1: byte 0 differs
        let a1 = guard_a - 1;
        let b1 = guard_b - 1;
        let ok_buf = w.data + 0x10000;
        write_bytes(a1, &[0x80]);
        write_bytes(b1, &[0x7f]);
        write_bytes(ok_buf, &[0x7f; 16]);
        assert_eq!(h.call(a1 as u32, ok_buf as u32, n), 1, "guard-1 a gt n={n}");
        assert_eq!(
            h.call(ok_buf as u32, a1 as u32, n),
            u32::MAX,
            "guard-1 a lt n={n}"
        );
        assert_eq!(h.call(a1 as u32, b1 as u32, n), 1, "guard-1 both gt n={n}");
        assert_eq!(
            h.call(b1 as u32, a1 as u32, n),
            u32::MAX,
            "guard-1 both lt n={n}"
        );

        // equal prefix before guard, mismatch at guard - 1 (last accessible byte)
        for &avail in &[2usize, 3, 4, 7] {
            if avail >= n as usize {
                continue;
            }
            let ap = guard_a - avail as u64;
            let bp = guard_b - avail as u64;
            let mut xa = vec![0x31u8; avail];
            let mut xb = vec![0x31u8; avail];
            xa[avail - 1] = 0x90;
            xb[avail - 1] = 0x10;
            write_bytes(ap, &xa);
            write_bytes(bp, &xb);
            assert_eq!(
                h.call(ap as u32, bp as u32, n),
                1,
                "guard-{avail} mismatch gt n={n}"
            );
            assert_eq!(
                h.call(bp as u32, ap as u32, n),
                u32::MAX,
                "guard-{avail} mismatch lt n={n}"
            );
        }

        // straddling a writable 4 KiB boundary: exact equality (with differing byte at offset n
        // to ensure no reads past n) and mismatches both before and after the boundary
        let straddle_a = w.data + 0x21000 - (n as u64 / 2);
        let straddle_b = w.data + 0x23000 - (n as u64 / 2);
        let eq: Vec<u8> = (0..n as usize).map(|i| 0x20 + i as u8).collect();
        write_bytes(straddle_a, &eq);
        write_bytes(straddle_b, &eq);
        write_bytes(straddle_a + n as u64, &[0xaa]);
        write_bytes(straddle_b + n as u64, &[0x55]);
        assert_eq!(
            h.call(straddle_a as u32, straddle_b as u32, n),
            0,
            "4k straddle eq n={n}"
        );
        for pos in [0usize, (n as usize / 2) - 1, n as usize / 2, n as usize - 1] {
            let mut xa = eq.clone();
            let mut xb = eq.clone();
            xa[pos] = 0xfe;
            xb[pos] = 0x02;
            write_bytes(straddle_a, &xa);
            write_bytes(straddle_b, &xb);
            assert_eq!(
                h.call(straddle_a as u32, straddle_b as u32, n),
                1,
                "4k straddle gt n={n} pos={pos}"
            );
            assert_eq!(
                h.call(straddle_b as u32, straddle_a as u32, n),
                u32::MAX,
                "4k straddle lt n={n} pos={pos}"
            );
        }
    }
}

#[test]
fn memchr_short_guard_and_declines() {
    if testkit::skip_i386() {
        return;
    }
    let _g = testkit::lock();
    let w = testkit::window32();
    let guard = w.data + 0x40000;
    let _gpage = GuardPage::new(guard);
    let mut h = Harness::new(Intrinsic::Memchr, false);

    // n == 0 never reads pointer
    assert_eq!(h.call(0, 0x41, 0), 0);
    assert_eq!(h.call(guard as u32, 0x41, 0), 0);

    // declines: > 8, < 64K, 32-bit wrap
    let ok = (w.data + 0x10000) as u32;
    assert_eq!(h.call(ok, 0x41, 9), DECOY);
    assert_eq!(h.call(0, 0x41, 1), DECOY);
    assert_eq!(h.call(0xfffc, 0x41, 4), DECOY);
    assert_eq!(h.call(0xffff_fffc, 0x41, 4), DECOY);

    // guard-page-adjacent scans for n = 1..=8
    for n in 1..=8usize {
        let s = guard - n as u64;
        let mut buf = vec![0x20u8; n];
        write_bytes(s, &buf);
        assert_eq!(h.call(s as u32, 0x55, n as u32), 0, "miss n={n}");
        for pos in 0..n {
            buf.fill(0x20);
            buf[pos] = 0x55;
            if pos + 1 < n {
                buf[pos + 1] = 0x55;
            }
            write_bytes(s, &buf);
            // upper bits of c are ignored (masked to u8)
            assert_eq!(
                h.call(s as u32, 0xabcd_0055, n as u32),
                (s + pos as u64) as u32,
                "hit n={n} pos={pos}"
            );
        }
    }

    // early exit before guard page: byte 0 matches at guard - 1 with n = 8 (must not touch guard)
    write_bytes(guard - 1, &[0x7a]);
    assert_eq!(h.call((guard - 1) as u32, 0x7a, 8), (guard - 1) as u32);
}

#[test]
fn wcslen_short_guard_and_declines() {
    if testkit::skip_i386() {
        return;
    }
    let _g = testkit::lock();
    let w = testkit::window32();
    let guard = w.data + 0x40000;
    let _gpage = GuardPage::new(guard);
    let mut h = Harness::new(Intrinsic::Wcslen, false);

    // declines: < 64K, near-4GiB wrap
    assert_eq!(h.call(0, 0, 0), DECOY);
    assert_eq!(h.call(0xfffe, 0, 0), DECOY);
    assert_eq!(h.call(0xffff_ffc0, 0, 0), DECOY);

    // lengths 0..=31 right against the guard page (NUL at guard - 2)
    for len in [0usize, 1, 2, 7, 8, 9, 15, 16, 24, 31] {
        let s = guard - ((len + 1) * 2) as u64;
        let mut units = vec![0x0041u16; len];
        units.push(0);
        write_u16s(s, &units);
        assert_eq!(h.call(s as u32, 0, 0), len as u32, "wcslen len={len}");
    }

    // unaligned (odd) guest pointer
    let odd = w.data + 0x10001;
    write_u16s(odd, &[b'a' as u16, b'b' as u16, b'c' as u16, 0]);
    assert_eq!(h.call(odd as u32, 0, 0), 3);

    // length 32 (32 non-NUL units) declines to T1/decoy
    let long = w.data + 0x10200;
    let mut units = vec![0x0042u16; 32];
    units.push(0);
    write_u16s(long, &units);
    assert_eq!(h.call(long as u32, 0, 0), DECOY);
}

#[test]
fn wcscmp_sign_vs_diff_guard_and_declines() {
    if testkit::skip_i386() {
        return;
    }
    let _g = testkit::lock();
    let w = testkit::window32();
    let guard_a = w.data + 0x40000;
    let guard_b = w.data + 0x80000;
    let _ga = GuardPage::new(guard_a);
    let _gb = GuardPage::new(guard_b);

    let mut h_sign = Harness::new(Intrinsic::WcscmpSign, false);
    let mut h_diff = Harness::new(Intrinsic::WcscmpDiff, false);

    // declines: < 64K, near-4GiB wrap
    let ok = (w.data + 0x10000) as u32;
    for h in [&mut h_sign, &mut h_diff] {
        assert_eq!(h.call(0, ok, 0), DECOY);
        assert_eq!(h.call(ok, 0xffe0, 0), DECOY);
        assert_eq!(h.call(0xffff_ffc0, ok, 0), DECOY);
        assert_eq!(h.call(ok, 0xffff_ffc0, 0), DECOY);
    }

    // equal strings right before guard page (no overread past NUL)
    for len in [0usize, 1, 7, 8, 16, 31] {
        let a = guard_a - ((len + 1) * 2) as u64;
        let b = guard_b - ((len + 1) * 2) as u64;
        let mut units: Vec<u16> = (0..len).map(|i| 0x0030 + i as u16).collect();
        units.push(0);
        write_u16s(a, &units);
        write_u16s(b, &units);
        assert_eq!(h_sign.call(a as u32, b as u32, 0), 0);
        assert_eq!(h_diff.call(a as u32, b as u32, 0), 0);
    }

    // mismatch right before guard page (NO NUL before guard: proves no overread past mismatch)
    for prefix in [0usize, 3, 8, 15, 31] {
        let a = guard_a - ((prefix + 1) * 2) as u64;
        let b = guard_b - ((prefix + 1) * 2) as u64;
        let mut ua = vec![b'X' as u16; prefix];
        let mut ub = vec![b'X' as u16; prefix];
        ua.push(0x0054); // 'T'
        ub.push(0x0074); // 't'
        write_u16s(a, &ua);
        write_u16s(b, &ub);
        assert_eq!(h_sign.call(a as u32, b as u32, 0), u32::MAX);
        assert_eq!(h_sign.call(b as u32, a as u32, 0), 1);
        assert_eq!(h_diff.call(a as u32, b as u32, 0), (-32i32) as u32);
        assert_eq!(h_diff.call(b as u32, a as u32, 0), 32);
    }

    // high UTF-16 code units (unsigned 16-bit comparison: 0xffff > 0x0001)
    let a = w.data + 0x10400;
    let b = w.data + 0x10500;
    write_u16s(a, &[0xffff, 0]);
    write_u16s(b, &[0x0001, 0]);
    assert_eq!(h_sign.call(a as u32, b as u32, 0), 1);
    assert_eq!(h_sign.call(b as u32, a as u32, 0), u32::MAX);
    assert_eq!(h_diff.call(a as u32, b as u32, 0), 0xfffe);
    assert_eq!(h_diff.call(b as u32, a as u32, 0), (-0xfffe_i32) as u32);

    // 32 equal non-NUL units decline to T1/decoy
    let mut long = vec![b'k' as u16; 32];
    long.push(0);
    write_u16s(a, &long);
    write_u16s(b, &long);
    assert_eq!(h_sign.call(a as u32, b as u32, 0), DECOY);
    assert_eq!(h_diff.call(a as u32, b as u32, 0), DECOY);
}

#[test]
fn wcsnicmp_ascii_guard_and_fallbacks() {
    if testkit::skip_i386() {
        return;
    }
    let _g = testkit::lock();
    let w = testkit::window32();
    let guard_a = w.data + 0x40000;
    let guard_b = w.data + 0x80000;
    let _ga = GuardPage::new(guard_a);
    let _gb = GuardPage::new(guard_b);
    let mut h = Harness::new(Intrinsic::Wcsnicmp, false);

    // n == 0 never touches pointers
    assert_eq!(h.call(0, 0, 0), 0);
    assert_eq!(h.call(guard_a as u32, guard_b as u32, 0), 0);

    // declines: < 64K, near-4GiB wrap
    let ok = (w.data + 0x10000) as u32;
    assert_eq!(h.call(0, ok, 4), DECOY);
    assert_eq!(h.call(ok, 0xfff0, 4), DECOY);
    assert_eq!(h.call(0xffff_ffc0, ok, 4), DECOY);
    assert_eq!(h.call(ok, 0xffff_ffc0, 4), DECOY);

    // ASCII case folding (only A-Z -> a-z) right against guard pages
    let u16s = |s: &str| -> Vec<u16> { s.encode_utf16().collect() };
    let t1 = u16s("TreeView");
    let t2 = u16s("treeview");
    let a8 = guard_a - 16;
    let b8 = guard_b - 16;
    write_u16s(a8, &t1);
    write_u16s(b8, &t2);
    assert_eq!(h.call(a8 as u32, b8 as u32, 8), 0);

    // boundary chars around A-Z must NOT fold ('@' vs '`', '[' vs '{', 'A' vs '_', 'Z' vs '[')
    let p = w.data + 0x10600;
    let q = w.data + 0x10700;
    for (x, y, want) in [
        (b'@' as u16, b'`' as u16, (b'@' as i32 - b'`' as i32) as u32),
        (b'[' as u16, b'{' as u16, (b'[' as i32 - b'{' as i32) as u32),
        (b'A' as u16, b'_' as u16, (b'a' as i32 - b'_' as i32) as u32),
        (b'Z' as u16, b'[' as u16, (b'z' as i32 - b'[' as i32) as u32),
        (b'A' as u16, b'a' as u16, 0),
        (b'Z' as u16, b'z' as u16, 0),
    ] {
        write_u16s(p, &[x, 0]);
        write_u16s(q, &[y, 0]);
        assert_eq!(h.call(p as u32, q as u32, 1), want);
    }

    // NUL stops before guard page even with large count n = 100
    let mut nul_a = u16s("AbCd");
    nul_a.push(0);
    let mut nul_b = u16s("aBcD");
    nul_b.push(0);
    let ga_nul = guard_a - (nul_a.len() * 2) as u64;
    let gb_nul = guard_b - (nul_b.len() * 2) as u64;
    write_u16s(ga_nul, &nul_a);
    write_u16s(gb_nul, &nul_b);
    assert_eq!(h.call(ga_nul as u32, gb_nul as u32, 100), 0);

    // mismatch stops before guard page (no NUL)
    let ma = guard_a - 6;
    let mb = guard_b - 6;
    write_u16s(ma, &u16s("abZ"));
    write_u16s(mb, &u16s("ABc"));
    assert_eq!(
        h.call(ma as u32, mb as u32, 32),
        (b'z' as i32 - b'c' as i32) as u32
    );

    // exact 32-unit ASCII match succeeds in T0; 33-unit match falls back to decoy
    let eq32 = vec![b'A' as u16; 32];
    let eq32_lo = vec![b'a' as u16; 32];
    let g32a = guard_a - 64;
    let g32b = guard_b - 64;
    write_u16s(g32a, &eq32);
    write_u16s(g32b, &eq32_lo);
    assert_eq!(h.call(g32a as u32, g32b as u32, 32), 0);

    let eq33 = vec![b'A' as u16; 33];
    let eq33_lo = vec![b'a' as u16; 33];
    write_u16s(p, &eq33);
    write_u16s(q, &eq33_lo);
    assert_eq!(h.call(p as u32, q as u32, 33), DECOY);

    // non-ASCII (>= 0x80) declines to decoy (both differing and equal non-ASCII)
    write_u16s(p, &[b'T' as u16, 0x00e4, 0]);
    write_u16s(q, &[b't' as u16, 0x00c4, 0]);
    assert_eq!(h.call(p as u32, q as u32, 4), DECOY);
    write_u16s(p, &[0x0080, 0]);
    write_u16s(q, &[0x0080, 0]);
    assert_eq!(h.call(p as u32, q as u32, 1), DECOY);
}

#[test]
fn memset_short_medium_canaries_and_guards() {
    if testkit::skip_i386() {
        return;
    }
    let _g = testkit::lock();
    let w = testkit::window32();
    let guard = w.data + 0x40000;
    let _gpage = GuardPage::new(guard);
    let mut h = Harness::new(Intrinsic::Memset, false);

    // n == 0 returns d without touching memory
    assert_eq!(h.call(0, 0xaa, 0), 0);
    assert_eq!(h.call(guard as u32, 0xaa, 0), guard as u32);

    // short (<= 64) and medium (65..=256) with before/after canaries on both aligned & unaligned d
    let page = w.data + 0x20000; // 4 KiB aligned writable page
    for &align_off in &[0u64, 1, 7, 15] {
        for &n in &[
            0usize, 1, 2, 3, 4, 7, 8, 15, 16, 17, 31, 32, 33, 63, 64, 65, 66, 95, 96, 97, 127, 128,
            129, 192, 255, 256,
        ] {
            let base = page + 0x100 + align_off;
            let pre_canary = 0x5au8;
            let post_canary = 0xa5u8;
            let fill_val = 0x1234_003cu32;
            write_bytes(base - 16, &[pre_canary; 16]);
            write_bytes(base, &vec![0xeeu8; n]);
            write_bytes(base + n as u64, &[post_canary; 16]);

            assert_eq!(
                h.call(base as u32, fill_val, n as u32),
                base as u32,
                "memset ret align={align_off} n={n}"
            );
            assert_eq!(
                read_bytes(base - 16, 16),
                vec![pre_canary; 16],
                "pre-canary clobbered align={align_off} n={n}"
            );
            assert_eq!(
                read_bytes(base, n),
                vec![0x3cu8; n],
                "body mismatch align={align_off} n={n}"
            );
            assert_eq!(
                read_bytes(base + n as u64, 16),
                vec![post_canary; 16],
                "post-canary clobbered align={align_off} n={n}"
            );
        }
    }

    // medium n = 256 ending exactly on a 4 KiB boundary (right before guard page) succeeds in T0
    let exact_end = guard - 256;
    write_bytes(exact_end - 16, &[0x77; 16]);
    write_bytes(exact_end, &[0x00; 256]);
    assert_eq!(h.call(exact_end as u32, 0x99, 256), exact_end as u32);
    assert_eq!(read_bytes(exact_end - 16, 16), vec![0x77; 16]);
    assert_eq!(read_bytes(exact_end, 256), vec![0x99; 256]);

    // medium crossing a 4 KiB page boundary declines cleanly with zero bytes modified
    let cross_wr = page + 0x1000 - 64; // writable on both sides of 4 KiB boundary
    write_bytes(cross_wr, &[0x42; 128]);
    assert_eq!(h.call(cross_wr as u32, 0x11, 128), DECOY);
    assert_eq!(
        read_bytes(cross_wr, 128),
        vec![0x42; 128],
        "page-crossing memset modified memory before decline"
    );

    // medium crossing into guard page declines cleanly without faulting or partial writes
    let cross_guard = guard - 64;
    write_bytes(cross_guard, &[0x33; 64]);
    assert_eq!(h.call(cross_guard as u32, 0x22, 128), DECOY);
    assert_eq!(read_bytes(cross_guard, 64), vec![0x33; 64]);

    // > 256, < 64K, and 32-bit wrap decline to decoy
    assert_eq!(h.call((page + 0x100) as u32, 0x11, 257), DECOY);
    assert_eq!(h.call(0, 0x11, 128), DECOY);
    assert_eq!(h.call(0xfe00, 0x11, 128), DECOY);
    assert_eq!(h.call(0xffff_ff80, 0x11, 128), DECOY);
    assert_eq!(h.call(0xffff_ff00, 0x11, 256), DECOY);
}

#[test]
fn slist_flush_empty_and_declines() {
    if testkit::skip_i386() {
        return;
    }
    let _g = testkit::lock();
    let w = testkit::window32();
    let mut h = Harness::new(Intrinsic::SListFlushEmpty, true);

    let hdr = w.data + 0x10000; // 8-byte aligned, >= 64K
    // empty list (low32 == 0, hi32 == 0): returns 0, pops 4, header untouched
    write_u64(hdr, 0);
    assert_eq!(h.call(hdr as u32, 0, 0), 0);
    assert_eq!(read_u64(hdr), 0);

    // empty list with nonzero Sequence/Depth in high 32 bits: still empty -> returns 0, untouched
    let hi_only = 0x1234_5678_0000_0000u64;
    write_u64(hdr, hi_only);
    assert_eq!(h.call(hdr as u32, 0, 0), 0);
    assert_eq!(read_u64(hdr), hi_only);

    // non-empty list (low32 != 0): declines to decoy, header untouched
    let nonempty = 0x0003_0001_2000_1234u64;
    write_u64(hdr, nonempty);
    assert_eq!(h.call(hdr as u32, 0, 0), DECOY);
    assert_eq!(read_u64(hdr), nonempty);

    // invalid headers: NULL, < 64K, misaligned (+1, +2, +4) all decline to decoy
    assert_eq!(h.call(0, 0, 0), DECOY);
    assert_eq!(h.call(0xfff8, 0, 0), DECOY);
    assert_eq!(h.call((hdr + 1) as u32, 0, 0), DECOY);
    assert_eq!(h.call((hdr + 2) as u32, 0, 0), DECOY);
    assert_eq!(h.call((hdr + 4) as u32, 0, 0), DECOY);
}

/// Under `fault_flags` + `nzcv_carrier`, a fault inside T0 native code at a bound
/// entry whose x86 body begins with a full flag writer (`xor %eax, %eax`) must report `rip` at
/// the bound entry with the caller's entry flags (`xor %edx, %edx` -> `ZF | PF = 0x44`), through
/// indirect `jmp *%eax` (table hit), direct `jmp rel32` to the entry, and a conditional branch
/// (`jecxz`) to `jmp rel32 (entry - 1)` whose caller-block exit asks the look-ahead for the flags
/// live at `entry - 1` (falling through a pre-entry NOP into the bound entry), and match the flags
/// seen at the first instruction of the unbound x86 body.
#[test]
fn native_entry_fault_preserves_entry_flags_over_flag_killing_body() {
    if testkit::skip_i386() {
        return;
    }
    let _g = testkit::lock();
    fault::install_guest_faults();
    let w = testkit::window32();
    let guard = w.data + 0x40000;
    let _gpage = GuardPage::new(guard);

    const ENTRY_OFF: usize = 0x100;
    const RET_OFF: usize = 0x200;
    let caller = w.code;
    let entry = w.code + ENTRY_OFF as u64;
    let ret_exit = w.code + RET_OFF as u64;
    let esp0 = w.data + 0x8000;
    let valid_str = w.data + 0x10000;

    // Expected arithmetic flags after `xor %edx, %edx` in this emulator: ZF (0x40) | PF (0x04),
    // with CF = AF = SF = OF = 0.
    const XOR_ZERO_FLAGS: u64 = 0x44;

    #[derive(Clone, Copy, Debug)]
    enum EntryForm {
        Indirect,
        Direct,
        FallThrough,
    }

    for intrinsic in [Intrinsic::Wcslen, Intrinsic::Strlen] {
        for form in [
            EntryForm::Indirect,
            EntryForm::Direct,
            EntryForm::FallThrough,
        ] {
            let label = format!("{intrinsic:?} form={form:?}");
            let nb = {
                // SAFETY: `w.code` is mapped RW under `testkit::lock()` and no emulator runs yet.
                let mem = unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, 0x1000) };
                mem.fill(0xcc);
                // Caller: `xor %edx, %edx` then `jmp *%eax`, `jmp rel32 entry`, or `jecxz` to
                // `jmp rel32 (entry - 1)` so the caller block's exit asks the look-ahead for the
                // flags live at `entry - 1` (pre-entry NOP falling through into `entry`).
                match form {
                    EntryForm::Indirect => {
                        mem[..4].copy_from_slice(&[0x31, 0xd2, 0xff, 0xe0]);
                    }
                    EntryForm::Direct => {
                        let rel = ((ENTRY_OFF as i32) - 7).to_le_bytes();
                        mem[..7]
                            .copy_from_slice(&[0x31, 0xd2, 0xe9, rel[0], rel[1], rel[2], rel[3]]);
                    }
                    EntryForm::FallThrough => {
                        let rel = (((ENTRY_OFF - 1) as i32) - 12).to_le_bytes();
                        mem[..12].copy_from_slice(&[
                            0x31, 0xd2, 0xe3, 0x03, 0x31, 0xc9, 0xc3, 0xe9, rel[0], rel[1], rel[2],
                            rel[3],
                        ]);
                    }
                }
                mem[RET_OFF] = 0x90;
                // Bound entry window: 5 NOPs (`WINDOW_PRE`), then
                // `xor %eax, %eax; mov 4(%esp), %ecx; movz{w,b}l (%ecx), %edx; ret` + 6 NOPs.
                let lo = ENTRY_OFF - WINDOW_PRE as usize;
                mem[lo..ENTRY_OFF].fill(0x90);
                let load_op = match intrinsic {
                    Intrinsic::Wcslen => 0xb7u8, // movzwl (%ecx), %edx
                    Intrinsic::Strlen => 0xb6u8, // movzbl (%ecx), %edx
                    _ => unreachable!(),
                };
                let body: [u8; 10] = [
                    0x31, 0xc0, // xor %eax, %eax
                    0x8b, 0x4c, 0x24, 0x04, // mov 4(%esp), %ecx
                    0x0f, load_op, 0x11, // movz{w,b}l (%ecx), %edx
                    0xc3, // ret
                ];
                mem[ENTRY_OFF..ENTRY_OFF + body.len()].copy_from_slice(&body);
                mem[ENTRY_OFF + body.len()..ENTRY_OFF + body.len() + 6].fill(0x90);
                let head = u128::from_le_bytes(mem[lo..lo + 16].try_into().unwrap());
                NativeBind {
                    f: None,
                    ctx: 0,
                    intrinsic,
                    leaf: false,
                    head,
                    keep: u128::MAX,
                    aux: 0,
                    thunk: 0,
                    thunk_expect: 0,
                    stable_id: 0,
                }
            };

            match intrinsic {
                Intrinsic::Wcslen => write_u16s(valid_str, &[b'h' as u16, b'i' as u16, 0]),
                Intrinsic::Strlen => write_bytes(valid_str, b"hi\0"),
                _ => unreachable!(),
            }

            let cfg = Config {
                bits32: true,
                fault_flags: true,
                nzcv_carrier: true,
                ..Config::default()
            };
            let mut emu = Emulator::with_config(Mode::Jit, cfg);
            emu.add_exit(ret_exit);
            assert!(emu.bind_native(entry, nb));

            let run_once = |emu: &mut Emulator, str_ptr: u64| -> (Exit, CpuState) {
                write_bytes(esp0, &(ret_exit as u32).to_le_bytes());
                write_bytes(esp0 + 4, &(str_ptr as u32).to_le_bytes());
                let mut cpu = CpuState::new();
                cpu.bits32 = 1;
                cpu.rip = caller;
                cpu.gpr[0] = entry;
                cpu.gpr[1] = 0;
                cpu.gpr[2] = 0x1234_5678;
                cpu.gpr[4] = esp0;
                cpu.mxcsr = 0x1f80;
                // Keep stored RFLAGS arithmetic bits clear so a dead-entry FOP=MATERIALIZED
                // reset or dropped caller flags expose stale 0 bits on fault.
                cpu.set_rflags(0x202);
                // SAFETY: code, stack, and string buffer live in `window32()` with guest faults
                // installed.
                let exit = unsafe { emu.run(&mut cpu) };
                (exit, cpu)
            };

            // 1. Warm the caller and bound entry on a valid string so the faulting run enters
            //    the native block via table hit / direct link.
            let (warm_exit, warm_cpu) = run_once(&mut emu, valid_str);
            assert_eq!(warm_exit, Exit::Boundary(ret_exit), "{label}: warmup exit");
            assert_eq!(
                warm_cpu.gpr[0] & 0xffff_ffff,
                2,
                "{label}: warmup must run T0 native"
            );
            assert_eq!(
                warm_cpu.gpr[4] & 0xffff_ffff,
                esp0 + 4,
                "{label}: warmup ESP"
            );

            // 2. Fault inside T0 native load on the PROT_NONE guard page (> 64 KiB).
            let (fault_exit, fault_cpu) = run_once(&mut emu, guard);
            assert_eq!(
                fault_exit,
                Exit::Fault(Fault::PageFault),
                "{label}: bound fault exit"
            );
            assert_eq!(
                fault_cpu.rip, entry,
                "{label}: fault RIP must be bound entry"
            );
            assert_eq!(
                fault_cpu.fault_addr, guard,
                "{label}: fault_addr must be string pointer"
            );
            assert_eq!(
                fault_cpu.gpr[4] & 0xffff_ffff,
                esp0,
                "{label}: ESP must be unchanged on fault"
            );
            let bound_flags = fault_cpu.rflags() & ARITH_FLAGS;
            assert_eq!(
                bound_flags, XOR_ZERO_FLAGS,
                "{label}: bound fault RFLAGS arithmetic bits"
            );

            // 3. Remove the binding and run the same program: first verify the unbound x86 body
            //    faults at its load with the same flags, then stop at `entry` to compare the
            //    exact flags entering the x86 body's first instruction.
            emu.unbind_native(entry);
            let (body_exit, body_cpu) = run_once(&mut emu, guard);
            assert_eq!(
                body_exit,
                Exit::Fault(Fault::PageFault),
                "{label}: unbound x86 body fault"
            );
            assert_eq!(
                body_cpu.rip,
                entry + 6,
                "{label}: unbound fault RIP must be x86 load"
            );
            assert_eq!(body_cpu.fault_addr, guard, "{label}: unbound fault_addr");
            assert_eq!(
                body_cpu.gpr[4] & 0xffff_ffff,
                esp0,
                "{label}: unbound fault ESP"
            );
            assert_eq!(
                body_cpu.rflags() & ARITH_FLAGS,
                bound_flags,
                "{label}: unbound x86 body flags must match bound fault"
            );

            emu.add_exit(entry);
            let (entry_exit, entry_cpu) = run_once(&mut emu, guard);
            assert_eq!(
                entry_exit,
                Exit::Boundary(entry),
                "{label}: unbound stop at first x86 instruction"
            );
            assert_eq!(
                entry_cpu.gpr[4] & 0xffff_ffff,
                esp0,
                "{label}: unbound entry ESP"
            );
            assert_eq!(
                entry_cpu.rflags() & ARITH_FLAGS,
                bound_flags,
                "{label}: bound fault flags must match flags entering x86 body"
            );
        }
    }
}
