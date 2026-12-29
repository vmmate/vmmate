//! TIER3 WP-G (plans/tier3-function-translation.md 3.3 G, docs/designs/x86-tier3-bench.md):
//! the measurement kernels of the function-translation tier. Each is shaped like hot code of a
//! benchmark on the Mac panel, and each keeps its hot body in a called function, so a unit can
//! form at the call target (stage 1 seeds a CALL target with REGION's 4 KiB window when no PE
//! discovery exists, as here):
//! - satd: an 8x8 pixel-block Hadamard SATD AVX2 function (~65 guest instructions), called
//!   once per iteration with YMM6 (the sum) and YMM7 (the multiplier) live across the call;
//! - lzma, lzma32: a range decoder's bit-tree loop (a loop nested in the byte loop, a
//!   normalisation branch and an if/else that joins), x64 and i386;
//! - octane, octane32: small-integer tagged arithmetic (a tag test, an add whose overflow flag is
//!   read by a JO after a load, a compare and a clamp), x64 and i386;
//! - headbelow, headbelow32: a rotated loop whose head lies below the function entry (the shape
//!   REGION cannot form and UNIT can) with an if/else in its body;
//! - satd32: satd for i386 (same AVX2 algorithm with eight YMM registers);
//! - ec: x64 code that calls an ARM64EC function from the middle of a called body (Config::inline_ec,
//!   as the engine's x64 emulator), with a flag producer before the call and a dirty YMM upper
//!   live across it: the native-call exit every unit and STATEMAP block must canonicalise at.
//!   x64 only: ARM64EC is the x64 emulator's ABI (i386 native calls take the ncall stub).
//!
//! tier3_bench (ignored) runs one kernel under a lever list and prints a digest that must not
//! depend on the levers; scripts/x86-tier3-bench.py counts host instructions per iteration under
//! qemu-aarch64. tier3_kernels_match_interpreter checks every kernel under every arm against the
//! interpreter. Linux and macOS (arm64); the i386 kernels run where the window below 4 GiB
//! can be mapped, on macOS in the signed runner.
//!
//! Every kernel: RCX (ECX) = iteration count, RBX (EBX) = the data area, RSP = data + 0x8000.
//! Data 0..OUT is digested and holds no pointers; inputs sit at 0x1000..0x4000.
#![cfg(all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos")))]

use vmmate_x86::Mode;
use vmmate_x86::jit::{Config, Tso, fault};
use vmmate_x86::testkit::{self, Case, Rng, Snap};

/// CF PF AF ZF SF OF.
const ARITH_FLAGS: u64 = 0x8d5;
const DATA_LEN: usize = 0x9000;
const OUT: usize = 0x1000;

/// The Mac gate's arm A as Config levers (plans/tier3-function-translation.md 3.1): the
/// engine's tier-1 defaults (every, the inline caches, exact fault flags, split locks, the x87
/// switches) plus the 79b/79c switches (AVXQ, DISPATCH2, REGION, JITAPP, X87_F64).
const ARM_A: &str =
    "every,ic,fault_flags,split_lock_exact,x87_t1,x87_f64,dispatch2,region,avxq,jitapp";

/// The tier-3 switches as lever names. A name this build's Config::with_levers does not know
/// (before the 3.2 interface commit) leaves its arms out.
const TIER3_LEVERS: [&str; 4] = ["statemap", "flags2", "ywb", "unit"];

/// VMMATE_X86_FUNC=1 as levers: all four switches.
const FUNC: &str = "statemap,flags2,ywb,unit";

/// The arms the equivalence test runs: "" (Config::default), arm A, and each tier-3 switch set
/// alone and on top of arm A; those naming a lever this build does not know are dropped.
fn arms() -> Vec<String> {
    let mut v = vec![String::new(), ARM_A.to_string()];
    for extra in [
        "statemap",
        "statemap,flags2",
        "statemap,ywb",
        "statemap,flags2,ywb",
        "unit",
        FUNC,
    ] {
        v.push(format!("{ARM_A},{extra}"));
        v.push(extra.to_string());
    }
    v.retain(|l| Config::default().with_levers(l).is_some());
    v
}

/// Every kernel: (name, i386, source). The source is the whole program: prologue, the loop of
/// RCX iterations, the epilogue (results to 0xf00..0x1000) and the called functions.
fn all_kernels() -> Vec<(&'static str, bool, String)> {
    vec![
        ("satd", false, satd()),
        ("satd32", true, satd32()),
        ("lzma", false, LZMA64.to_string()),
        ("lzma32", true, LZMA32.to_string()),
        ("octane", false, OCTANE64.to_string()),
        ("octane32", true, OCTANE32.to_string()),
        ("headbelow", false, HEADBELOW64.to_string()),
        ("headbelow32", true, HEADBELOW32.to_string()),
        ("ec", false, EC64.to_string()),
    ]
}

/// The kernels runnable in this process: x64 always, i386 where the window below 4 GiB can be
/// mapped, on macOS in the signed runner.
fn kernels() -> Vec<(&'static str, bool, String)> {
    let has32 = testkit::guest_widths().contains(&true);
    all_kernels()
        .into_iter()
        .filter(|k| !k.1 || has32)
        .collect()
}

/// Two-pass 8x8 pixel-block Hadamard SATD kernel in AVX2: RCX/R8 point at the two 8x8 blocks,
/// RDX/R9 are their strides, R10/R11 three strides; only ymm0..ymm7 and those six GPRs are
/// used so `satd32()` can rename registers textually for i386. The caller accumulates into YMM6
/// with YMM7 holding the +1/-1 byte multiplier.
const SATD_FN: &str = "\
vmovq (%rcx), %xmm0
vmovq (%rcx,%rdx), %xmm1
vinserti128 $1, (%rcx,%rdx,2), %ymm0, %ymm0
vinserti128 $1, (%rcx,%r10), %ymm1, %ymm1
vmovq (%r8), %xmm2
vmovq (%r8,%r9), %xmm3
vinserti128 $1, (%r8,%r9,2), %ymm2, %ymm2
vinserti128 $1, (%r8,%r11), %ymm3, %ymm3
vpunpcklbw %ymm2, %ymm0, %ymm0
vpunpcklbw %ymm3, %ymm1, %ymm1
vpmaddubsw %ymm7, %ymm0, %ymm0
vpmaddubsw %ymm7, %ymm1, %ymm1
vpaddw %ymm1, %ymm0, %ymm2
vpsubw %ymm1, %ymm0, %ymm3
vperm2i128 $0x01, %ymm2, %ymm2, %ymm4
vperm2i128 $0x01, %ymm3, %ymm3, %ymm5
vpaddw %ymm4, %ymm2, %ymm0
vpsubw %ymm4, %ymm2, %ymm1
vpaddw %ymm5, %ymm3, %ymm2
vpsubw %ymm5, %ymm3, %ymm3
vphaddw %ymm1, %ymm0, %ymm4
vphsubw %ymm1, %ymm0, %ymm5
vphaddw %ymm3, %ymm2, %ymm0
vphsubw %ymm3, %ymm2, %ymm1
vpabsw %ymm4, %ymm4
vpabsw %ymm5, %ymm5
vpabsw %ymm0, %ymm0
vpabsw %ymm1, %ymm1
vpmaxsw %ymm5, %ymm4, %ymm4
vpmaxsw %ymm1, %ymm0, %ymm0
vpaddw %ymm0, %ymm4, %ymm4
vpaddw %ymm4, %ymm6, %ymm6
lea (%rcx,%rdx,4), %rcx
lea (%r8,%r9,4), %r8
vmovq (%rcx), %xmm0
vmovq (%rcx,%rdx), %xmm1
vinserti128 $1, (%rcx,%rdx,2), %ymm0, %ymm0
vinserti128 $1, (%rcx,%r10), %ymm1, %ymm1
vmovq (%r8), %xmm2
vmovq (%r8,%r9), %xmm3
vinserti128 $1, (%r8,%r9,2), %ymm2, %ymm2
vinserti128 $1, (%r8,%r11), %ymm3, %ymm3
vpunpcklbw %ymm2, %ymm0, %ymm0
vpunpcklbw %ymm3, %ymm1, %ymm1
vpmaddubsw %ymm7, %ymm0, %ymm0
vpmaddubsw %ymm7, %ymm1, %ymm1
vpaddw %ymm1, %ymm0, %ymm2
vpsubw %ymm1, %ymm0, %ymm3
vperm2i128 $0x01, %ymm2, %ymm2, %ymm4
vperm2i128 $0x01, %ymm3, %ymm3, %ymm5
vpaddw %ymm4, %ymm2, %ymm0
vpsubw %ymm4, %ymm2, %ymm1
vpaddw %ymm5, %ymm3, %ymm2
vpsubw %ymm5, %ymm3, %ymm3
vphaddw %ymm1, %ymm0, %ymm4
vphsubw %ymm1, %ymm0, %ymm5
vphaddw %ymm3, %ymm2, %ymm0
vphsubw %ymm3, %ymm2, %ymm1
vpabsw %ymm4, %ymm4
vpabsw %ymm5, %ymm5
vpabsw %ymm0, %ymm0
vpabsw %ymm1, %ymm1
vpmaxsw %ymm5, %ymm4, %ymm4
vpmaxsw %ymm1, %ymm0, %ymm0
vpaddw %ymm0, %ymm4, %ymm4
vpaddw %ymm4, %ymm6, %ymm6
ret
";

/// Caller loop for the 8x8 SATD function: the two blocks move through the 0x1000 and 0x2000
/// planes (stride 64), the sum and the multiplier stay in YMM6/YMM7 across the calls.
fn satd() -> String {
    format!(
        "mov %rcx, %r12
vmovdqu 0x3000(%rbx), %ymm7
vpxor %ymm6, %ymm6, %ymm6
mov $64, %edx
mov $64, %r9d
lea (%rdx,%rdx,2), %r10
lea (%r9,%r9,2), %r11
xor %r13d, %r13d
L1:
mov %r13d, %eax
and $15, %eax
shl $3, %eax
lea 0x1000(%rbx,%rax), %rcx
lea 0x2000(%rbx,%rax), %r8
call Lsatd
add $1, %r13d
dec %r12
jnz L1
cmp $0, %r12
vmovdqu %ymm6, 0xf00(%rbx)
vmovdqu %ymm7, 0xf20(%rbx)
vzeroupper
jmp Lend
Lsatd:
{SATD_FN}
Lend:
"
    )
}

/// satd for i386: ECX/ESI point at the blocks, EDX/EDI are the strides, EBP/EAX three
/// strides (SATD_FN with the registers renamed); the iteration count at 0xf20, the plane offset
/// at 0xf24.
fn satd32() -> String {
    let body = SATD_FN
        .replace("%r10", "%ebp")
        .replace("%r11", "%eax")
        .replace("%r8", "%esi")
        .replace("%r9", "%edi")
        .replace("%rcx", "%ecx")
        .replace("%rdx", "%edx");
    format!(
        "mov %ecx, 0xf20(%ebx)
movl $0, 0xf24(%ebx)
vmovdqu 0x3000(%ebx), %ymm7
vpxor %ymm6, %ymm6, %ymm6
mov $64, %edx
mov $64, %edi
lea (%edx,%edx,2), %ebp
lea (%edi,%edi,2), %eax
L1:
mov 0xf24(%ebx), %ecx
and $15, %ecx
shl $3, %ecx
lea 0x2000(%ebx,%ecx), %esi
lea 0x1000(%ebx,%ecx), %ecx
call Lsatd
addl $1, 0xf24(%ebx)
decl 0xf20(%ebx)
jnz L1
cmpl $0, 0xf20(%ebx)
vmovdqu %ymm6, 0xf00(%ebx)
vmovdqu %ymm7, 0xf40(%ebx)
vzeroupper
jmp Lend
Lsatd:
{body}
Lend:
"
    )
}

/// The ARM64EC kernel: each iteration calls Lwork, which adds a table entry into R14 (a flag
/// producer), makes YMM6's upper half dirty, calls the ARM64EC function at [RBX + 0x4000]
/// (vmm_t3ec_add: [RBX + 0xf80] += 1, NZCV clobbered) and then reads its effect. As compiled
/// code, it keeps nothing in the registers the x64 ABI lets a callee change (they are cleared
/// after the call: the entry thunk and ec_call use them) and writes the flags before it reads
/// them. RSP is 16-byte aligned at the call, as the x64 ABI requires: the thunk's first store
/// is to SP, and hardware with SP alignment checks (every Mac) raises SIGBUS on a misaligned
/// one, which qemu-user does not check.
const EC64: &str = "mov %rcx, %r12
xor %r14d, %r14d
xor %r13d, %r13d
vmovdqu 0x3000(%rbx), %ymm7
vpxor %ymm6, %ymm6, %ymm6
L1:
call Lwork
dec %r12
jnz L1
cmp $0, %r12
mov %r14, 0xf00(%rbx)
vmovdqu %ymm6, 0xf20(%rbx)
vzeroupper
jmp Lend
Lwork:
mov %r13d, %eax
and $0xff, %eax
add 0x1000(%rbx,%rax,8), %r14
vpaddw %ymm7, %ymm6, %ymm6
sub $8, %rsp
call *0x4000(%rbx)
add $8, %rsp
xor %eax, %eax
xor %ecx, %ecx
xor %edx, %edx
xor %r8d, %r8d
xor %r9d, %r9d
xor %r10d, %r10d
xor %r11d, %r11d
add $1, %r13d
add 0xf80(%rbx), %r14
ret
Lend:
";

// ec_call (jit::build_stubs) enters the thunk with x9 = the function, x30 = the guest return
// address and sp = RSP; the thunk returns through CpuState::resume (tests/tier2_ec.rs). The
// function is ARM64EC code: x27 is RBX, and it uses no register ARM64EC reserves (x13, x14, x23,
// x24, x28, v16-v31).
macro_rules! ec_code {
    ($p:literal, $alt:literal) => {
        std::arch::global_asm!(
            ".text",
            ".p2align 4",
            concat!(".globl ", $p, "vmm_t3ec_thunk"),
            concat!($p, "vmm_t3ec_thunk:"),
            "9:",
            "stp x29, x30, [sp, #-16]!",
            "blr x9",
            "ldp x29, x30, [sp], #16",
            "ldr x16, [x28, #{resume}]",
            "br x16",
            ".p2align 4",
            ".word 0, 0, 0",
            concat!(".word (9b - ", $p, "vmm_t3ec_add) + 1"),
            concat!(".globl ", $p, "vmm_t3ec_add"),
            $alt,
            concat!($p, "vmm_t3ec_add:"),
            "stp x29, x30, [sp, #-16]!",
            "ldr x10, [x27, #0xf80]",
            "add x10, x10, #1",
            "str x10, [x27, #0xf80]",
            "cmn x10, #1",
            "ldp x29, x30, [sp], #16",
            "ret",
            resume = const std::mem::offset_of!(vmmate_x86::CpuState, resume),
        );
    };
}
// (macOS: a leading underscore, and the callee is an alternate entry of the thunk's atom, or ld
// moves it away from its entry-thunk word: tests/tier2_ec.rs)
#[cfg(target_os = "macos")]
ec_code!("_", ".alt_entry _vmm_t3ec_add");
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
ec_code!("", "");

#[cfg(target_arch = "aarch64")]
unsafe extern "C" {
    fn vmm_t3ec_add();
}

/// Calls of the ec kernel the host made (the JIT left them to run_ec), since the process started.
static EC_HOST_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The ARM64EC code map (bit (a >> 12) & 7 of byte a >> 15) with the callee's page, made once
/// and kept for the process (tests/tier2_ec.rs's layout).
#[cfg(target_arch = "aarch64")]
fn ec_bitmap(f: u64) -> u64 {
    static MAP: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MAP.get_or_init(|| {
        let len = (1usize << 48) >> 15;
        // SAFETY: a fresh anonymous mapping, never unmapped.
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_ANON | libc::MAP_PRIVATE | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        assert_ne!(map, libc::MAP_FAILED);
        // SAFETY: inside the mapping.
        unsafe { *(map as *mut u8).add((f >> 15) as usize) |= 1 << ((f >> 12) & 7) };
        map as u64
    })
}

/// Run the ec kernel: the code, data and the callee's pointer (at data + 0x4000, outside the
/// digest) in the 64-bit window, the JIT entering the callee inline through its entry thunk. A
/// call the JIT hands to the host (and every call in the interpreter) is made as native_call
/// would: the callee's effect, then the return address popped.
#[cfg(target_arch = "aarch64")]
fn run_ec(
    code: &[u8],
    d: &[u8],
    s: Snap,
    mode: Mode,
    cfg: Config,
) -> ((Snap, Vec<u8>), Option<vmmate_x86::jit::Stats>) {
    use vmmate_x86::state::reg;
    use vmmate_x86::{Emulator, Exit};
    let f = vmm_t3ec_add as *const () as usize as u64;
    // SAFETY: the word before the callee, in this binary's text.
    let tag = unsafe { *((f - 4) as *const i32) };
    assert_eq!(tag & 1, 1, "no entry thunk word");
    let w = testkit::window();
    assert!(code.len() <= testkit::CODE_LIMIT && d.len() <= 0x4000);
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(d.as_ptr(), w.data as *mut u8, d.len());
        *((w.data + 0x4000) as *mut u64) = f;
    }
    let end = w.code + code.len() as u64;
    let cfg = Config {
        inline_ec: true,
        ..cfg
    };
    let mut emu = Emulator::with_config(mode, cfg);
    emu.add_exit(end);
    emu.set_ec_bitmap(ec_bitmap(f));
    emu.set_native_check(move |a| a >> 12 == f >> 12);
    let mut cpu = Box::new(s.to_cpu(w.code));
    loop {
        // SAFETY: code, data and stack live in the window; the callee is this binary's.
        match unsafe { emu.run(&mut cpu) } {
            Exit::Boundary(a) if a == end => break,
            Exit::Boundary(a) if a == f => {
                EC_HOST_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let rsp = cpu.gpr[reg::RSP];
                // SAFETY: the window's data and stack.
                unsafe {
                    *((w.data + 0xf80) as *mut u64) += 1;
                    cpu.rip = *(rsp as *const u64);
                }
                cpu.gpr[reg::RSP] = rsp + 8;
            }
            e => panic!("ec {mode:?}: {e:?} at rip {:#x}", cpu.rip),
        }
    }
    // SAFETY: the data region, read after the run.
    let out = unsafe { std::slice::from_raw_parts(w.data as *const u8, d.len()) }.to_vec();
    let mut snap = Snap::from_cpu(&cpu);
    if mode == Mode::Jit && !cfg.exact_de {
        snap.mxcsr |= testkit::NO_DE;
    }
    ((snap, out), emu.jit_stats())
}

/// A range decoder's bit-tree loop: per byte, eight range-coder bits through the bit tree of
/// 16-bit probabilities at 0x1000 (i = 1..255), normalising from the input bytes at 0x3000;
/// the decoded bytes go to 0x800..0xc00. R8D = range, R9D = code, R14D = the input position.
const LZMA64: &str = "mov %rcx, %r12
mov $0xffffffff, %r8d
mov 0x3ff0(%rbx), %r9d
and $0x7fffffff, %r9d
xor %r13d, %r13d
xor %r14d, %r14d
L1:
call Lbyte
mov %dl, 0x800(%rbx,%r13)
add $1, %r13d
and $0x3ff, %r13d
dec %r12
jnz L1
cmp $0, %r12
mov %r8, 0xf00(%rbx)
mov %r9, 0xf08(%rbx)
mov %r14, 0xf10(%rbx)
jmp Lend
Lbyte:
mov $1, %edx
L2:
movzwl 0x1000(%rbx,%rdx,2), %eax
cmp $0x1000000, %r8d
jae L3
shl $8, %r8d
shl $8, %r9d
mov %r14d, %ecx
and $0xfff, %ecx
movzbl 0x3000(%rbx,%rcx), %ecx
or %ecx, %r9d
add $1, %r14d
L3:
mov %r8d, %ecx
shr $11, %ecx
imul %eax, %ecx
cmp %ecx, %r9d
jae L4
mov %ecx, %r8d
mov $0x800, %ecx
sub %eax, %ecx
shr $5, %ecx
add %ecx, %eax
mov %ax, 0x1000(%rbx,%rdx,2)
add %edx, %edx
jmp L5
L4:
sub %ecx, %r8d
sub %ecx, %r9d
mov %eax, %ecx
shr $5, %ecx
sub %ecx, %eax
mov %ax, 0x1000(%rbx,%rdx,2)
lea 1(%rdx,%rdx), %edx
L5:
cmp $0x100, %edx
jb L2
ret
Lend:
";

/// LZMA64 for i386: ESI = range, EDI = code, EBP = the input position, the iteration count at
/// 0xf20 and the output position at 0xf24.
const LZMA32: &str = "mov %ecx, 0xf20(%ebx)
movl $0, 0xf24(%ebx)
mov $0xffffffff, %esi
mov 0x3ff0(%ebx), %edi
and $0x7fffffff, %edi
xor %ebp, %ebp
L1:
call Lbyte
mov 0xf24(%ebx), %ecx
mov %dl, 0x800(%ebx,%ecx)
add $1, %ecx
and $0x3ff, %ecx
mov %ecx, 0xf24(%ebx)
decl 0xf20(%ebx)
jnz L1
cmpl $0, 0xf20(%ebx)
mov %esi, 0xf00(%ebx)
mov %edi, 0xf08(%ebx)
mov %ebp, 0xf10(%ebx)
xor %ebp, %ebp
jmp Lend
Lbyte:
mov $1, %edx
L2:
movzwl 0x1000(%ebx,%edx,2), %eax
cmp $0x1000000, %esi
jae L3
shl $8, %esi
shl $8, %edi
mov %ebp, %ecx
and $0xfff, %ecx
movzbl 0x3000(%ebx,%ecx), %ecx
or %ecx, %edi
add $1, %ebp
L3:
mov %esi, %ecx
shr $11, %ecx
imul %eax, %ecx
cmp %ecx, %edi
jae L4
mov %ecx, %esi
mov $0x800, %ecx
sub %eax, %ecx
shr $5, %ecx
add %ecx, %eax
mov %ax, 0x1000(%ebx,%edx,2)
add %edx, %edx
jmp L5
L4:
sub %ecx, %esi
sub %ecx, %edi
mov %eax, %ecx
shr $5, %ecx
sub %ecx, %eax
mov %ax, 0x1000(%ebx,%edx,2)
lea 1(%edx,%edx), %edx
L5:
cmp $0x100, %edx
jb L2
ret
Lend:
";

/// Small-integer tagged arithmetic loop over 16 tagged elements per call (the elements at
/// 0x1000, limits at 0x1800, both indexed by R8 & 0xff): a non-SMI value (tag bit set) takes
/// the slow path, an SMI is untagged and added, JO reads the ADD's OF after the limit's load,
/// then a clamp. R9D = the sum, R10 = slow paths taken.
const OCTANE64: &str = "mov %rcx, %r12
xor %r8d, %r8d
xor %r9d, %r9d
xor %r10d, %r10d
L1:
call Lsum
dec %r12
jnz L1
cmp $0, %r12
mov %r9, 0xf00(%rbx)
mov %r10, 0xf08(%rbx)
mov %r8, 0xf10(%rbx)
jmp Lend
Lsum:
mov $16, %esi
L2:
mov %r8d, %eax
and $0xff, %eax
mov 0x1000(%rbx,%rax,8), %rdx
test $1, %dl
jnz Lheap
sar $1, %rdx
add %edx, %r9d
mov 0x1800(%rbx,%rax,8), %r11
jo Lovf
cmp %r11d, %r9d
jle L3
mov %r11d, %r9d
jmp L3
Lheap:
shr $1, %rdx
and $0xff, %edx
add %edx, %r9d
add $1, %r10
jmp L3
Lovf:
xor %r9d, %r9d
add $1, %r10
L3:
add $1, %r8d
sub $1, %esi
jnz L2
ret
Lend:
";

/// OCTANE64 for i386: ESI = the element index, EDI = the sum, EBP = slow paths, the iteration
/// count at 0xf20 and the per-call count at 0xf24.
const OCTANE32: &str = "mov %ecx, 0xf20(%ebx)
xor %esi, %esi
xor %edi, %edi
xor %ebp, %ebp
L1:
call Lsum
decl 0xf20(%ebx)
jnz L1
cmpl $0, 0xf20(%ebx)
mov %edi, 0xf00(%ebx)
mov %ebp, 0xf08(%ebx)
mov %esi, 0xf10(%ebx)
xor %ebp, %ebp
jmp Lend
Lsum:
movl $16, 0xf24(%ebx)
L2:
mov %esi, %eax
and $0xff, %eax
mov 0x1000(%ebx,%eax,8), %edx
test $1, %dl
jnz Lheap
sar $1, %edx
add %edx, %edi
mov 0x1800(%ebx,%eax,8), %ecx
jo Lovf
cmp %ecx, %edi
jle L3
mov %ecx, %edi
jmp L3
Lheap:
shr $1, %edx
and $0xff, %edx
add %edx, %edi
add $1, %ebp
jmp L3
Lovf:
xor %edi, %edi
add $1, %ebp
L3:
add $1, %esi
decl 0xf24(%ebx)
jnz L2
ret
Lend:
";

/// A compiler's rotated loop (jmp test; body: ...; test: cmp; jl body): the head lies below the
/// function's entry. ESI = the trip count (24), the dwords at 0x1000 + 4 ((R13 + i) & 0x3ff);
/// odd ones add twice, even ones subtract (an if/else joining before the increment).
const HEADBELOW64: &str = "mov %rcx, %r12
xor %r9d, %r9d
xor %r13d, %r13d
L1:
mov $24, %esi
call Lf
add %rax, %r9
add $5, %r13d
dec %r12
jnz L1
cmp $0, %r12
mov %r9, 0xf00(%rbx)
jmp Lend
Lf:
xor %eax, %eax
xor %edx, %edx
jmp Lt
Lb:
lea (%r13,%rdx), %ecx
and $0x3ff, %ecx
mov 0x1000(%rbx,%rcx,4), %ecx
test $1, %cl
jz Le
lea (%rax,%rcx,2), %eax
jmp Lj
Le:
sub %ecx, %eax
Lj:
add $1, %edx
Lt:
cmp %esi, %edx
jl Lb
ret
Lend:
";

/// HEADBELOW64 for i386: EBP = the start index, EDI = the sum, the count at 0xf20.
const HEADBELOW32: &str = "mov %ecx, 0xf20(%ebx)
xor %edi, %edi
xor %ebp, %ebp
L1:
mov $24, %esi
call Lf
add %eax, %edi
add $5, %ebp
decl 0xf20(%ebx)
jnz L1
cmpl $0, 0xf20(%ebx)
mov %edi, 0xf00(%ebx)
xor %ebp, %ebp
jmp Lend
Lf:
xor %eax, %eax
xor %edx, %edx
jmp Lt
Lb:
lea (%ebp,%edx), %ecx
and $0x3ff, %ecx
mov 0x1000(%ebx,%ecx,4), %ecx
test $1, %cl
jz Le
lea (%eax,%ecx,2), %eax
jmp Lj
Le:
sub %ecx, %eax
Lj:
add $1, %edx
Lt:
cmp %esi, %edx
jl Lb
ret
Lend:
";

/// The data area every kernel reads: random bytes at 0x1000..0x4000, with the LZMA
/// probabilities (0x400 each) at 0x1000..0x1200 and the SATD multiplier (+1/-1 bytes) at 0x3000.
fn data(name: &str) -> Vec<u8> {
    let mut d = vec![0u8; DATA_LEN];
    let mut rng = Rng(0x7133_0003);
    for b in &mut d[0x1000..0x4000] {
        *b = rng.u64() as u8;
    }
    if name.starts_with("lzma") {
        for k in 0..0x100 {
            d[0x1000 + 2 * k..0x1002 + 2 * k].copy_from_slice(&0x400u16.to_le_bytes());
        }
    }
    if name.starts_with("satd") || name == "ec" {
        for k in 0..32 {
            d[0x3000 + k] = if k & 1 == 0 { 1 } else { 0xff };
        }
    }
    d
}

fn assemble(asm: &str, bits32: bool) -> Vec<u8> {
    let mode = if bits32 { ".code32" } else { ".text" };
    testkit::assemble(&format!("{mode}\n_p:\n{asm}\n_e:\n"))
        .unwrap_or_else(|e| panic!("assemble: {e}"))
        .func("p")
        .to_vec()
}

/// The configuration of a run: levers applied to Config::default() with tso and the four tier-3
/// fields off (VMMATE_X86_FUNC=0), whatever their defaults are, so an arm turns on only what
/// its levers name.
fn config(levers: &str, tso: Tso) -> Config {
    let c = Config {
        tso,
        statemap: false,
        flags2: false,
        ywb: false,
        unit_cap: 0,
        ..Config::default()
    };
    c.with_levers(levers)
        .unwrap_or_else(|| panic!("unknown lever in [{levers}]"))
}

/// The guest window of a kernel's width.
fn window(bits32: bool) -> testkit::Window {
    if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    }
}

fn is32(name: &str) -> bool {
    all_kernels().iter().any(|k| k.0 == name && k.1)
}

/// Run kernel name for iters iterations: (state, data, JIT counters).
fn run(
    name: &str,
    iters: u64,
    mode: Mode,
    cfg: Config,
) -> ((Snap, Vec<u8>), Option<vmmate_x86::jit::Stats>) {
    let (_, bits32, src) = all_kernels()
        .into_iter()
        .find(|k| k.0 == name)
        .unwrap_or_else(|| panic!("no kernel {name}"));
    let code = assemble(&src, bits32);
    let d = data(name);
    if name == "ec" {
        let mut s = Snap {
            rflags: 0x202,
            mxcsr: 0x1f80,
            ..Snap::default()
        };
        let w = testkit::window();
        s.gpr[1] = iters;
        s.gpr[3] = w.data;
        s.gpr[4] = w.data + 0x8000;
        return run_ec(&code, &d[..0x4000], s, mode, cfg);
    }
    let w = window(bits32);
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[1] = iters;
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    let case = Case {
        name,
        code: &code,
        data: &d,
        snap: s,
        flag_mask: ARITH_FLAGS,
    };
    if bits32 {
        let out =
            testkit::run_emulated32(&case, mode, cfg).unwrap_or_else(|f| panic!("{name}: {f:?}"));
        return (out, testkit::last_stats());
    }
    {
        let mut emu = vmmate_x86::Emulator::with_config(mode, cfg);
        let out = testkit::run_emulated_on(&mut emu, true, &case, mode, cfg, |_| {})
            .unwrap_or_else(|f| panic!("{name}: {f:?}"));
        (out, emu.jit_stats())
    }
}

/// FNV-1a over the GPRs (window addresses as window offsets), the XMMs and the data area's
/// first OUT bytes.
fn digest(name: &str, out: &(Snap, Vec<u8>)) -> String {
    let w = window(is32(name));
    let span = w.code..w.data + testkit::DATA_MAX as u64 * 2;
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut eat = |b: &[u8]| {
        for &x in b {
            h = (h ^ x as u64).wrapping_mul(0x100_0000_01b3);
        }
    };
    for &r in &out.0.gpr {
        let r = if span.contains(&r) { r - w.code } else { r };
        eat(&r.to_le_bytes());
    }
    for x in &out.0.xmm {
        eat(&x[0].to_le_bytes());
        eat(&x[1].to_le_bytes());
    }
    eat(&out.1[..OUT]);
    format!("{h:016x}")
}

fn tso_from(v: &str) -> Tso {
    match v {
        "none" => Tso::None,
        "rcpc" => Tso::Rcpc,
        "acqrel" => Tso::AcqRel,
        "fence" => Tso::Fence,
        t => panic!("T3_TSO {t}: none, rcpc, acqrel or fence"),
    }
}

/// One kernel for scripts/x86-tier3-bench.py: T3_KERNEL (list: print the kernels and the
/// tier-3 levers this build knows), T3_ITERS (default 1000), T3_LEVERS (a Config::with_levers
/// list, default ""), T3_TSO (default rcpc: the dev engine's software TSO), T3_MODE jit or
/// interp. Prints "tier3_bench <kernel> iters <n> levers [<levers>]: <digest> blocks <n>
/// dispatches <n> regions <n>"; the digest must not depend on the levers or the executor.
#[test]
#[ignore]
fn tier3_bench() {
    let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
    let name = env("T3_KERNEL", "satd");
    if name == "list" {
        let names: Vec<&str> = kernels().iter().map(|k| k.0).collect();
        eprintln!("tier3_kernels {}", names.join(" "));
        let known: Vec<&str> = TIER3_LEVERS
            .into_iter()
            .filter(|l| Config::default().with_levers(l).is_some())
            .collect();
        eprintln!("tier3_levers {}", known.join(" "));
        return;
    }
    if is32(&name) && testkit::skip_i386() {
        return;
    }
    let iters: u64 = env("T3_ITERS", "1000").parse().expect("T3_ITERS");
    let levers = env("T3_LEVERS", "");
    let mode = match env("T3_MODE", "jit").as_str() {
        "jit" => Mode::Jit,
        "interp" => Mode::Interp,
        m => panic!("T3_MODE {m}: jit or interp"),
    };
    let cfg = config(&levers, tso_from(&env("T3_TSO", "rcpc")));
    fault::install_guest_faults();
    let _g = testkit::lock();
    let (out, st) = run(&name, iters, mode, cfg);
    let st = st.unwrap_or_default();
    eprintln!(
        "tier3_bench {name} iters {iters} levers [{levers}]: {} blocks {} dispatches {} regions {}",
        digest(&name, &out),
        st.blocks,
        st.dispatches,
        vmmate_x86::jit::tier2_stats().regions
    );
}

/// Every kernel at 37 iterations under every arm (RCpc and plain accesses, the Mac's two TSO
/// forms) ends in the interpreter's state, and the result depends on the iteration count.
#[test]
fn tier3_kernels_match_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let arms = arms();
    assert!(
        arms.len() >= 2,
        "arm A is not a lever list this build knows"
    );
    for (name, _, _) in kernels() {
        let (i, _) = run(name, 37, Mode::Interp, Config::default());
        for levers in &arms {
            for tso in [Tso::Rcpc, Tso::None] {
                let (j, _) = run(name, 37, Mode::Jit, config(levers, tso));
                let d = testkit::diff(&i, &j, ARITH_FLAGS);
                assert!(
                    d.is_empty(),
                    "{name} [{levers}] {tso:?}: the JIT differs from the interpreter:\n{d}"
                );
            }
        }
        let (i38, _) = run(name, 38, Mode::Interp, Config::default());
        assert_ne!(
            digest(name, &i),
            digest(name, &i38),
            "{name}: the result does not depend on the iteration count"
        );
    }
}

/// Each kernel is the shape it claims: its hot body is reached by a CALL (a unit seed), the
/// JIT's digest at 1000 iterations under arm A equals the interpreter's, and the loop runs in
/// generated code (a handful of dispatches, not one or more per iteration).
#[test]
fn tier3_kernels_call_their_body() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    for (name, _, src) in kernels() {
        assert!(src.contains("\ncall L"), "{name}: no called body");
        let (i, _) = run(name, 1000, Mode::Interp, Config::default());
        let host = EC_HOST_CALLS.load(std::sync::atomic::Ordering::Relaxed);
        let (j, st) = run(name, 1000, Mode::Jit, config(ARM_A, Tso::Rcpc));
        let host = EC_HOST_CALLS.load(std::sync::atomic::Ordering::Relaxed) - host;
        assert!(
            host < 10,
            "{name}: the JIT handed {host} of 1000 ARM64EC calls to the host"
        );
        assert_eq!(digest(name, &i), digest(name, &j), "{name}: digests differ");
        let st = st.unwrap_or_default();
        assert!(st.blocks > 0, "{name}: nothing translated");
        assert!(
            st.dispatches < 10,
            "{name}: {} dispatches in 1000 iterations: the loop leaves generated code",
            st.dispatches
        );
    }
}
