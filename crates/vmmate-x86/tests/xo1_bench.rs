//! Block XO1's measurement kernels (x86 optimizing tier): 64-bit x86 loops shaped
//! like the hot code of the titles tier 2 is for (virtual calls, call chains, stack arguments, a
//! bytecode switch, an integer diamond, SSE streaming, x87), run with
//! `testkit::run_emulated` from the 64-bit window. `xo1_bench` (ignored) runs one kernel and prints a
//! digest of its result; scripts/xo1-bench.py runs it under qemu-aarch64 with TCG plugins and
//! prints host instructions and loads per iteration by configuration (counts, not time).
//! `xo1_kernels_match_interpreter` checks every kernel in the JIT against the interpreter.
//! Its own test binary: the profile switches (cause tags, helper profile) are process-wide.
//!
//! Every kernel: RCX = iteration count (Windows x64's first argument), RBX = the data area,
//! RSP = data + 0x8000; the loop is `dec %rcx; jnz`; its exit starts with `cmp $0, %rcx`, so the
//! flags are dead on the exit edge as they usually are in compiled code (with the code's end right
//! after the loop they would be live into the boundary, and tier 1 would keep the loop's flags,
//! 12 host instructions an iteration); results go to data + 0xf00 at the end and the code ends
//! by falling through. Data 0..0x1000 holds no pointers (the digest reads it);
//! pointer tables the prologue builds sit at 0x1000..0x2000.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use vmmate_x86::jit::profile as prof;
use vmmate_x86::jit::{
    Config, HELPER_PROFILE, SharedJit, TIER2_COMPILE_REPS, TIER2_TEST_HOOK, coverage, fault,
    helper_profile, replace_cache_now, tier2_log, tier2_stats,
};
use vmmate_x86::testkit::{self, Case, Rng, Snap};
use vmmate_x86::{Emulator, Mode};

/// CF PF AF ZF SF OF.
const ARITH_FLAGS: u64 = 0x8d5;
/// The data area's size: the digested part (0..OUT), pointer tables, SSE inputs, the stack.
const DATA_LEN: usize = 0x9000;
const OUT: usize = 0x1000;

/// The configuration of a `xo1_bench` run from its environment: Config::default() with the
/// x87 switches as the engine reads them (VMMATE_X86_X87_CARRY, _PE_STICKY, _VCACHE,
/// _SCREEN_RUN, "1": on).
fn config_from_env() -> Config {
    let on = |k: &str| std::env::var(k).as_deref() == Ok("1");
    let c = Config {
        // XO1 tier 2: XO1_TIER2=<iterations to profile> (1: 32)
        tier2: match std::env::var("XO1_TIER2")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
        {
            Some(1) => 32,
            Some(n) => n,
            None => 0,
        },
        x87_carry: on("VMMATE_X86_X87_CARRY"),
        x87_pe_sticky: on("VMMATE_X86_X87_PE_STICKY"),
        x87_vcache: on("VMMATE_X86_X87_VCACHE"),
        x87_screen_run: on("VMMATE_X86_X87_SCREEN_RUN"),
        ..Config::default()
    };
    // XC1's tier-1 levers (x86-emulator.md 10.47, 10.48): XO1_LEVERS=<Config::with_levers list>
    match std::env::var("XO1_LEVERS") {
        Ok(l) => c.with_levers(&l).expect("XO1_LEVERS: unknown lever"),
        Err(_) => c,
    }
}

/// Virtual calls through objects at 0x1100 + 0x20 k (k = 0..3: vtable pointer, then the dwords
/// at +8 and +12), their pointers at 0x1080; vtable A at 0x1000 (m0, m1), B at 0x1040 (m0, m2).
/// `poly`: objects 1 and 3 use B (two targets at the call site).
fn vcall(poly: bool) -> String {
    let mut s = String::from(
        "lea Lm0(%rip), %rax\nmov %rax, 0x1000(%rbx)\nmov %rax, 0x1040(%rbx)\n\
         lea Lm1(%rip), %rax\nmov %rax, 0x1008(%rbx)\nlea Lm2(%rip), %rax\nmov %rax, 0x1048(%rbx)\n",
    );
    for k in 0..4 {
        let vt = if poly && k & 1 == 1 { 0x1040 } else { 0x1000 };
        let obj = 0x1100 + 0x20 * k;
        s += &format!(
            "lea {vt:#x}(%rbx), %rax\nmov %rax, {obj:#x}(%rbx)\nlea {obj:#x}(%rbx), %rax\n\
             mov %rax, {p:#x}(%rbx)\n",
            p = 0x1080 + 8 * k
        );
    }
    s + "xor %r8d, %r8d
xor %r9d, %r9d
L1:
mov %r8d, %edx
and $3, %edx
mov 0x1080(%rbx,%rdx,8), %rdi
mov (%rdi), %rax
call *8(%rax)
add %eax, %r9d
add $1, %r8d
dec %rcx
jnz L1
cmp $0, %rcx
mov %r9, 0xf00(%rbx)
mov %r8, 0xf08(%rbx)
jmp Lend
Lm0:
xor %eax, %eax
ret
Lm1:
mov 8(%rdi), %eax
imul 12(%rdi), %eax
add $1, %eax
ret
Lm2:
mov 8(%rdi), %eax
lea 3(%rax,%rax,2), %eax
ret
Lend:
"
}

const CALLCHAIN: &str = "xor %r8d, %r8d
xor %r9d, %r9d
L1:
call Lf
add %rax, %r9
add $1, %r8d
dec %rcx
jnz L1
cmp $0, %rcx
mov %r9, 0xf00(%rbx)
mov %r8, 0xf08(%rbx)
jmp Lend
Lf:
push %rbx
push %rsi
sub $0x28, %rsp
mov %r8d, %esi
and $7, %esi
mov %esi, 0x20(%rsp)
mov %esi, %edx
call Lg
add 0x20(%rsp), %eax
lea (%rax,%rsi,2), %eax
add $0x28, %rsp
pop %rsi
pop %rbx
ret
Lg:
mov 0x400(%rbx,%rdx,4), %eax
mov 0x420(%rbx,%rdx,4), %r10d
xor %r10d, %eax
add %edx, %eax
and $0xffff, %eax
ret
Lend:
";

const STACKARGS: &str = "xor %r8d, %r8d
xor %r9d, %r9d
xor %r10d, %r10d
L1:
mov %r8d, %eax
and $0xff, %eax
push %rax
push %r8
call Lrt1
add $16, %rsp
add %eax, %r9d
push %r9
push %rax
call Lrt2
add $16, %rsp
add %eax, %r10d
add $1, %r8d
dec %rcx
jnz L1
cmp $0, %rcx
mov %r9, 0xf00(%rbx)
mov %r10, 0xf08(%rbx)
jmp Lend
Lrt1:
push %rbp
mov %rsp, %rbp
mov 16(%rbp), %eax
add 24(%rbp), %eax
lea 7(%rax,%rax,2), %eax
pop %rbp
ret
Lrt2:
push %rbp
mov %rsp, %rbp
mov 16(%rbp), %eax
xor 24(%rbp), %eax
and $0xff, %eax
add 0x400(%rbx,%rax,4), %eax
pop %rbp
ret
Lend:
";

/// A bytecode interpreter: 16 opcodes at 0x200 (handler 3 every fourth, so an iteration is four
/// dispatches), handler pointers at 0x1000, the pointer wrapped by handler 3.
const SWITCH: &str = "lea Lh0(%rip), %rax
mov %rax, 0x1000(%rbx)
lea Lh1(%rip), %rax
mov %rax, 0x1008(%rbx)
lea Lh2(%rip), %rax
mov %rax, 0x1010(%rbx)
lea Lh3(%rip), %rax
mov %rax, 0x1018(%rbx)
lea 0x1000(%rbx), %rdx
lea 0x200(%rbx), %rsi
xor %r9d, %r9d
mov $1, %r10d
Ld:
movzbl (%rsi), %eax
inc %rsi
jmp *(%rdx,%rax,8)
Lh0:
add $3, %r9
jmp Ld
Lh1:
xor %r9, %r10
add $1, %r10
jmp Ld
Lh2:
add %r10, %r9
ror $3, %r9
jmp Ld
Lh3:
sub %rbx, %rsi
and $0x20f, %esi
add %rbx, %rsi
dec %rcx
jnz Ld
cmp $0, %rcx
mov %r9, 0xf00(%rbx)
mov %r10, 0xf08(%rbx)
";

/// A diamond on a signed byte compare whose arms read its CF (adc, sbb, setb, cmovb) in other
/// blocks; the join keeps CF (inc).
const INTDIAMOND: &str = "xor %r8d, %r8d
xor %r9d, %r9d
xor %r10d, %r10d
L1:
mov %r8d, %eax
and $0xff, %eax
movzbl 0x400(%rbx,%rax), %edx
movzbl 0x500(%rbx,%rax), %r11d
cmp %r11b, %dl
jg Lthen
cmovb %r11d, %edx
sbb $0, %r10d
add %edx, %r9d
jmp Ljoin
Lthen:
adc %edx, %r9d
setb %al
movzbl %al, %eax
add %eax, %r10d
Ljoin:
inc %r8d
dec %rcx
jnz L1
cmp $0, %rcx
mov %r9, 0xf00(%rbx)
mov %r10, 0xf08(%rbx)
";

/// Woof's software renderer (the Doom source port, open source; translated code 47.5 % of
/// its samples, hot opcodes 83, 88 and 0F in M-XC2), its R_DrawColumn and R_DrawSpan inner loops
/// in 64-bit code with 32-bit arithmetic: per iteration an 8-pixel column (frac >> 16 & 127 into a
/// 128-byte texture column at 0x400, through the colormap at 0x800, a byte store every 64 bytes
/// into 0..0x240) and an 8-pixel span (a 32x32 flat at 0x400 indexed by both fracs, through the
/// colormap, byte stores at 0xc00..0xe00). Woof itself is 32-bit code, which tier 2 does not
/// compile yet.
const WOOF_DRAW: &str = "xor %r11d, %r11d
xor %r12d, %r12d
lea 0x400(%rbx), %rsi
lea 0x800(%rbx), %r8
L1:
mov %ecx, %edi
and $63, %edi
add %rbx, %rdi
mov %ecx, %edx
shl $12, %edx
mov $8, %r10d
Lcol:
mov %edx, %eax
shr $16, %eax
and $127, %eax
movzbl (%rsi,%rax), %eax
movzbl (%r8,%rax), %eax
mov %al, (%rdi)
add $64, %rdi
add $0x3800, %edx
sub $1, %r10d
jnz Lcol
mov %ecx, %edi
shl $3, %edi
and $0x1f8, %edi
lea 0xc00(%rbx,%rdi), %rdi
mov $8, %r10d
Lspan:
mov %r12d, %eax
shr $11, %eax
and $0x3e0, %eax
mov %r11d, %edx
shr $16, %edx
and $31, %edx
add %edx, %eax
movzbl (%rsi,%rax), %eax
movzbl (%r8,%rax), %eax
mov %al, (%rdi)
inc %rdi
add $0x6100, %r11d
add $0x2300, %r12d
sub $1, %r10d
jnz Lspan
dec %rcx
jnz L1
cmp $0, %rcx
mov %r11, 0xf00(%rbx)
mov %r12, 0xf08(%rbx)
";

/// Two float4 streams at 0x2000 and 0x2400 (64 vectors, wrapped), a constant at 0x2800,
/// results to 0xc00.
const SSE_STREAM: &str = "movups 0x2800(%rbx), %xmm3
xorps %xmm4, %xmm4
xorps %xmm5, %xmm5
xor %r8d, %r8d
L1:
movups 0x2000(%rbx,%r8), %xmm0
movups 0x2400(%rbx,%r8), %xmm1
mulps %xmm1, %xmm0
addps %xmm3, %xmm0
shufps $0x1b, %xmm0, %xmm0
addps %xmm0, %xmm4
movss 0x2400(%rbx,%r8), %xmm2
addss %xmm2, %xmm5
movups %xmm0, 0xc00(%rbx,%r8)
add $16, %r8
and $0x3f0, %r8
dec %rcx
jnz L1
cmp $0, %rcx
movups %xmm4, 0xf00(%rbx)
movss %xmm5, 0xf10(%rbx)
";

/// tests/i386_jit.rs x87_bench's kernels in 64-bit code: a 3x4 float matrix at RBX, a vertex at
/// RSI (RBX + 0x400), outputs at RDI (RBX + 0x800), control word 0x27f at 0x3f0; the output
/// `acc` is added to R9 each iteration.
fn x87(body: &str, acc: u32) -> String {
    format!(
        "lea 0x400(%rbx), %rsi\nlea 0x800(%rbx), %rdi\nxor %r9d, %r9d\nfldcw 0x3f0(%rbx)\nL1:\n\
         {}\nadd {acc:#x}(%rdi), %r9\ndec %rcx\njnz L1\ncmp $0, %rcx\nmov %r9, 0xf00(%rbx)\n",
        body.replace("; ", "\n")
    )
}

fn x87_row(r: u32) -> String {
    format!(
        "flds (%rsi); fmuls {a}(%rbx); flds 4(%rsi); fmuls {b}(%rbx); faddp; \
         flds 8(%rsi); fmuls {c}(%rbx); faddp; fadds {d}(%rbx); fstps {o}(%rdi)",
        a = 16 * r,
        b = 16 * r + 4,
        c = 16 * r + 8,
        d = 16 * r + 12,
        o = 4 * r
    )
}

/// The kernels: (name, AT&T source between _p and _e, initial data area of DATA_LEN bytes).
pub fn kernels() -> Vec<(&'static str, String, Vec<u8>)> {
    let mut int = vec![0u8; DATA_LEN];
    let mut rng = Rng(0x0001_0001);
    for b in &mut int[0x400..0xc00] {
        *b = rng.u64() as u8;
    }
    int[0x200..0x210].copy_from_slice(&[0, 1, 2, 3, 1, 0, 2, 3, 2, 1, 0, 3, 0, 2, 1, 3]);
    for k in 0..4 {
        let o = 0x1100 + 0x20 * k;
        int[o + 8..o + 12].copy_from_slice(&(3 + 5 * k as u32).to_le_bytes());
        int[o + 12..o + 16].copy_from_slice(&(7 + 2 * k as u32).to_le_bytes());
    }
    let mut sse = int.clone();
    for k in 0..0x200 {
        let v = 0.5 + (k % 13) as f32 / 16.0;
        sse[0x2000 + 4 * k..0x2004 + 4 * k].copy_from_slice(&v.to_le_bytes());
    }
    for (k, v) in [0.25f32, -0.5, 1.0, 0.125].iter().enumerate() {
        sse[0x2800 + 4 * k..0x2804 + 4 * k].copy_from_slice(&v.to_le_bytes());
    }
    let mut x = vec![0u8; DATA_LEN];
    for k in 0..12 {
        let v = 0.25 + k as f32 * 0.125;
        x[4 * k..4 * k + 4].copy_from_slice(&v.to_le_bytes());
    }
    for (k, v) in [1.5f32, -2.0, 0.75].iter().enumerate() {
        x[0x400 + 4 * k..0x404 + 4 * k].copy_from_slice(&v.to_le_bytes());
    }
    for k in 0..8 {
        let v = 1.0 + k as f64 / 3.0;
        x[0x40 + 8 * k..0x48 + 8 * k].copy_from_slice(&v.to_le_bytes());
    }
    x[0x3f0..0x3f2].copy_from_slice(&0x27fu16.to_le_bytes());
    let transform = format!("{}; {}; {}", x87_row(0), x87_row(1), x87_row(2));
    vec![
        ("vcall_mono", vcall(false), int.clone()),
        ("vcall_poly", vcall(true), int.clone()),
        ("callchain", CALLCHAIN.to_string(), int.clone()),
        ("stackargs", STACKARGS.to_string(), int.clone()),
        ("switch", SWITCH.to_string(), int.clone()),
        ("woof_draw", WOOF_DRAW.to_string(), int.clone()),
        ("intdiamond", INTDIAMOND.to_string(), int),
        ("sse_stream", SSE_STREAM.to_string(), sse),
        ("x87_transform", x87(&transform, 0), x.clone()),
        (
            "x87_accum",
            x87(
                "fldz; faddl 0x40(%rbx); faddl 0x48(%rbx); faddl 0x50(%rbx); faddl 0x58(%rbx); \
                 faddl 0x60(%rbx); faddl 0x68(%rbx); faddl 0x70(%rbx); faddl 0x78(%rbx); \
                 fstpl 0x10(%rdi)",
                0x10,
            ),
            x.clone(),
        ),
        (
            "x87_mix",
            x87(
                "fldl 0x40(%rbx); fld %st(0); fmul %st(1), %st; fxch %st(1); fmull 0x48(%rbx); \
                 faddp; fld %st(0); fchs; fabs; fmulp; fstl 0x18(%rdi); fstpl 0x20(%rdi)",
                0x20,
            ),
            x,
        ),
    ]
}

/// Loops whose region exits have live flags: the kernels above kill the flags
/// on their exit edges, so these check the flags the exit stubs and safe points write (lower.rs
/// materialize) against the interpreter. Data: [`flag_data`]; R12 = &CpuState::pending
/// ([`set_pending_ptr`]).
const FLAG_KERNELS: [(&str, &str); 5] = [
    // CF from an ADD carried through INC and DEC, read after the loop by ADC, SETC and JC
    (
        "carry_exit",
        "xor %r8d, %r8d\nxor %r9d, %r9d\nxor %r10d, %r10d\nL1:\nmovzbl %r8b, %edx\n\
         mov 0x400(%rbx,%rdx,8), %rax\nadd %rax, %r9\ninc %r8d\ndec %rcx\njnz L1\n\
         adc $0, %r10\nsetc %r11b\njc Lc\nmov $1, %r12d\njmp Ld\nLc:\nmov $2, %r12d\nLd:\n\
         mov %r9, 0xf00(%rbx)\nmov %r10, 0xf08(%rbx)\n",
    ),
    // CF from before the region (an ADD that carries), which the loop's DEC keeps
    (
        "carry_in",
        "xor %r8d, %r8d\nxor %r9d, %r9d\nmov 0x400(%rbx), %rax\nadd 0x408(%rbx), %rax\nL1:\n\
         movzbl %r8b, %edx\nlea 3(%r9,%rdx,2), %r9\nmov 0x400(%rbx,%rdx,8), %r10\n\
         lea 1(%r8), %r8d\ndec %rcx\njnz L1\nadc %r10, %r9\nsetc %r11b\n\
         mov %r9, 0xf00(%rbx)\nmov %r10, 0xf08(%rbx)\n",
    ),
    // ROR by 1 after the loop's SUB: CF and OF from the rotate (of alternating bits: OF is 1,
    // SUB's 0), ZF from SUB, CF and OF live at the exit
    (
        "ror_exit",
        "xor %r8d, %r8d\nxor %r9d, %r9d\nmov 0x410(%rbx), %rax\nL1:\nmovzbl %r8b, %edx\n\
         add 0x400(%rbx,%rdx,8), %r9\ninc %r8d\nsub $1, %rcx\nror $1, %rax\njnz L1\n\
         seto %r10b\nsetc %r11b\nadc $0, %r9\nmov %r9, 0xf00(%rbx)\nmov %rax, 0xf08(%rbx)\n",
    ),
    // CF of an ADD, kept by the next iteration's INC at the loop head and read by its ADC, and
    // a loop that stores PENDING_KICK (3) into its own CpuState::pending every 64 iterations
    // (table at 0x300): the region leaves at its head's safe point with the carry still in the
    // ADD's record, which the safe point writes in tier 1's form, and is entered again
    (
        "pending",
        "xor %r8d, %r8d\nxor %r9d, %r9d\nxor %r10d, %r10d\nmov 0x400(%rbx), %rax\n\
         add 0x408(%rbx), %rax\nL1:\ninc %r8d\nmovzbl %r8b, %edx\n\
         movzbl 0x300(%rbx,%rdx), %esi\nmov %sil, (%r12)\nadc $0, %r10\n\
         add 0x400(%rbx,%rdx,8), %r9\ndec %rcx\njnz L1\nadc $0, %r10\nsetc %r11b\n\
         mov %r9, 0xf00(%rbx)\nmov %r10, 0xf08(%rbx)\n",
    ),
    // 8- and 16-bit ALU ops whose source is their destination: the record
    // must keep the source, or CF and OF come out 0 (`add al,al` with AL = 0x80)
    (
        "narrow_self",
        "xor %r8d, %r8d\nxor %r9d, %r9d\nxor %r10d, %r10d\nL1:\nmovzbl %r8b, %edx\n\
         mov 0x400(%rbx,%rdx,8), %rax\nadd %al, %al\nseto %sil\nmovzbl %sil, %esi\n\
         add %rsi, %r9\nadd %ax, %ax\nsetc %sil\nmovzbl %sil, %esi\nadd %rsi, %r10\n\
         add %al, %al\nadc %dl, %dl\nseto %sil\nmovzbl %sil, %esi\nadd %rsi, %r10\n\
         movzbl %dl, %edx\nadd %rdx, %r9\ninc %r8d\ndec %rcx\njnz L1\n\
         mov %r9, 0xf00(%rbx)\nmov %r10, 0xf08(%rbx)\n",
    ),
];

/// The FLAG_KERNELS' data: random qwords at 0x400..0xc00, the first two summing with a carry,
/// the third alternating bits, and the pending table at 0x300 (3 at every index 63 mod 64).
fn flag_data() -> Vec<u8> {
    let mut d = vec![0u8; DATA_LEN];
    let mut rng = Rng(0x0002_0003);
    for b in &mut d[0x400..0xc00] {
        *b = rng.u64() as u8;
    }
    d[0x400..0x408].copy_from_slice(&0xffff_ffff_ffff_fff0u64.to_le_bytes());
    d[0x408..0x410].copy_from_slice(&0x20u64.to_le_bytes());
    d[0x410..0x418].copy_from_slice(&0x5555_5555_5555_5555u64.to_le_bytes());
    for k in (63..256).step_by(64) {
        d[0x300 + k] = 3;
    }
    d
}

/// R12 = the address of the run's CpuState::pending (the `pending` kernel stores there).
fn set_pending_ptr(c: &mut vmmate_x86::CpuState) {
    c.gpr[12] = &raw mut c.pending as u64;
}

fn assemble(asm: &str) -> Vec<u8> {
    testkit::assemble(&format!(".text\n_p:\n{asm}\n_e:\n"))
        .expect("assemble")
        .func("p")
        .to_vec()
}

fn case<'a>(name: &'a str, code: &'a [u8], data: &'a [u8], iters: u64) -> Case<'a> {
    let w = testkit::window();
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[1] = iters;
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    Case {
        name,
        code,
        data,
        snap: s,
        flag_mask: ARITH_FLAGS,
    }
}

/// FNV-1a over the GPRs (window addresses as offsets from the window, so runs in different
/// processes compare), the XMMs and the data area's pointer-free part.
fn digest(out: &(Snap, Vec<u8>)) -> String {
    let w = testkit::window();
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

/// Run one kernel: `XO1_KERNEL` (default vcall_mono), `XO1_ITERS` iterations (default 1000),
/// `XO1_MODE` jit or interp (default jit), the JIT under [`config_from_env`]. Prints
/// `xo1_bench <kernel> iters <n>: <digest>`, which must not depend on the executor or the
/// configuration. `XO1_KERNEL=list` prints `xo1_kernels <name> ...`. `XO1_HELPERS=1`: also the
/// helper profile (interpreter fallbacks by form). `XO1_COUNT=1` (JIT): blocks count their guest
/// instructions (`Config::count_insns`, different code) and the total is printed as
/// `xo1_bench guest insns: <n>`.
/// `XO1_PROFILE=1` (JIT): blocks carry cause tags (x86-emulator.md 10.46) and each block is
/// printed after the run as `xo1_block <guest offset> <host> <words> <word>:<cause>/<class> ...`,
/// with `xo1_anchor <host address of vmmate_x86::jit::helper_profile>` to place the test
/// binary's symbols (scripts/xo1-bench.py --causes). With `XO1_TIER2` set, the tier-2 stats
/// and log are printed; `XO1_T2_REPS=n` compiles every region n times ([`TIER2_COMPILE_REPS`],
/// scripts/xo1-bench.py --compile).
#[test]
#[ignore]
fn xo1_bench() {
    let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
    let name = env("XO1_KERNEL", "vcall_mono");
    let iters: u64 = env("XO1_ITERS", "1000").parse().expect("XO1_ITERS");
    let mode = match env("XO1_MODE", "jit").as_str() {
        "jit" => Mode::Jit,
        "interp" => Mode::Interp,
        m => panic!("XO1_MODE {m}: jit or interp"),
    };
    let ks = kernels();
    if name == "list" {
        let names: Vec<&str> = ks.iter().map(|k| k.0).collect();
        eprintln!("xo1_kernels {}", names.join(" "));
        return;
    }
    let Some((_, asm, data)) = ks.iter().find(|k| k.0 == name) else {
        let names: Vec<&str> = ks.iter().map(|k| k.0).collect();
        panic!("XO1_KERNEL {name}: one of {names:?}");
    };
    let code = assemble(asm);
    let count = env("XO1_COUNT", "0") == "1";
    let cfg = Config {
        count_insns: count,
        ..config_from_env()
    };
    let helpers = env("XO1_HELPERS", "0") == "1";
    let profile = env("XO1_PROFILE", "0") == "1" && mode == Mode::Jit;
    fault::install_guest_faults();
    let _g = testkit::lock();
    let case = case(&name, &code, data, iters);
    HELPER_PROFILE.store(helpers, Ordering::SeqCst);
    TIER2_COMPILE_REPS.store(
        env("XO1_T2_REPS", "1").parse().expect("XO1_T2_REPS"),
        Ordering::SeqCst,
    );
    let out = if profile {
        prof::set_wall_tags(Some(true));
        let shared = SharedJit::new(cfg);
        let mut emu = Emulator::with_shared(shared.clone());
        let out = testkit::run_emulated_on(&mut emu, true, &case, Mode::Jit, cfg, |_| {});
        let w = testkit::window();
        let j = shared.lock();
        let mut blocks = j.block_hosts();
        blocks.sort();
        for (rip, host, bytes) in blocks {
            let mut line = format!("xo1_block {:#x} {host:#x} {}", rip - w.code, bytes / 4);
            for &(word, c, k) in j.block_tags(rip).unwrap_or(&[]) {
                line += &format!(" {word}:{}/{}", prof::cause_name(c), prof::class_name(k));
            }
            eprintln!("{line}");
        }
        eprintln!("xo1_anchor {:#x}", helper_profile as fn() -> _ as usize);
        out
    } else {
        testkit::run_emulated(&case, mode, cfg)
    }
    .unwrap_or_else(|f| panic!("{name}: faulted: {f:?}"));
    if helpers {
        eprintln!("xo1_bench helpers: {:?}", helper_profile());
    }
    if count {
        eprintln!(
            "xo1_bench guest insns: {}",
            coverage::EXECUTED.load(Ordering::Relaxed)
        );
    }
    if cfg.tier2 != 0 {
        let s = tier2_stats();
        eprintln!("xo1_bench tier2: {s:?}");
        for l in tier2_log() {
            eprintln!("xo1_bench tier2 log: {l}");
        }
        // regions compile without the translation lock: it is held
        // for Jit::t2_prepare and Jit::t2_install only
        assert!(
            s.regions == 0 || s.lock_ns * 2 < s.compile_ns,
            "{name}: tier 2 held the translation lock {} ns of the {} ns compiling and installing took",
            s.lock_ns,
            s.compile_ns
        );
    }
    eprintln!("xo1_bench {name} iters {iters}: {}", digest(&out));
}

/// Every kernel at 37 iterations: the JIT (default, and with the four x87 switches) ends in the
/// interpreter's state, and the result depends on the iteration count (38 differs).
#[test]
fn xo1_kernels_match_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let x87_all = Config {
        x87_carry: true,
        x87_pe_sticky: true,
        x87_vcache: true,
        x87_screen_run: true,
        ..Config::default()
    };
    for (name, asm, data) in kernels() {
        let code = assemble(&asm);
        let run = |iters, mode, cfg| {
            testkit::run_emulated(&case(name, &code, &data, iters), mode, cfg)
                .unwrap_or_else(|f| panic!("{name} {mode:?}: faulted: {f:?}"))
        };
        let i = run(37, Mode::Interp, Config::default());
        for (what, cfg) in [("default", Config::default()), ("x87 switches", x87_all)] {
            let mut j = run(37, Mode::Jit, cfg);
            if name.starts_with("x87") {
                // the documented deviation (x86-emulator.md 10.19): the JIT's x87 arithmetic
                // adds its inexact flag to MXCSR.PE
                j.0.mxcsr = j.0.mxcsr & !0x20 | i.0.mxcsr & 0x20;
            }
            let d = testkit::diff(&i, &j, ARITH_FLAGS);
            assert!(
                d.is_empty(),
                "{name}: the JIT ({what}) differs from the interpreter:\n{d}"
            );
        }
        assert_ne!(
            digest(&i),
            digest(&run(38, Mode::Interp, Config::default())),
            "{name}: the result does not depend on the iteration count"
        );
    }
}

/// Tier 2 (XO1 prototype) against the interpreter: every kernel at 37 and 300 iterations with
/// 1, 2, 3 and 32 profiled iterations (few: the region misses paths, so its exits, guards and
/// screens run), and the integer and SSE kernels get a region.
#[test]
fn xo1_tier2_matches_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    for (name, asm, data) in kernels() {
        let code = assemble(&asm);
        let x87 = name.starts_with("x87");
        for iters in [37, 300] {
            let i = testkit::run_emulated(
                &case(name, &code, &data, iters),
                Mode::Interp,
                Config::default(),
            )
            .unwrap_or_else(|f| panic!("{name} interp: faulted: {f:?}"));
            for t2 in [1, 2, 3, 32] {
                let before = tier2_stats().regions;
                let cfg = Config {
                    tier2: t2,
                    ..Config::default()
                };
                let mut j = testkit::run_emulated(&case(name, &code, &data, iters), Mode::Jit, cfg)
                    .unwrap_or_else(|f| {
                        panic!("{name} tier 2 ({t2}): faulted: {f:?}\n{:#?}", tier2_log())
                    });
                if x87 {
                    j.0.mxcsr = j.0.mxcsr & !0x20 | i.0.mxcsr & 0x20;
                }
                let d = testkit::diff(&i, &j, ARITH_FLAGS);
                assert!(
                    d.is_empty(),
                    "{name} at {iters} iterations: tier 2 ({t2} profiled) differs from the interpreter:\n{d}\n{:#?}",
                    tier2_log()
                );
                if !x87 && t2 == 32 && iters == 300 {
                    assert!(
                        tier2_stats().regions > before,
                        "{name}: no region installed:\n{:#?}",
                        tier2_log()
                    );
                }
            }
        }
    }
}

/// Tier 2's exits to the region's own head go to the tier-1 head block, not back into the region:
/// sse_stream with a NaN in one input vector, so the SSE run at the head fails its NaN screen
/// every 64 iterations and tier 1 computes those iterations (before the fix the exit linked to
/// blocks[head], the region itself, and never ended).
#[test]
fn xo1_tier2_exits_at_head() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let (_, asm, mut data) = kernels().into_iter().find(|k| k.0 == "sse_stream").unwrap();
    data[0x2000 + 16 * 5 + 4..0x2000 + 16 * 5 + 8].copy_from_slice(&f32::NAN.to_le_bytes());
    let code = assemble(&asm);
    let iters = 300;
    let i = testkit::run_emulated(
        &case("sse_stream", &code, &data, iters),
        Mode::Interp,
        Config::default(),
    )
    .unwrap_or_else(|f| panic!("interp: faulted: {f:?}"));
    for t2 in [1, 32] {
        let before = tier2_stats().regions;
        let cfg = Config {
            tier2: t2,
            ..Config::default()
        };
        let j = testkit::run_emulated(&case("sse_stream", &code, &data, iters), Mode::Jit, cfg)
            .unwrap_or_else(|f| panic!("tier 2 ({t2}): faulted: {f:?}"));
        let d = testkit::diff(&i, &j, ARITH_FLAGS);
        assert!(
            d.is_empty(),
            "tier 2 ({t2}) differs from the interpreter:\n{d}\n{:#?}",
            tier2_log()
        );
        assert!(
            tier2_stats().regions > before,
            "no region:\n{:#?}",
            tier2_log()
        );
    }
}

/// `mov rsp, rsp` after a PUSH keeps RSP: tier 2 holds RSP as x15 plus the
/// PUSH's delta, and the MOV must copy that value, not x15 (RSP 8 too high from there on).
#[test]
fn xo1_tier2_mov_rsp_rsp() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let asm = "xor %r8d, %r8d\nxor %r10d, %r10d\nL1:\nlea 7(%r8), %rax\npush %rax\nmov %rsp, %rsp\n\
               pop %rdx\nadd %rdx, %r10\ninc %r8d\ndec %rcx\njnz L1\nmov %r10, 0xf08(%rbx)\n";
    let code = assemble(asm);
    let data = vec![0u8; DATA_LEN];
    let i = testkit::run_emulated(
        &case("mov_rsp_rsp", &code, &data, 300),
        Mode::Interp,
        Config::default(),
    )
    .unwrap_or_else(|f| panic!("interp: faulted: {f:?}"));
    for t2 in [1, 32] {
        let before = tier2_stats().regions;
        let cfg = Config {
            tier2: t2,
            ..Config::default()
        };
        let j = testkit::run_emulated(&case("mov_rsp_rsp", &code, &data, 300), Mode::Jit, cfg)
            .unwrap_or_else(|f| panic!("tier 2 ({t2}): faulted: {f:?}\n{:#?}", tier2_log()));
        let d = testkit::diff(&i, &j, ARITH_FLAGS);
        assert!(
            d.is_empty(),
            "tier 2 ({t2}) differs from the interpreter:\n{d}\n{:#?}",
            tier2_log()
        );
        assert!(
            tier2_stats().regions > before,
            "no region:\n{:#?}",
            tier2_log()
        );
    }
}

/// Tier 2 against the interpreter on loops whose immediates and displacements need more than
/// one AArch64 instruction (a LEA with a displacement beyond 24 bits into its own base, as
/// MurmurHash's `lea eax, [rax + rax*4 - 0x19ab949c]`; a large RSP adjustment).
#[test]
fn xo1_tier2_large_constants() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let asm = "xor %r8d, %r8d
xor %r10d, %r10d
mov %r8d, %eax
L1:
lea -0x19ab949c(%rax,%rax,4), %eax
lea 0x7654321(%r10), %r10
sub $0x2000000, %rsp
add %rax, %r10
add $0x2000000, %rsp
inc %r8d
dec %rcx
jnz L1
cmp $0, %rcx
mov %rax, 0xf00(%rbx)
mov %r10, 0xf08(%rbx)
";
    let code = assemble(asm);
    let data = vec![0u8; DATA_LEN];
    let i = testkit::run_emulated(
        &case("large", &code, &data, 300),
        Mode::Interp,
        Config::default(),
    )
    .unwrap_or_else(|f| panic!("interp: faulted: {f:?}"));
    for t2 in [1, 32] {
        let before = tier2_stats().regions;
        let cfg = Config {
            tier2: t2,
            ..Config::default()
        };
        let j = testkit::run_emulated(&case("large", &code, &data, 300), Mode::Jit, cfg)
            .unwrap_or_else(|f| panic!("tier 2 ({t2}): faulted: {f:?}"));
        let d = testkit::diff(&i, &j, ARITH_FLAGS);
        assert!(
            d.is_empty(),
            "tier 2 ({t2}) differs from the interpreter:\n{d}\n{:#?}",
            tier2_log()
        );
        assert!(
            tier2_stats().regions > before,
            "no region:\n{:#?}",
            tier2_log()
        );
    }
}

/// Tier 2 against the interpreter on the FLAG_KERNELS (flags live at the region's exits and at
/// its safe point): at 37 and 300 iterations with 1, 2, 3 and 32 profiled iterations, each
/// getting a region.
#[test]
fn xo1_tier2_live_flags() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let data = flag_data();
    for (name, asm) in FLAG_KERNELS {
        let code = assemble(asm);
        let run = |iters, mode, cfg| {
            testkit::run_emulated_with(&case(name, &code, &data, iters), mode, cfg, set_pending_ptr)
        };
        for iters in [37, 300] {
            let i = run(iters, Mode::Interp, Config::default())
                .unwrap_or_else(|f| panic!("{name} interp: faulted: {f:?}"));
            for t2 in [1, 2, 3, 32] {
                let before = tier2_stats().regions;
                let cfg = Config {
                    tier2: t2,
                    ..Config::default()
                };
                let j = run(iters, Mode::Jit, cfg).unwrap_or_else(|f| {
                    panic!("{name} tier 2 ({t2}): faulted: {f:?}\n{:#?}", tier2_log())
                });
                let d = testkit::diff(&i, &j, ARITH_FLAGS);
                assert!(
                    d.is_empty(),
                    "{name} at {iters} iterations: tier 2 ({t2} profiled) differs from the interpreter:\n{d}\n{:#?}",
                    tier2_log()
                );
                if iters == 300 {
                    assert!(
                        tier2_stats().regions > before,
                        "{name} ({t2} profiled): no region installed:\n{:#?}",
                        tier2_log()
                    );
                }
            }
        }
    }
}

/// A translation dropped after a region is compiled and before it is installed
/// ([`TIER2_TEST_HOOK`]: the code cache replaced, or the head's block invalidated) makes
/// Jit::t2_install refuse it (its epoch check: "translations changed while compiling"; the
/// tier-1 head check behind it is defence in depth, as with the epoch unchanged the head block
/// is too); the head is profiled again and its next region installed. Callchain against the
/// interpreter.
#[test]
fn xo1_tier2_install_refuses_after_drop() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let (name, asm, data) = kernels().into_iter().find(|k| k.0 == "callchain").unwrap();
    let code = assemble(&asm);
    let i = testkit::run_emulated(
        &case(name, &code, &data, 300),
        Mode::Interp,
        Config::default(),
    )
    .unwrap_or_else(|f| panic!("interp: faulted: {f:?}"));
    for drop in [1, 2] {
        let before = tier2_stats().refused;
        TIER2_TEST_HOOK.store(drop, Ordering::SeqCst);
        let cfg = Config {
            tier2: 32,
            ..Config::default()
        };
        let j = testkit::run_emulated(&case(name, &code, &data, 300), Mode::Jit, cfg);
        let hook = TIER2_TEST_HOOK.swap(0, Ordering::SeqCst);
        let log = tier2_log();
        let j = j.unwrap_or_else(|f| panic!("drop {drop}: faulted: {f:?}\n{log:#?}"));
        assert_eq!(hook, 0, "drop {drop}: no region was compiled:\n{log:#?}");
        let d = testkit::diff(&i, &j, ARITH_FLAGS);
        assert!(
            d.is_empty(),
            "drop {drop}: tier 2 differs from the interpreter:\n{d}\n{log:#?}"
        );
        let refusal = log.iter().rposition(|l| l.contains(": refused: "));
        assert!(
            tier2_stats().refused > before
                && refusal.is_some_and(|k| {
                    log[k].ends_with(": refused: translations changed while compiling")
                        && log[k..].iter().any(|l| l.contains(": installed at "))
                }),
            "drop {drop}: the region was not refused for the drop, then installed:\n{log:#?}"
        );
    }
}

/// [`xo1_tier2_second_thread`]'s second thread stops at its first guest access to the first
/// page of its data, which the test makes inaccessible before it starts ([`PARK_PAGE`]): the
/// fault waits for [`PARK_GO`], gives the page its access back and returns, so the access runs
/// again and the thread goes on where it stopped, inside its first iteration of the tier-1
/// loop. Other faults go to the handlers that were there before.
static PARK_PAGE: AtomicU64 = AtomicU64::new(0);
static PARK_LEN: AtomicU64 = AtomicU64::new(0);
static PARKED: AtomicBool = AtomicBool::new(false);
static PARK_GO: AtomicBool = AtomicBool::new(false);
static PARK_OLD: std::sync::OnceLock<[libc::sigaction; 2]> = std::sync::OnceLock::new();
const PARK_SIGNALS: [libc::c_int; 2] = [libc::SIGSEGV, libc::SIGBUS];

extern "C" fn park_on_fault(sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    #[cfg(target_os = "macos")]
    // SAFETY: the kernel's siginfo for this fault.
    let addr = unsafe { (*info).si_addr } as u64;
    #[cfg(not(target_os = "macos"))]
    // SAFETY: the kernel's siginfo for this fault.
    let addr = unsafe { (*info).si_addr() } as u64;
    let (page, len) = (
        PARK_PAGE.load(Ordering::SeqCst),
        PARK_LEN.load(Ordering::SeqCst),
    );
    if page != 0 && addr >= page && addr < page + len {
        PARKED.store(true, Ordering::SeqCst);
        let ms = libc::timespec {
            tv_sec: 0,
            tv_nsec: 1_000_000,
        };
        while !PARK_GO.load(Ordering::SeqCst) {
            // SAFETY: async-signal-safe.
            unsafe { libc::nanosleep(&ms, std::ptr::null_mut()) };
        }
        // SAFETY: the test's own page (async-signal-safe); the faulting access then runs again.
        unsafe {
            libc::mprotect(
                page as *mut libc::c_void,
                len as usize,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        };
        return;
    }
    call_previous(
        PARK_OLD.get().map(|o| o[usize::from(sig == libc::SIGBUS)]),
        sig,
        info,
        ctx,
    );
}

/// Put [`park_on_fault`] in front of the SIGSEGV and SIGBUS handlers (the emulator's, installed
/// by `fault::install_guest_faults`); the returned actions put them back.
fn park_install() -> [libc::sigaction; 2] {
    // SAFETY: process-wide handlers, the previous ones kept for chaining and restoring.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = park_on_fault as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
        libc::sigemptyset(&mut sa.sa_mask);
        let mut old: [libc::sigaction; 2] = std::mem::zeroed();
        for (o, &s) in old.iter_mut().zip(&PARK_SIGNALS) {
            libc::sigaction(s, &sa, o);
        }
        let _ = PARK_OLD.set(old);
        old
    }
}

/// Two threads run a loop on one translator while one of them profiles it and installs its
/// region, re-pointing the links the other loops through in tier 1: callchain and carry_exit
/// with a store of RCX (the iterations left) to 0xe80 in each iteration, the second thread on
/// its own copy of the data, each thread's result against tier 1's alone (which
/// xo1_kernels_match_interpreter and xo1_tier2_live_flags check against the interpreter,
/// without the store). The second thread stops in its first iteration ([`park_on_fault`]), so
/// the first one is the one that tiers up; its tier-up waits before it installs the region
/// ([`TIER2_TEST_HOOK`] 3) until a third thread has seen both: the second thread stopped and
/// the region compiled. The second thread goes on once the region is installed: every
/// iteration it has left then goes through the region (the head's links, table entry and
/// block are the region's from then on), and it enters it through the re-pointed links from
/// inside its tier-1 loop. Before the stop, a third thread waiting a
/// millisecond at a time let the thread that did not tier up run all of its 8 M iterations
/// first under load (FLK2: at load 24).
#[test]
fn xo1_tier2_second_thread() {
    const LEFT: u64 = 0xe80;
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    let iters = 8_000_000;
    // SAFETY: sysconf has no preconditions.
    let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let len = DATA_LEN.next_multiple_of(ps);
    let handlers = park_install();
    let callchain = kernels().into_iter().find(|k| k.0 == "callchain").unwrap();
    for (name, asm, data) in [
        ("callchain", callchain.1, callchain.2),
        ("carry_exit", FLAG_KERNELS[0].1.to_string(), flag_data()),
    ] {
        let asm = asm.replacen(
            "dec %rcx\njnz L1",
            "mov %rcx, 0xe80(%rbx)\ndec %rcx\njnz L1",
            1,
        );
        assert!(asm.contains("0xe80"), "{name}: no loop end to count at");
        let code = assemble(&asm);
        let end = w.code + code.len() as u64;
        // (also puts the code in the window, where both threads run it)
        let i = testkit::run_emulated(
            &case(name, &code, &data, iters),
            Mode::Jit,
            Config::default(),
        )
        .unwrap_or_else(|f| panic!("{name} tier 1: faulted: {f:?}"));
        for t2 in [1, 32] {
            let (before, attempts) = (tier2_stats().regions, tier2_stats().attempts);
            let cfg = Config {
                tier2: t2,
                ..Config::default()
            };
            let shared = SharedJit::new(cfg);
            // SAFETY: a fresh anonymous mapping, unmapped below.
            let base = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                )
            };
            assert_ne!(base, libc::MAP_FAILED, "{name}: no data mapping");
            let base = base as u64;
            // SAFETY: DATA_LEN bytes into our own mapping.
            unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), base as *mut u8, DATA_LEN) };
            let mut snap = case(name, &code, &data, iters).snap;
            snap.gpr[3] = base;
            snap.gpr[4] = base + 0x8000;
            // the page with the kernels' data (0x400-0xf08, RCX at 0xe80); the stack is above
            PARK_PAGE.store(base, Ordering::SeqCst);
            PARK_LEN.store(ps as u64, Ordering::SeqCst);
            PARKED.store(false, Ordering::SeqCst);
            PARK_GO.store(false, Ordering::SeqCst);
            // SAFETY: our own mapping's first page.
            let r = unsafe { libc::mprotect(base as *mut libc::c_void, ps, libc::PROT_NONE) };
            assert_eq!(r, 0, "{name}: the data page stays accessible");
            let start = std::sync::Barrier::new(2);
            let ended = std::sync::atomic::AtomicBool::new(false);
            // SAFETY: the window's data area, which no run uses now.
            unsafe { std::ptr::write_volatile((w.data + LEFT) as *mut u64, 0) };
            TIER2_TEST_HOOK.store(3, Ordering::SeqCst);
            let (j, (exit, mut b), seen) = std::thread::scope(|sc| {
                let second = sc.spawn(|| {
                    let mut emu = Emulator::with_shared(shared.clone());
                    emu.add_exit(end);
                    let mut cpu = Box::new(snap.to_cpu(w.code));
                    start.wait();
                    // SAFETY: the kernel's code is in the window and addresses only its data,
                    // our mapping, which outlives the run.
                    let exit = unsafe { emu.run(&mut cpu) };
                    (exit, Snap::from_cpu(&cpu))
                });
                let watch = sc.spawn(|| {
                    // SAFETY: the first thread's RCX qword in the window's data, which outlives
                    // the scope.
                    let first =
                        || unsafe { std::ptr::read_volatile((w.data + LEFT) as *const u64) };
                    let t = std::time::Instant::now();
                    let waiting = || !ended.load(Ordering::SeqCst) && t.elapsed().as_secs() < 600;
                    while !(PARKED.load(Ordering::SeqCst)
                        && first() != 0
                        && tier2_stats().attempts > attempts)
                        && waiting()
                    {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    // the first thread's RCX as it left its loop to tier up (it stores none
                    // until the region is installed: the hook holds it)
                    let left = first();
                    let parked = PARKED.load(Ordering::SeqCst);
                    TIER2_TEST_HOOK.store(0, Ordering::SeqCst);
                    while tier2_stats().regions == before && waiting() {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    let installed = tier2_stats().regions > before;
                    PARK_GO.store(true, Ordering::SeqCst);
                    (left, parked, installed)
                });
                let mut emu = Emulator::with_shared(shared.clone());
                start.wait();
                let j = testkit::run_emulated_on(
                    &mut emu,
                    false,
                    &case(name, &code, &data, iters),
                    Mode::Jit,
                    cfg,
                    |_| {},
                );
                ended.store(true, Ordering::SeqCst);
                (
                    j,
                    second.join().expect("second thread"),
                    watch.join().expect("watch"),
                )
            });
            PARK_PAGE.store(0, Ordering::SeqCst);
            let j = j.unwrap_or_else(|f| panic!("{name} tier 2 ({t2}): faulted: {f:?}"));
            let d = testkit::diff(&i, &j, ARITH_FLAGS);
            assert!(
                d.is_empty(),
                "{name} ({t2} profiled): the first thread differs from tier 1:\n{d}\n{:#?}",
                tier2_log()
            );
            assert!(
                matches!(exit, vmmate_x86::Exit::Boundary(a) if a == end),
                "{name} ({t2} profiled): the second thread ended with {exit:?}"
            );
            for r in &mut b.gpr {
                if (base..base + DATA_LEN as u64).contains(r) {
                    *r = *r - base + w.data;
                }
            }
            b.mxcsr |= testkit::NO_DE;
            // SAFETY: our own mapping, after the run.
            let out = unsafe { std::slice::from_raw_parts(base as *const u8, OUT) }.to_vec();
            let d = testkit::diff(&(i.0, i.1[..OUT].to_vec()), &(b, out), ARITH_FLAGS);
            assert!(
                d.is_empty(),
                "{name} ({t2} profiled): the second thread differs from tier 1:\n{d}\n{:#?}",
                tier2_log()
            );
            // the first thread had iterations left when it tiered up, and the second one was
            // stopped inside its first iteration when the region went in
            let (left, parked, installed) = seen;
            assert!(
                left > 1000 && parked && installed,
                "{name} ({t2} profiled): when the region was installed: the first thread's iterations left {left}, the second thread stopped in its first iteration {parked}, installed {installed}\n{:#?}",
                tier2_log()
            );
            // SAFETY: our own mapping, no run uses it any more.
            unsafe { libc::munmap(base as *mut libc::c_void, len) };
        }
    }
    for (o, &s) in handlers.iter().zip(&PARK_SIGNALS) {
        // SAFETY: the handlers park_install replaced.
        unsafe { libc::sigaction(s, o, std::ptr::null_mut()) };
    }
}

const REGION_FAULT_CHILD: &str = "XO1_TEST_REGION_FAULT_CHILD";

/// Loops that fault inside their region once the masks they load (a table at 0x1000, the entry
/// at the iteration mod 256) turn over: `load` loads from address 8 (RBX AND a mask, all
/// ones until then); `smc` stores into its own code (RDI AND a mask, zero until then) and
/// ends its loop there too (RCX AND NOT the mask), so a run that goes on after the store ends.
/// Each iteration stores RCX to 0xe80. The mask's value until it turns over is returned.
fn region_fault_kernel(which: &str) -> (&'static str, u64) {
    match which {
        "load" => (
            "xor %r8d, %r8d\nxor %r9d, %r9d\nL1:\nmovzbl %r8b, %edx\n\
             mov 0x1000(%rbx,%rdx,8), %rsi\nand %rbx, %rsi\nadd 8(%rsi), %r9\ninc %r8d\n\
             mov %rcx, 0xe80(%rbx)\ndec %rcx\njnz L1\ncmp $0, %rcx\nmov %r9, 0xf00(%rbx)\n",
            u64::MAX,
        ),
        _ => (
            "xor %r8d, %r8d\nlea L1(%rip), %rdi\nlea 0xe00(%rbx), %r10\nmov $0x90, %r11d\nL1:\n\
             movzbl %r8b, %edx\nmov 0x1000(%rbx,%rdx,8), %rsi\nmov %rdi, %rax\n\
             and %rsi, %rax\nnot %rsi\nand %rsi, %rcx\nand %r10, %rsi\nor %rax, %rsi\n\
             mov %r11b, (%rsi)\ninc %r8d\nmov %rcx, 0xe80(%rbx)\ndec %rcx\njg L1\ncmp $0, %rcx\n",
            0,
        ),
    }
}

/// The guest fault [`seen_on_fault`] waits for: its address range, and whether it came.
static SEEN_LO: AtomicU64 = AtomicU64::new(0);
static SEEN_HI: AtomicU64 = AtomicU64::new(0);
static SEEN: AtomicBool = AtomicBool::new(false);
static SEEN_OLD: std::sync::OnceLock<[libc::sigaction; 2]> = std::sync::OnceLock::new();

/// Installed after the emulator's handlers: notes a fault at [SEEN_LO, SEEN_HI) and passes
/// every fault on to the handler that was there before (the emulator's), as the kernel would.
extern "C" fn seen_on_fault(sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    #[cfg(target_os = "macos")]
    // SAFETY: the kernel's siginfo for this fault.
    let addr = unsafe { (*info).si_addr } as u64;
    #[cfg(not(target_os = "macos"))]
    // SAFETY: the kernel's siginfo for this fault.
    let addr = unsafe { (*info).si_addr() } as u64;
    if (SEEN_LO.load(Ordering::SeqCst)..SEEN_HI.load(Ordering::SeqCst)).contains(&addr) {
        SEEN.store(true, Ordering::SeqCst);
    }
    call_previous(
        SEEN_OLD.get().map(|o| o[usize::from(sig == libc::SIGBUS)]),
        sig,
        info,
        ctx,
    );
}

/// Call `old`, the action a test's handler replaced, for this signal as the kernel would; with
/// none, put the default action back (the fault repeats and ends the process).
fn call_previous(
    old: Option<libc::sigaction>,
    sig: libc::c_int,
    info: *mut libc::siginfo_t,
    ctx: *mut libc::c_void,
) {
    match old {
        Some(o) if o.sa_sigaction > libc::SIG_IGN => {
            if o.sa_flags & libc::SA_SIGINFO != 0 {
                // SAFETY: the previous SA_SIGINFO handler of `sig`, called as the kernel would.
                let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                    unsafe { std::mem::transmute(o.sa_sigaction) };
                f(sig, info, ctx);
            } else {
                // SAFETY: the previous plain handler of `sig`.
                let f: extern "C" fn(libc::c_int) = unsafe { std::mem::transmute(o.sa_sigaction) };
                f(sig);
            }
        }
        // SAFETY: async-signal-safe.
        _ => unsafe {
            libc::signal(sig, libc::SIG_DFL);
        },
    }
}

/// The child side of the region fault tests (this binary again, with REGION_FAULT_CHILD set
/// to `which`): region_fault_kernel's `load` or `smc` loop, its masks turned over by
/// another thread once the region runs (its RCX store seen after the install). With `dropped_`
/// first, that thread holds the translation lock while it turns them over, waits until the loop
/// faults in the region ([`seen_on_fault`]: the fault then waits for the lock in the emulator's
/// handler, which maps a fault in generated code under it), drops the region by replacing the
/// code cache and lets the fault go on. The region's code stays mapped and its records stay
/// (Jit::t2_deopt_at); the cache replace's kick comes too late to take the loop out of the
/// region before the fault (FLK2: turned over without the lock, the masks raced it).
fn region_fault_child(which: &str) {
    testkit::quiet_crash_reports();
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    let dropped = which.strip_prefix("dropped_");
    let (asm, normal) = region_fault_kernel(dropped.unwrap_or(which));
    let code = assemble(asm);
    if dropped.is_some() {
        let (lo, hi) = match dropped {
            Some("load") => (8, 16),
            _ => (w.code & !0xfff, (w.code & !0xfff) + 0x1000),
        };
        SEEN_LO.store(lo, Ordering::SeqCst);
        SEEN_HI.store(hi, Ordering::SeqCst);
        // SAFETY: process-wide handlers, the emulator's kept to be called first.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = seen_on_fault as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
            libc::sigemptyset(&mut sa.sa_mask);
            let mut old: [libc::sigaction; 2] = std::mem::zeroed();
            for (o, &s) in old.iter_mut().zip(&PARK_SIGNALS) {
                libc::sigaction(s, &sa, o);
            }
            let _ = SEEN_OLD.set(old);
        }
    }
    let mut data = vec![0u8; DATA_LEN];
    for k in 0..256 {
        data[0x1000 + 8 * k..0x1008 + 8 * k].copy_from_slice(&normal.to_le_bytes());
    }
    let cfg = Config {
        tier2: 32,
        ..Config::default()
    };
    let shared = SharedJit::new(cfg);
    let before = tier2_stats().regions;
    let ended = std::sync::atomic::AtomicBool::new(false);
    let r = std::thread::scope(|sc| {
        sc.spawn(|| {
            // SAFETY: a qword of the window's data area, which the run writes.
            let left = || unsafe { std::ptr::read_volatile((w.data + 0xe80) as *const u64) };
            let t = std::time::Instant::now();
            let waiting = || !ended.load(Ordering::SeqCst) && t.elapsed().as_secs() < 120;
            while tier2_stats().regions == before && waiting() {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let seen = left();
            while left() == seen && waiting() {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let held = dropped.is_some().then(|| shared.lock());
            let masks = (w.data + 0x1000) as *mut u64;
            for k in 0..256 {
                // SAFETY: the mask table in the window's data area, which the run reads.
                unsafe { std::ptr::write_volatile(masks.add(k), !normal) };
            }
            if let Some(mut j) = held {
                while !SEEN.load(Ordering::SeqCst) && waiting() {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                replace_cache_now(&mut j);
                drop(j);
                assert!(
                    SEEN.load(Ordering::SeqCst),
                    "{which}: the loop did not fault in the region while the lock was held"
                );
            }
        });
        let mut emu = Emulator::with_shared(shared.clone());
        let r = testkit::run_emulated_on(
            &mut emu,
            true,
            &case(which, &code, &data, 1 << 40),
            Mode::Jit,
            cfg,
            |_| {},
        );
        ended.store(true, Ordering::SeqCst);
        r
    });
    let st = testkit::last_state();
    let t2 = tier2_stats();
    match r {
        Err(f) => {
            // SAFETY: a guest instruction of the window's code (the faulting one).
            let at = unsafe { std::ptr::read_unaligned(st.rip as *const [u8; 4]) };
            println!(
                "child: the run returned Err({f:?}) at {} addr {:#x} rsp +{:#x} deopts {}",
                at.iter().map(|b| format!("{b:02x}")).collect::<String>(),
                st.fault_addr,
                st.gpr[4] - (w.data + 0x8000),
                t2.deopts
            )
        }
        Ok(o) => {
            // SAFETY: L1's first byte in the window's code (RDI = L1).
            let b = unsafe { std::ptr::read_volatile(st.gpr[7] as *const u8) };
            println!(
                "child: the run returned Ok({}) byte {b:#x} rcx {:#x} smc_deopts {}",
                digest(&o),
                st.gpr[1],
                t2.smc_deopts
            )
        }
    }
}

/// Run test in a child process on region_fault_child(which); returns its output after
/// checking it ended normally with the run's result line.
fn region_child(test: &str, which: &str) -> String {
    let out = std::process::Command::new(std::env::current_exe().expect("exe"))
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(REGION_FAULT_CHILD, which)
        .output()
        .expect("child");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("child: the run returned"),
        "{which}: the child failed ({}): {stdout}{stderr}",
        out.status
    );
    stdout
}

/// A guest fault inside a region (live, or dropped by another thread while this one loops in
/// it) is raised at its instruction through the access's deopt stub (design 10.1): the load
/// add 8(%rsi), %r9 from address 8, with RSP as at the loop's start.
fn expect_region_fault(test: &str, which: &str) {
    let out = region_child(test, which);
    assert!(
        out.contains("Err(PageFault) at 4c034e08 addr 0x8 rsp +0x0 deopts 1"),
        "{which}: not the fault at the load with tier 1's state: {out}"
    );
}

/// A write by a region to its own code that drops it (the region live, or dropped before by
/// another thread) leaves through the store's deopt stub; tier 1 runs the store again, which
/// lands (the NOP at L1), and the loop ends as the kernel says (RCX -1).
fn expect_region_smc(test: &str, which: &str) {
    let out = region_child(test, which);
    assert!(
        out.contains("byte 0x90 rcx 0xffffffffffffffff smc_deopts 1"),
        "{which}: the store did not land or the run went on: {out}"
    );
}

#[test]
fn xo1_tier2_fault_in_region() {
    match std::env::var(REGION_FAULT_CHILD) {
        Ok(which) => region_fault_child(&which),
        Err(_) => expect_region_fault("xo1_tier2_fault_in_region", "load"),
    }
}

#[test]
fn xo1_tier2_smc_in_region() {
    match std::env::var(REGION_FAULT_CHILD) {
        Ok(which) => region_fault_child(&which),
        Err(_) => expect_region_smc("xo1_tier2_smc_in_region", "smc"),
    }
}

/// The region's records outlive its drop (Jit::t2_deopt_at).
#[test]
fn xo1_tier2_fault_in_dropped_region() {
    match std::env::var(REGION_FAULT_CHILD) {
        Ok(which) => region_fault_child(&which),
        Err(_) => expect_region_fault("xo1_tier2_fault_in_dropped_region", "dropped_load"),
    }
}

#[test]
fn xo1_tier2_smc_in_dropped_region() {
    match std::env::var(REGION_FAULT_CHILD) {
        Ok(which) => region_fault_child(&which),
        Err(_) => expect_region_smc("xo1_tier2_smc_in_dropped_region", "dropped_smc"),
    }
}

/// The child side of the profile fault tests (PROFILE_FAULT_CHILD = `which`): a loop that
/// loads (`load`) or stores (`store`) through a table of pointers (at 0x1000, the entry at the
/// iteration), one entry of which, iteration 10's, points where the access faults: address 8,
/// or a mapped read-only page. Tier 2 profiles the loop from its second iteration on for 32, in
/// the interpreter, so iteration 10 runs in the profile. Before: the fault killed the process
/// (no handler can raise a fault in Rust code); now it is the run's Err(PageFault) at the
/// access, with the state at that iteration (FLK2). `load` also runs the loop with tier 2 off
/// first: the same fault, raised by tier 1, no profile window. `outside` then reads address 8
/// from Rust code after the windows have closed: that fault is not taken for the guest's.
fn profile_fault_child(which: &str) {
    testkit::quiet_crash_reports();
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    let (code, data, bad) = profile_fault_case(&w, which);
    let runs: &[(&str, u32)] = if which == "load" {
        &[("tier1", 0), ("profile", 32)]
    } else {
        &[("profile", 32)]
    };
    for &(name, tier2) in runs {
        profile_fault_run(which, name, tier2, &code, &data, bad);
    }
    if which == "outside" {
        println!("child: outside reads address 8");
        // SAFETY: none: the read faults, outside any window, and the fault ends the process.
        let v = unsafe { std::ptr::read_volatile(std::ptr::without_provenance::<u64>(8)) };
        println!("child: outside read {v}");
    }
}

/// The profile fault tests' loop (`store`: its store form; `movs`: a REP MOVSB of 64 bytes
/// from the entry, which the interpreter runs through memmove), its data, and the address its
/// iteration 10 faults at.
fn profile_fault_case(w: &testkit::Window, which: &str) -> (Vec<u8>, Vec<u8>, u64) {
    let store = which == "store";
    let code = assemble(if which == "movs" {
        "xor %r8d, %r8d\nL1:\nmovzbl %r8b, %edx\nmov 0x1000(%rbx,%rdx,8), %rsi\n\
         lea 0xd00(%rbx), %rdi\nmov %rcx, %r11\nmov $64, %ecx\nrep movsb\nmov %r11, %rcx\n\
         inc %r8d\ndec %rcx\njnz L1\n"
    } else if store {
        "xor %r8d, %r8d\nxor %r9d, %r9d\nL1:\nmovzbl %r8b, %edx\nmov 0x1000(%rbx,%rdx,8), %rsi\n\
         mov %r9, (%rsi)\ninc %r8d\ninc %r9\ndec %rcx\njnz L1\n"
    } else {
        "xor %r8d, %r8d\nxor %r9d, %r9d\nL1:\nmovzbl %r8b, %edx\nmov 0x1000(%rbx,%rdx,8), %rsi\n\
         add (%rsi), %r9\ninc %r8d\ninc %r9\ndec %rcx\njnz L1\n"
    });
    // SAFETY: a fresh anonymous page, read-only, kept for the process.
    let ro = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            0x4000,
            libc::PROT_READ,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(ro, libc::MAP_FAILED, "no read-only page");
    let bad = if store { ro as u64 + 0x40 } else { 8 };
    let mut data = vec![0u8; DATA_LEN];
    for k in 0..256u64 {
        let p = if k == 10 { bad } else { w.data + 0xe00 };
        data[0x1000 + 8 * k as usize..0x1008 + 8 * k as usize].copy_from_slice(&p.to_le_bytes());
    }
    (code, data, bad)
}

/// Run the profile fault loop 100 times with Config::tier2 = `tier2` and print how it ended.
fn profile_fault_run(which: &str, name: &str, tier2: u32, code: &[u8], data: &[u8], bad: u64) {
    let before = tier2_stats();
    let cfg = Config {
        tier2,
        ..Config::default()
    };
    let mut emu = Emulator::with_shared(SharedJit::new(cfg));
    let r = testkit::run_emulated_on(
        &mut emu,
        true,
        &case(which, code, data, 100),
        Mode::Jit,
        cfg,
        |_| {},
    );
    let st = testkit::last_state();
    let t2 = tier2_stats();
    // SAFETY: a guest instruction of the window's code (the faulting one).
    let at = unsafe { std::ptr::read_unaligned(st.rip as *const [u8; 3]) };
    println!(
        "child: {name} returned {:?} at {} addr {:#x} r8 {} info {} profile_faults {} regions {}",
        r.err(),
        at.iter().map(|b| format!("{b:02x}")).collect::<String>(),
        st.fault_addr.wrapping_sub(bad),
        st.gpr[8],
        st.fault_info,
        t2.profile_faults - before.profile_faults,
        t2.regions - before.regions
    );
}

const PROFILE_FAULT_CHILD: &str = "XO1_TEST_PROFILE_FAULT_CHILD";

/// The gate's forced tier 2 (VMMATE_X86_TIER2_FORCE, or the tier2 lever of
/// VMMATE_X86_LEVERS_FORCE): every Jit runs tier 2 whatever its Config says.
fn tier2_forced() -> bool {
    std::env::var_os("VMMATE_X86_TIER2_FORCE").is_some()
        || std::env::var("VMMATE_X86_LEVERS_FORCE")
            .is_ok_and(|v| v.split(',').any(|l| l.trim() == "tier2"))
}

/// Run test in a child process on profile_fault_child(which); its status and output.
fn profile_child(test: &str, which: &str) -> (std::process::ExitStatus, String) {
    let out = std::process::Command::new(std::env::current_exe().expect("exe"))
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(PROFILE_FAULT_CHILD, which)
        .output()
        .expect("child");
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    (out.status, text)
}

/// A guest load that faults while tier 2 profiles its loop (in the interpreter, outside
/// generated code) is the run's page fault at the load, with the state at its iteration, as
/// tier 1 raises it with tier 2 off (FLK2: it killed the process).
#[test]
fn xo1_tier2_fault_in_profile() {
    if let Ok(which) = std::env::var(PROFILE_FAULT_CHILD) {
        return profile_fault_child(&which);
    }
    let (status, out) = profile_child("xo1_tier2_fault_in_profile", "load");
    assert!(status.success(), "load: the child failed ({status}): {out}");
    // (the gate's forced tier 2 profiles the tier-1 arm too: the same fault and state, with its
    // profile's fault counted)
    let t1_faults = if tier2_forced() { 1 } else { 0 };
    for line in [
        format!(
            "child: tier1 returned Some(PageFault) at 4c030e addr 0x0 r8 10 info 0 profile_faults {t1_faults} regions 0"
        ),
        "child: profile returned Some(PageFault) at 4c030e addr 0x0 r8 10 info 0 profile_faults 1 regions 0".to_string(),
    ] {
        let line = line.as_str();
        assert!(out.contains(line), "load: no {line:?}: {out}");
    }
}

/// A guest store to a mapped read-only page while tier 2 profiles its loop: the run's page
/// fault at the store, a write (FLK2: it killed the process).
#[test]
fn xo1_tier2_store_fault_in_profile() {
    if let Ok(which) = std::env::var(PROFILE_FAULT_CHILD) {
        return profile_fault_child(&which);
    }
    let (status, out) = profile_child("xo1_tier2_store_fault_in_profile", "store");
    assert!(
        status.success(),
        "store: the child failed ({status}): {out}"
    );
    let line = "child: profile returned Some(PageFault) at 4c890e addr 0x0 r8 10 info 1 profile_faults 1 regions 0";
    assert!(out.contains(line), "store: no {line:?}: {out}");
}

/// A guest REP MOVSB whose source faults while tier 2 profiles its loop: the interpreter's
/// fast path copies with memmove, so the fault's pc is in the C library's text, which the
/// window takes as the interpreter's (the window's image check).
#[test]
fn xo1_tier2_rep_movs_fault_in_profile() {
    if let Ok(which) = std::env::var(PROFILE_FAULT_CHILD) {
        return profile_fault_child(&which);
    }
    let (status, out) = profile_child("xo1_tier2_rep_movs_fault_in_profile", "movs");
    assert!(status.success(), "movs: the child failed ({status}): {out}");
    let line = "child: profile returned Some(PageFault) at f3a44c addr 0x0 r8 10 info 0 profile_faults 1 regions 0";
    assert!(out.contains(line), "movs: no {line:?}: {out}");
}

/// A fault in Rust code outside a profile window, after one closed on a guest fault, is not
/// taken for a guest fault: it ends the process as before.
#[test]
fn xo1_tier2_fault_outside_profile_window() {
    if let Ok(which) = std::env::var(PROFILE_FAULT_CHILD) {
        return profile_fault_child(&which);
    }
    use std::os::unix::process::ExitStatusExt;
    let (status, out) = profile_child("xo1_tier2_fault_outside_profile_window", "outside");
    assert!(
        out.contains("profile_faults 1 regions 0")
            && out.contains("child: outside reads address 8"),
        "outside: the window did not close on its fault first: {out}"
    );
    assert!(
        matches!(status.signal(), Some(libc::SIGSEGV | libc::SIGBUS))
            && !out.contains("child: outside read "),
        "outside: the fault outside the window did not end the child ({status}): {out}"
    );
}

// ---- the profile window's own conditions ----

/// The faults the profile-window hook children (PROFILE_HOOK_CHILD) take on purpose:
/// [`skip_on_fault`], in front of the emulator's handlers, skips an armed fault's instruction
/// and records its pc and thread; an unarmed fault ends the child.
static SKIP_ARMED: AtomicBool = AtomicBool::new(false);
static SKIP_PC: AtomicU64 = AtomicU64::new(0);
static SKIP_TID: AtomicU64 = AtomicU64::new(0);
static SKIPS: AtomicU64 = AtomicU64::new(0);

extern "C" fn skip_on_fault(sig: libc::c_int, _: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    // SAFETY: the kernel's ucontext for this signal; atomics and pthread_self only.
    unsafe {
        if !SKIP_ARMED.swap(false, Ordering::SeqCst) {
            libc::signal(sig, libc::SIG_DFL);
            return;
        }
        #[cfg(target_os = "linux")]
        let pc = &mut (*(ctx as *mut libc::ucontext_t)).uc_mcontext.pc;
        #[cfg(target_os = "macos")]
        let pc = &mut (*(*(ctx as *mut libc::ucontext_t)).uc_mcontext).__ss.__pc;
        SKIP_PC.store(*pc, Ordering::SeqCst);
        SKIP_TID.store(libc::pthread_self() as u64, Ordering::SeqCst);
        SKIPS.fetch_add(1, Ordering::SeqCst);
        *pc += 4;
    }
}

/// What [`window_hook`] does in the first profiled instruction's window: 1, wait there until
/// [`foreign_thread`] has faulted; 2, call the fault page's load of address 8.
static HOOK_WHICH: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
static HOOK_FIRED: AtomicBool = AtomicBool::new(false);
static IN_HOOK: AtomicBool = AtomicBool::new(false);
static HOOK_RETURNED: AtomicBool = AtomicBool::new(false);
static FOREIGN_DONE: AtomicBool = AtomicBool::new(false);
/// The foreign thread's faulting load, and its pthread_t.
static FOREIGN_AT: AtomicU64 = AtomicU64::new(0);
static FOREIGN_TID: AtomicU64 = AtomicU64::new(0);
/// The load outside every image ([`fault_page`]).
static FAULT_PAGE: AtomicU64 = AtomicU64::new(0);
/// Allocations of the thread MALLOC_TID names (macOS: malloc_logger; 0: not counting).
static MALLOC_TID: AtomicU64 = AtomicU64::new(0);
static MALLOCS: AtomicU64 = AtomicU64::new(0);

/// Wait up to 10 s for `flag` (async-signal-safe: nanosleep).
fn wait_flag(flag: &AtomicBool) -> bool {
    let ms = libc::timespec {
        tv_sec: 0,
        tv_nsec: 1_000_000,
    };
    for _ in 0..10_000 {
        if flag.load(Ordering::SeqCst) {
            return true;
        }
        // SAFETY: async-signal-safe.
        unsafe { libc::nanosleep(&ms, std::ptr::null_mut()) };
    }
    false
}

fn window_hook() {
    if HOOK_FIRED.swap(true, Ordering::SeqCst) {
        return;
    }
    if HOOK_WHICH.load(Ordering::SeqCst) == 1 {
        IN_HOOK.store(true, Ordering::SeqCst);
        wait_flag(&FOREIGN_DONE);
    } else {
        SKIP_ARMED.store(true, Ordering::SeqCst);
        // SAFETY: fault_page's load: reads [x0] and returns; its fault is skipped.
        let load: extern "C" fn(u64) -> u64 =
            unsafe { std::mem::transmute(FAULT_PAGE.load(Ordering::SeqCst) as usize) };
        load(8);
    }
    HOOK_RETURNED.store(true, Ordering::SeqCst);
}

/// A thread the emulator does not know (no registry slot), started with pthread_create so
/// that no thread-local of this image is touched before its fault, which comes while another
/// thread is inside a profile window: a load of address 8, skipped by [`skip_on_fault`].
extern "C" fn foreign_thread(_: *mut libc::c_void) -> *mut libc::c_void {
    if !wait_flag(&IN_HOOK) {
        return std::ptr::null_mut();
    }
    // SAFETY: pthread_self; the load faults and is skipped (its result is not used).
    unsafe {
        FOREIGN_TID.store(libc::pthread_self() as u64, Ordering::SeqCst);
        MALLOC_TID.store(libc::pthread_self() as u64, Ordering::SeqCst);
        SKIP_ARMED.store(true, Ordering::SeqCst);
        let at: u64;
        std::arch::asm!(
            "adr {at}, 2f",
            "2:",
            "ldr {v}, [{p}]",
            at = out(reg) at,
            p = in(reg) 8u64,
            v = out(reg) _,
        );
        MALLOC_TID.store(0, Ordering::SeqCst);
        FOREIGN_AT.store(at, Ordering::SeqCst);
    }
    FOREIGN_DONE.store(true, Ordering::SeqCst);
    std::ptr::null_mut()
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    static mut malloc_logger: Option<unsafe extern "C" fn(u32, usize, usize, usize, usize, u32)>;
}

/// malloc_logger: count the allocations of the thread MALLOC_TID names.
#[cfg(target_os = "macos")]
unsafe extern "C" fn count_malloc(ty: u32, _: usize, _: usize, _: usize, _: usize, _: u32) {
    let t = MALLOC_TID.load(Ordering::Relaxed);
    // (MALLOC_LOG_TYPE_ALLOCATE)
    // SAFETY: pthread_self.
    if ty & 2 != 0 && t != 0 && t == unsafe { libc::pthread_self() } as u64 {
        MALLOCS.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[unsafe(naked)]
extern "C" fn load_x0() -> u64 {
    std::arch::naked_asm!("ldr x0, [x0]", "ret")
}

/// A copy of `ldr x0, [x0]; ret` outside every loaded image: on macOS a second mapping of the
/// test binary's page holding [`load_x0`] (executable pages must be signed), on Linux an
/// anonymous page.
fn fault_page() -> u64 {
    // SAFETY: fresh mappings, kept for the process.
    unsafe {
        #[cfg(target_os = "macos")]
        {
            let f = load_x0 as *const () as usize;
            let mut d: libc::Dl_info = std::mem::zeroed();
            assert_ne!(libc::dladdr(f as *const libc::c_void, &mut d), 0, "dladdr");
            let off = (f - d.dli_fbase as usize) & !0x3fff;
            let exe = std::ffi::CString::new(
                std::env::current_exe()
                    .expect("exe")
                    .into_os_string()
                    .into_encoded_bytes(),
            )
            .expect("path");
            let fd = libc::open(exe.as_ptr(), libc::O_RDONLY);
            assert!(fd >= 0, "open the test binary");
            let m = libc::mmap(
                std::ptr::null_mut(),
                0x8000,
                libc::PROT_READ | libc::PROT_EXEC,
                libc::MAP_PRIVATE,
                fd,
                off as libc::off_t,
            );
            libc::close(fd);
            assert_ne!(m, libc::MAP_FAILED, "no alias of the test binary's page");
            m as u64 + (f - d.dli_fbase as usize - off) as u64
        }
        #[cfg(target_os = "linux")]
        {
            unsafe extern "C" {
                fn __clear_cache(start: *mut libc::c_char, end: *mut libc::c_char);
            }
            let m = libc::mmap(
                std::ptr::null_mut(),
                0x4000,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            );
            assert_ne!(m, libc::MAP_FAILED, "no page");
            let w = m as *mut u32;
            w.write(0xf940_0000);
            w.add(1).write(0xd65f_03c0);
            assert_eq!(
                libc::mprotect(m, 0x4000, libc::PROT_READ | libc::PROT_EXEC),
                0,
                "mprotect"
            );
            __clear_cache(m.cast(), m.cast::<libc::c_char>().add(8));
            m as u64
        }
    }
}

const PROFILE_HOOK_CHILD: &str = "XO1_TEST_PROFILE_HOOK_CHILD";

/// The child side of the profile window's condition tests (PROFILE_HOOK_CHILD = `which`): the
/// `load` profile fault loop with [`window_hook`] in its first profiled instruction's window.
/// `foreign`: while that window is open, [`foreign_thread`] faults. `image`: the window's
/// own thread faults in [`fault_page`], outside the interpreter's code. Neither fault is the
/// guest's: each goes on to [`skip_on_fault`], and the loop's own fault at iteration 10 is still
/// the profile's.
fn profile_hook_child(which: &str) {
    testkit::quiet_crash_reports();
    // SAFETY: process-wide handlers, put in front before the emulator's, which chain to them.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = skip_on_fault as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
        libc::sigemptyset(&mut sa.sa_mask);
        for s in PARK_SIGNALS {
            libc::sigaction(s, &sa, std::ptr::null_mut());
        }
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    let (code, data, bad) = profile_fault_case(&w, "load");
    let mut t: libc::pthread_t = 0 as _;
    if which == "foreign" {
        HOOK_WHICH.store(1, Ordering::SeqCst);
        #[cfg(target_os = "macos")]
        // SAFETY: the logger only compares and counts.
        unsafe {
            (&raw mut malloc_logger).write(Some(count_malloc));
        }
        // SAFETY: a plain thread on foreign_thread, joined below.
        let e = unsafe {
            libc::pthread_create(
                &mut t,
                std::ptr::null(),
                foreign_thread,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(e, 0, "pthread_create");
    } else {
        HOOK_WHICH.store(2, Ordering::SeqCst);
        FAULT_PAGE.store(fault_page(), Ordering::SeqCst);
    }
    vmmate_x86::jit::PROFILE_STEP_HOOK.store(window_hook as fn() as usize, Ordering::SeqCst);
    profile_fault_run(which, "profile", 32, &code, &data, bad);
    vmmate_x86::jit::PROFILE_STEP_HOOK.store(0, Ordering::SeqCst);
    let (pc, tid) = (
        SKIP_PC.load(Ordering::SeqCst),
        SKIP_TID.load(Ordering::SeqCst),
    );
    if which == "foreign" {
        // SAFETY: the thread started above.
        unsafe { libc::pthread_join(t, std::ptr::null_mut()) };
        #[cfg(target_os = "macos")]
        // SAFETY: as above.
        unsafe {
            (&raw mut malloc_logger).write(None);
        }
        println!(
            "child: foreign skipped {} at its load {} on its thread {} mallocs {}",
            SKIPS.load(Ordering::SeqCst),
            pc != 0 && pc == FOREIGN_AT.load(Ordering::SeqCst),
            tid != 0 && tid == FOREIGN_TID.load(Ordering::SeqCst),
            MALLOCS.load(Ordering::SeqCst),
        );
    } else {
        println!(
            "child: image skipped {} at the page {} hook returned {}",
            SKIPS.load(Ordering::SeqCst),
            pc != 0 && pc == FAULT_PAGE.load(Ordering::SeqCst),
            HOOK_RETURNED.load(Ordering::SeqCst),
        );
    }
}

fn profile_hook(test: &str, which: &str) -> (std::process::ExitStatus, String) {
    let out = std::process::Command::new(std::env::current_exe().expect("exe"))
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(PROFILE_HOOK_CHILD, which)
        .output()
        .expect("child");
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    (out.status, text)
}

/// A fault of a thread the emulator does not know, while another thread is inside a profile
/// window, is not the window's: it goes on to the handler in front (here one that skips it),
/// and the window's thread ends its run as without it. The handler reads no thread-local for
/// it (macOS: a thread's first one makes dyld allocate, in a signal handler): no allocation
/// on that thread from the load to its return.
#[test]
fn xo1_tier2_foreign_fault_beside_profile_window() {
    if let Ok(which) = std::env::var(PROFILE_HOOK_CHILD) {
        return profile_hook_child(&which);
    }
    let (status, out) = profile_hook("xo1_tier2_foreign_fault_beside_profile_window", "foreign");
    assert!(
        status.success(),
        "foreign: the child failed ({status}): {out}"
    );
    for line in [
        "child: profile returned Some(PageFault) at 4c030e addr 0x0 r8 10 info 0 profile_faults 1 regions 0",
        "child: foreign skipped 1 at its load true on its thread true mallocs 0",
    ] {
        assert!(out.contains(line), "foreign: no {line:?}: {out}");
    }
}

// ---- a write to translated code by a thread that is not ours ----

const SMC_FOREIGN_CHILD: &str = "XO1_TEST_SMC_FOREIGN_CHILD";
/// The queue's size plus one (smc.rs FQ_N = 32): the last write finds it full.
const SMC_FOREIGN_FULL_PAGES: usize = 33;
/// The pages [`smc_foreign_writer`] writes to (the immediate of each page's `mov eax, 7`).
static FW_PAGES: [AtomicU64; SMC_FOREIGN_FULL_PAGES] =
    [const { AtomicU64::new(0) }; SMC_FOREIGN_FULL_PAGES];
static FW_N: AtomicU64 = AtomicU64::new(0);

/// A plain pthread (no thread-local of this image touched) that stores 9 into each page of
/// FW_PAGES, its allocations counted from its first store to its last.
extern "C" fn smc_foreign_writer(_: *mut libc::c_void) -> *mut libc::c_void {
    // SAFETY: pthread_self; each page is ours, mapped read-write and write-protected by smc.
    unsafe {
        MALLOC_TID.store(libc::pthread_self() as u64, Ordering::SeqCst);
        for p in FW_PAGES.iter().take(FW_N.load(Ordering::SeqCst) as usize) {
            std::ptr::write_volatile((p.load(Ordering::SeqCst) + 1) as *mut u8, 9);
        }
        MALLOC_TID.store(0, Ordering::SeqCst);
    }
    std::ptr::null_mut()
}

/// The child side of the foreign-write tests (SMC_FOREIGN_CHILD = `one` or `full`): pages of
/// `mov eax, 7; nop; nop` translated by this (ready) thread and write-protected by smc; then
/// [`smc_foreign_writer`] rewrites the immediate to 9 in each; then this thread runs each page
/// again. Prints what the parent checks.
fn smc_foreign_child(which: &str) {
    use vmmate_x86::jit::smc;
    use vmmate_x86::{CpuState, Exit};
    testkit::quiet_crash_reports();
    smc::enable();
    fault::install_guest_faults();
    let n = if which == "full" {
        SMC_FOREIGN_FULL_PAGES
    } else {
        1
    };
    let code: [u8; 7] = [0xb8, 7, 0, 0, 0, 0x90, 0x90];
    let pages: Vec<u64> = (0..n)
        .map(|_| {
            // SAFETY: a fresh anonymous mapping of our own, kept for the process.
            let m = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    0x4000,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                )
            };
            assert_ne!(m, libc::MAP_FAILED, "no page");
            // SAFETY: inside the mapping.
            unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), m as *mut u8, code.len()) };
            m as u64
        })
        .collect();
    let mut emu = Emulator::with_config(Mode::Jit, Config::default());
    for &p in &pages {
        emu.add_exit(p + code.len() as u64);
    }
    let mut stack = vec![0u64; 512];
    // one guest state for every run: the fault registry keeps its address (kicks write to it)
    let mut cpu = CpuState::new();
    let mut run = |cpu: &mut CpuState, p: u64| -> u64 {
        *cpu = CpuState::new();
        cpu.rip = p;
        cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 500;
        // SAFETY: the page's code and the stack are ours.
        let e = unsafe { emu.run(cpu) };
        assert_eq!(e, Exit::Boundary(p + code.len() as u64), "run at {p:#x}");
        cpu.gpr[0] & 0xffff_ffff
    };
    let first: Vec<u64> = pages.iter().map(|&p| run(&mut cpu, p)).collect();
    assert!(first.iter().all(|&a| a == 7), "first runs: {first:?}");
    let (faults0, drains0, full0) = (
        smc::FOREIGN_FAULTS.load(Ordering::SeqCst),
        smc::FOREIGN_DRAINS.load(Ordering::SeqCst),
        smc::FOREIGN_FULL.load(Ordering::SeqCst),
    );
    for (k, &p) in pages.iter().enumerate() {
        FW_PAGES[k].store(p, Ordering::SeqCst);
    }
    FW_N.store(n as u64, Ordering::SeqCst);
    #[cfg(target_os = "macos")]
    // SAFETY: the logger only compares and counts.
    unsafe {
        (&raw mut malloc_logger).write(Some(count_malloc));
    }
    let mut t: libc::pthread_t = 0 as _;
    // SAFETY: a plain thread on smc_foreign_writer, joined right away.
    unsafe {
        let e = libc::pthread_create(
            &mut t,
            std::ptr::null(),
            smc_foreign_writer,
            std::ptr::null_mut(),
        );
        assert_eq!(e, 0, "pthread_create");
        libc::pthread_join(t, std::ptr::null_mut());
    }
    #[cfg(target_os = "macos")]
    // SAFETY: as above.
    unsafe {
        (&raw mut malloc_logger).write(None);
    }
    // SAFETY: our pages (readable).
    let landed = pages
        .iter()
        .all(|&p| unsafe { *((p + 1) as *const u8) } == 9);
    let pending_before = smc::foreign_pending();
    let drains_before = smc::FOREIGN_DRAINS.load(Ordering::SeqCst) - drains0;
    let after: Vec<u64> = pages.iter().map(|&p| run(&mut cpu, p)).collect();
    fault::forget_cpu(&mut cpu);
    println!(
        "child: foreign {which} mallocs {} landed {landed} faults {} full {} pending {pending_before} drains {drains_before} then {} pending {} new code {}/{n}",
        MALLOCS.load(Ordering::SeqCst),
        smc::FOREIGN_FAULTS.load(Ordering::SeqCst) - faults0,
        smc::FOREIGN_FULL.load(Ordering::SeqCst) - full0,
        smc::FOREIGN_DRAINS.load(Ordering::SeqCst) - drains0,
        smc::foreign_pending(),
        after.iter().filter(|&&a| a == 9).count(),
    );
}

fn smc_foreign(test: &str, which: &str) -> (std::process::ExitStatus, String) {
    let out = std::process::Command::new(std::env::current_exe().expect("exe"))
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(SMC_FOREIGN_CHILD, which)
        // the path under test is off by default (an explicit 0 from outside shows the old one)
        .env(
            "VMMATE_X86_SMC_FOREIGN",
            std::env::var("VMMATE_X86_SMC_FOREIGN").unwrap_or_else(|_| "1".into()),
        )
        .output()
        .expect("child");
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    (out.status, text)
}

/// A thread that is not ours (a plain pthread: no thread-local of this image) writes to a page
/// of translated code: its handler allocates nothing (no thread-local storage created, no
/// translator lock taken), the write lands, the page's drop waits in the queue until a thread of
/// ours runs, and that thread then runs the new code, not the stale translation.
#[test]
fn xo1_smc_foreign_write() {
    if let Ok(which) = std::env::var(SMC_FOREIGN_CHILD) {
        return smc_foreign_child(&which);
    }
    let (status, out) = smc_foreign("xo1_smc_foreign_write", "one");
    assert!(status.success(), "one: the child failed ({status}): {out}");
    let line = "child: foreign one mallocs 0 landed true faults 1 full 0 pending true drains 0 then 1 pending false new code 1/1";
    assert!(out.contains(line), "one: no {line:?}: {out}");
}

/// As [`xo1_smc_foreign_write`] with one page more than the queue holds: the last write finds it
/// full, is still let through and lands, and the next drain drops every translation, so every
/// page's new code runs.
#[test]
fn xo1_smc_foreign_write_queue_full() {
    if let Ok(which) = std::env::var(SMC_FOREIGN_CHILD) {
        return smc_foreign_child(&which);
    }
    let (status, out) = smc_foreign("xo1_smc_foreign_write_queue_full", "full");
    assert!(status.success(), "full: the child failed ({status}): {out}");
    let line = format!(
        "child: foreign full mallocs 0 landed true faults {n} full 1 pending true drains 0 then 1 pending false new code {n}/{n}",
        n = SMC_FOREIGN_FULL_PAGES
    );
    assert!(out.contains(&line), "full: no {line:?}: {out}");
}

// ---- a thread that is not ours rewriting translated code in a loop ----

/// The page [`smc_foreign_looper`] rewrites, and its stop flag.
static FL_PAGE: AtomicU64 = AtomicU64::new(0);
static FL_STOP: AtomicBool = AtomicBool::new(false);
/// Iterations of the `long` child's guest loop.
const FL_LONG_ITERS: u64 = 2_000_000;
/// Runs of the `many` child.
const FL_MANY_RUNS: u64 = 300_000;

/// A plain pthread that rewrites the immediate of the page's `mov eax` until told to stop.
extern "C" fn smc_foreign_looper(_: *mut libc::c_void) -> *mut libc::c_void {
    let p = FL_PAGE.load(Ordering::SeqCst);
    let mut v = 0u8;
    while !FL_STOP.load(Ordering::Relaxed) {
        v = v.wrapping_add(1);
        // SAFETY: the child's page, mapped read-write (write-protected by smc at times).
        unsafe { std::ptr::write_volatile((p + 1) as *mut u8, v) };
    }
    std::ptr::null_mut()
}

/// The child side (SMC_FOREIGN_CHILD = `loop` or `long`), with execute checks on as under Wine:
/// `loop` runs `mov eax, imm; nop; nop` until a foreign step happened (at least 200 runs);
/// `long` runs `mov eax, imm; dec ecx; jnz` FL_LONG_ITERS times in one run. Both while
/// [`smc_foreign_looper`] rewrites the immediate.
fn smc_foreign_loop_child(which: &str) {
    use vmmate_x86::jit::{exec, smc};
    use vmmate_x86::{CpuState, Exit};
    testkit::quiet_crash_reports();
    smc::enable();
    fault::install_guest_faults();
    exec::test_set_enabled(true);
    let long = which == "long";
    let code: &[u8] = if long {
        &[0xb8, 7, 0, 0, 0, 0xff, 0xc9, 0x75, 0xf7]
    } else {
        &[0xb8, 7, 0, 0, 0, 0x90, 0x90]
    };
    // SAFETY: a fresh anonymous mapping of our own, kept for the process.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            0x4000,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED, "no page");
    let p = m as u64;
    // SAFETY: inside the mapping.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), m as *mut u8, code.len()) };
    let end = p + code.len() as u64;
    let shared = vmmate_x86::jit::SharedJit::new(Config::default());
    let mut emu = Emulator::with_shared(shared.clone());
    emu.add_exit(end);
    let mut stack = vec![0u64; 512];
    let mut stack2 = vec![0u64; 512];
    let mut cpu = CpuState::new();
    let mut run = |cpu: &mut CpuState, rcx: u64| {
        *cpu = CpuState::new();
        cpu.rip = p;
        cpu.gpr[1] = rcx;
        cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 500;
        // SAFETY: the page's code and the stack are ours.
        let e = unsafe { emu.run(cpu) };
        assert_eq!(e, Exit::Boundary(end), "run at {p:#x}");
    };
    run(&mut cpu, 1);
    let steps0 = smc::FOREIGN_STEPS.load(Ordering::SeqCst);
    let blocks0 = shared.lock().stats().blocks;
    FL_PAGE.store(p, Ordering::SeqCst);
    let mut t: libc::pthread_t = 0 as _;
    // SAFETY: a plain thread on smc_foreign_looper, stopped and joined below.
    let e = unsafe {
        libc::pthread_create(
            &mut t,
            std::ptr::null(),
            smc_foreign_looper,
            std::ptr::null_mut(),
        )
    };
    assert_eq!(e, 0, "pthread_create");
    let mut runs = 0u64;
    if long {
        run(&mut cpu, FL_LONG_ITERS);
        runs = 1;
    } else if which == "many" {
        while runs < FL_MANY_RUNS {
            run(&mut cpu, 1);
            runs += 1;
        }
    } else {
        // a fresh translator each run, as in smc_owners' translators_dropped_during_write_faults
        // (where this writer livelocked the runner): at least 300, then until a foreign step
        let t0 = std::time::Instant::now();
        while runs < 300
            || smc::FOREIGN_STEPS.load(Ordering::SeqCst) == steps0 && t0.elapsed().as_secs() < 30
        {
            let mut fresh = Emulator::with_config(Mode::Jit, Config::default());
            fresh.add_exit(end);
            let mut c = CpuState::new();
            c.rip = p;
            c.gpr[4] = stack2.as_mut_ptr() as u64 + 8 * 500;
            // SAFETY: the page's code and the stack are ours.
            let e = unsafe { fresh.run(&mut c) };
            assert_eq!(e, Exit::Boundary(end), "fresh run at {p:#x}");
            fault::forget_cpu(&mut c);
            runs += 1;
        }
    }
    FL_STOP.store(true, Ordering::SeqCst);
    // SAFETY: the thread created above.
    unsafe { libc::pthread_join(t, std::ptr::null_mut()) };
    let rcx = cpu.gpr[1];
    fault::forget_cpu(&mut cpu);
    let (blocks, (used, replaced)) = {
        let j = shared.lock();
        (j.stats().blocks - blocks0, j.cache_use())
    };
    println!(
        "child: foreign {which} runs {runs} rcx {rcx} steps {}",
        if smc::FOREIGN_STEPS.load(Ordering::SeqCst) > steps0 {
            "yes"
        } else {
            "no"
        }
    );
    println!(
        "child: {which} translations {blocks} cache bytes {used} replaced {replaced} interpreted {}",
        smc::FOREIGN_STEPS.load(Ordering::SeqCst) - steps0
    );
}

/// [`smc_foreign`] for the looping-writer children: the path on (whatever the parent's
/// environment), and the child killed after `secs` (a livelocked one never ends).
fn smc_foreign_bounded(test: &str, which: &str, secs: u64) -> (bool, String) {
    let mut child = std::process::Command::new(std::env::current_exe().expect("exe"))
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(SMC_FOREIGN_CHILD, which)
        .env("VMMATE_X86_SMC_FOREIGN", "1")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("child");
    let t = std::time::Instant::now();
    let timed_out = loop {
        if child.try_wait().expect("wait").is_some() {
            break false;
        }
        if t.elapsed().as_secs() >= secs {
            let _ = child.kill();
            break true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let out = child.wait_with_output().expect("output");
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    if timed_out {
        return (false, format!("timed out after {secs} s: {text}"));
    }
    (out.status.success(), text)
}

/// A thread that is not ours rewrites translated code without pause, with execute checks on
/// (Wine): each of its faults kicks the runner out of its fresh translation before it runs, and
/// every drain forgets the page's verification. The runner still gets through by the
/// interpreter (a foreign step); before this fix the step was lost at the verification
/// and the run never ended.
#[test]
fn xo1_smc_foreign_looping_writer_exec_checks() {
    if let Ok(which) = std::env::var(SMC_FOREIGN_CHILD) {
        return smc_foreign_loop_child(&which);
    }
    let (ok, out) = smc_foreign_bounded("xo1_smc_foreign_looping_writer_exec_checks", "loop", 60);
    assert!(ok, "loop: the child failed: {out}");
    assert!(
        out.contains("child: foreign loop") && out.contains("steps yes"),
        "loop: no foreign step: {out}"
    );
}

/// The same writer for long: a guest loop of FL_LONG_ITERS iterations in its page, then
/// FL_MANY_RUNS runs of one translator. Both end in the bound, and the translator's code space
/// stays in its first cache (a writer that kept the runner to a few
/// retranslations per instruction could use up the 32 caches; after a foreign step the runner
/// goes on in the interpreter while it stays in the page, FOREIGN_BURST).
#[test]
fn xo1_smc_foreign_looping_writer_long_run() {
    if let Ok(which) = std::env::var(SMC_FOREIGN_CHILD) {
        return smc_foreign_loop_child(&which);
    }
    for (which, done) in [
        ("long", "child: foreign long runs 1 rcx 0 ".to_string()),
        (
            "many",
            format!("child: foreign many runs {FL_MANY_RUNS} rcx 1 "),
        ),
    ] {
        let (ok, out) = smc_foreign_bounded("xo1_smc_foreign_looping_writer_long_run", which, 240);
        assert!(ok, "{which}: the child failed: {out}");
        assert!(out.contains(&done), "{which}: not done: {out}");
        let used = format!("child: {which} translations ");
        assert!(
            out.lines()
                .any(|l| l.starts_with(&used) && l.contains(" replaced 0 ")),
            "{which}: a code cache was replaced: {out}"
        );
    }
}

/// A fault inside a profile window whose pc is outside the interpreter's code (a host bug
/// beside it, a nested handler on the same stack) is not raised as the guest's page fault: it
/// goes on to the handler in front, and the window's instruction runs on.
#[test]
fn xo1_tier2_profile_window_fault_outside_the_image() {
    if let Ok(which) = std::env::var(PROFILE_HOOK_CHILD) {
        return profile_hook_child(&which);
    }
    let (status, out) = profile_hook("xo1_tier2_profile_window_fault_outside_the_image", "image");
    assert!(
        status.success(),
        "image: the child failed ({status}): {out}"
    );
    for line in [
        "child: profile returned Some(PageFault) at 4c030e addr 0x0 r8 10 info 0 profile_faults 1 regions 0",
        "child: image skipped 1 at the page true hook returned true",
    ] {
        assert!(out.contains(line), "image: no {line:?}: {out}");
    }
}

/// The page the precise-fault kernels fault on: data + 1 MiB (past DATA_LEN, inside the
/// window's data area), one host page.
fn guard_page() -> (u64, usize) {
    // SAFETY: sysconf has no preconditions.
    let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    (testkit::window().data + 0x10_0000, ps)
}

fn protect(on: bool) {
    let (g, ps) = guard_page();
    let prot = if on {
        libc::PROT_NONE
    } else {
        libc::PROT_READ | libc::PROT_WRITE
    };
    // SAFETY: a page of the test window's data area, which only these tests use.
    let r = unsafe { libc::mprotect(g as *mut libc::c_void, ps, prot) };
    assert_eq!(r, 0);
}

/// Loops that fault once, on guard_page, with flags (a CMP's, read by a SETA after the access)
/// live across the faulting instruction, and go on after it is mapped. The access is in a
/// callee the region inlines (RSP 8 below the loop's, the return address on the stack); the
/// flags are produced and consumed inside it, since 64-bit tier 1 takes them as dead across
/// CALL and RET (the Windows x64 ABI, translate.rs). load loads at RSI, which walks up into
/// the page; stack moves RSP down 64 bytes an iteration (mov %rdx, %rsp), so the callee's
/// store below its RSP (16 below RDX; the call's own push stays above the page) grows the
/// stack into it; push does the same with a PUSH, and call with the CALL's own push of its
/// return address.
fn precise_kernel(which: &str) -> (String, Snap) {
    let (g, ps) = guard_page();
    let w = testkit::window();
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    s.gpr[1] = 2100;
    let asm = match which {
        "load" => {
            s.gpr[6] = g - 8 * 2000;
            "xor %r8d, %r8d\nxor %r9d, %r9d\nL1:\ninc %r8\ncall LF\ntest %r10b, %r10b\n\
             jnz L1\njmp L9\nLF:\ncmp %r8, %rcx\nmov (%rsi), %rax\nseta %r10b\nlea (%r9,%rax), %r9\n\
             lea 8(%rsi), %rsi\nret\nL9:\n"
        }
        // review of the plan, (b): a CF that INC keeps (in host C in a region) read by an ADC
        // whose load faults
        "adc" => {
            s.gpr[6] = g - 8 * 2000;
            "xor %r8d, %r8d\nxor %r9d, %r9d\nL1:\ncmp %rcx, %r8\ninc %r8\nadc (%rsi), %r9\n\
             lea 8(%rsi), %rsi\ncmp %r8, %rcx\nja L1\n"
        }
        // (c): the first load of an SSE run (MOVUPS: no alignment exit) faults while the carry
        // is in host C
        "sse" => {
            s.gpr[6] = g - 16 * 2000;
            "xor %r8d, %r8d\nxor %r9d, %r9d\nL1:\ncmp %rcx, %r8\ninc %r8\nmovups (%rsi), %xmm0\n\
             addps %xmm0, %xmm1\nadc $0, %r9\nlea 16(%rsi), %rsi\ncmp %r8, %rcx\nja L1\n"
        }
        "push" => {
            s.gpr[2] = g + ps as u64 + 8 + 64 * 2000;
            "xor %r8d, %r8d\nL1:\nlea -64(%rdx), %rdx\nmov %rdx, %rsp\ninc %r8\ncall LF\n\
             test %r10b, %r10b\njnz L1\njmp L9\nLF:\ncmp %r8, %rcx\npush %r8\nseta %r10b\n\
             pop %rax\nadd %rax, %r9\nret\nL9:\n"
        }
        "call" => {
            s.gpr[2] = g + ps as u64 + 64 * 2000;
            "xor %r8d, %r8d\nL1:\nlea -64(%rdx), %rdx\nmov %rdx, %rsp\ninc %r8\ncall LF\n\
             cmp %r8, %rcx\nja L1\njmp L9\nLF:\nmov %r8, %rax\nadd %rax, %r9\nret\nL9:\n"
        }
        _ => {
            s.gpr[2] = g + ps as u64 + 8 + 64 * 2000;
            "xor %r8d, %r8d\nL1:\nlea -64(%rdx), %rdx\nmov %rdx, %rsp\ninc %r8\ncall LF\n\
             test %r10b, %r10b\njnz L1\njmp L9\nLF:\ncmp %r8, %rcx\nmov %r8, -8(%rsp)\nseta %r10b\n\
             mov -8(%rsp), %rax\nadd %rax, %r9\nret\nL9:\n"
        }
    };
    (asm.to_string(), s)
}

/// The states at a precise kernel's faults (with their fault addresses).
type Faults = Vec<(Snap, u64)>;

/// Run a precise_kernel with cfg, mapping the page at the fault and going on: the state at
/// each fault (with the fault address) and the end state.
fn run_precise(which: &str, cfg: Config) -> (Faults, (Snap, Vec<u8>)) {
    run_precise_guarded(which, cfg, true)
}

/// run_precise, with the guard page mapped from the start when !guard (no fault).
fn run_precise_guarded(which: &str, cfg: Config, guard: bool) -> (Faults, (Snap, Vec<u8>)) {
    let (asm, snap) = precise_kernel(which);
    let code = assemble(&asm);
    let data = vec![0u8; DATA_LEN];
    let c = Case {
        name: "precise",
        code: &code,
        data: &data,
        snap,
        flag_mask: ARITH_FLAGS,
    };
    let mut faults = Vec::new();
    protect(guard);
    let mut emu = Emulator::with_config(Mode::Jit, cfg);
    let r = testkit::run_emulated_on_resuming(&mut emu, true, &c, Mode::Jit, cfg, |cpu, f| {
        assert_eq!(f, vmmate_x86::Fault::PageFault, "{which}: {f:?}");
        let mut s = Snap::from_cpu(cpu);
        s.mxcsr = 0;
        faults.push((s, cpu.fault_addr));
        protect(false);
        faults.len() < 4
    });
    protect(false);
    let end = r.unwrap_or_else(|f| panic!("{which}: {f:?}"));
    (faults, end)
}

/// Tier 1's PUSH and CALL are restartable at a fault: they store below RSP before they move
/// it, so the state at the fault has RSP at the instruction's start, and a run that maps the
/// page and goes on (a guest handler that resumes) ends as a run that never faulted (before,
/// RSP was 8 low at the fault and the resumed run returned to 0).
#[test]
fn tier1_push_and_call_faults_resume() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let (g, ps) = guard_page();
    for which in ["push", "call"] {
        let (faults, end) = run_precise(which, Config::default());
        assert_eq!(faults.len(), 1, "{which}: faults {faults:?}");
        let (s, addr) = (&faults[0].0, faults[0].1);
        assert_eq!(addr, g + ps as u64 - 8, "{which}: the fault address");
        // push: in the callee, RSP = RDX - 8 (the return address above); call: RSP = RDX
        let rsp = if which == "push" {
            s.gpr[2] - 8
        } else {
            s.gpr[2]
        };
        assert_eq!(s.gpr[4], rsp, "{which}: RSP at the fault");
        let (_, clean) = run_precise_guarded(which, Config::default(), false);
        let d = testkit::diff(&clean, &end, ARITH_FLAGS);
        assert!(
            d.is_empty(),
            "{which}: the resumed run differs from one without the fault:\n{d}"
        );
    }
}

/// Faults in a region are precise (design 10.1): each kernel faults once in its region with
/// the state tier 1 has at that fault (RIP, RSP at the instruction's start, the GPRs, the live
/// flags), and runs on to tier 1's result once the page is mapped; with 32 and 1 profiled
/// iterations (one: the region misses paths, so it leaves and enters again).
#[test]
fn xo1_tier2_precise_faults() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let (g, ps) = guard_page();
    for which in ["load", "stack", "adc", "sse", "push", "call"] {
        let (t1_faults, t1_end) = run_precise(which, Config::default());
        assert_eq!(t1_faults.len(), 1, "{which}: tier 1 faults {t1_faults:?}");
        assert!(
            (g..g + ps as u64).contains(&t1_faults[0].1),
            "{which}: tier 1's fault address {:#x}",
            t1_faults[0].1
        );
        for iters in [32, 1] {
            let (deopts, regions) = (tier2_stats().deopts, tier2_stats().regions);
            let (faults, end) = run_precise(
                which,
                Config {
                    tier2: iters,
                    ..Config::default()
                },
            );
            assert!(
                tier2_stats().regions > regions && tier2_stats().deopts == deopts + 1,
                "{which} ({iters}): no region, or not one deopt: {:?}\n{:#?}",
                tier2_stats(),
                tier2_log()
            );
            assert_eq!(faults.len(), 1, "{which} ({iters}): faults {faults:?}");
            // (the flags live at the fault: adc and sse read only CF after it, and none is live
            // at a CALL in 64-bit code; a dead flag is whatever tier 1's lazy record left, as at
            // any tier-1 fault)
            let live = match which {
                "adc" | "sse" => 1,
                "call" => 0,
                _ => ARITH_FLAGS,
            };
            let d = testkit::diff(
                &(t1_faults[0].0, Vec::new()),
                &(faults[0].0, Vec::new()),
                live,
            );
            assert!(
                d.is_empty() && faults[0].1 == t1_faults[0].1,
                "{which} ({iters}): the state at the fault differs from tier 1's:\n{d}"
            );
            let d = testkit::diff(&t1_end, &end, ARITH_FLAGS);
            assert!(
                d.is_empty(),
                "{which} ({iters}): the end differs from tier 1's:\n{d}"
            );
        }
    }
}

const CHAIN_CHILD: &str = "XO1_TEST_CHAIN_CHILD";
static HOST_RESOLVES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The host's SIGSEGV/SIGBUS handler as Wine's for a guard page: it lifts the page's protection
/// and sends the thread to its exception path (here: the pc moved on), so the fault is the
/// guest's exception and the access must not run again unraised. Installed for both signals, as
/// Wine's is: macOS reports an access to a PROT_NONE page as SIGBUS, and there the previous
/// action would otherwise be Rust std's stack-overflow handler, which resets SIGBUS to the
/// default and returns with the pc unchanged (taken as resolved: the retry kills the child).
extern "C" fn host_guard(_: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    let (g, ps) = guard_page();
    // SAFETY: the kernel's siginfo and ucontext for this signal.
    unsafe {
        #[cfg(target_os = "linux")]
        let addr = (*info).si_addr() as u64;
        #[cfg(target_os = "macos")]
        let addr = (*info).si_addr as u64;
        if !(g..g + ps as u64).contains(&addr) {
            libc::abort();
        }
        libc::mprotect(
            g as *mut libc::c_void,
            ps,
            libc::PROT_READ | libc::PROT_WRITE,
        );
        HOST_RESOLVES.fetch_add(1, Ordering::SeqCst);
        #[cfg(target_os = "linux")]
        {
            (*(ctx as *mut libc::ucontext_t)).uc_mcontext.pc += 4;
        }
        #[cfg(target_os = "macos")]
        {
            (*(*(ctx as *mut libc::ucontext_t)).uc_mcontext).__ss.__pc += 4;
        }
    }
}

/// Review of the stage-1 plan, HIGH 1: a fault the host resolved before the emulator saw it (a
/// guard page Wine cleared, CHAIN_FIRST) is raised once, at its instruction, with tier 1's
/// state, in a region too (a re-run of the access in tier 1 would lose it: the page no longer
/// faults).
#[test]
fn xo1_tier2_host_resolved_fault_raised_once() {
    if std::env::var_os(CHAIN_CHILD).is_some() {
        testkit::quiet_crash_reports();
        // SAFETY: a plain SA_SIGINFO handler, installed before the emulator's (which chains
        // to it first: set_chain_first).
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = host_guard as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO;
            libc::sigaction(libc::SIGSEGV, &sa, std::ptr::null_mut());
            libc::sigaction(libc::SIGBUS, &sa, std::ptr::null_mut());
        }
        fault::set_chain_first(true);
        fault::install_guest_faults();
        let _g = testkit::lock();
        for (what, cfg) in [
            ("tier1", Config::default()),
            (
                "tier2",
                Config {
                    tier2: 32,
                    ..Config::default()
                },
            ),
        ] {
            let (asm, snap) = precise_kernel("load");
            let code = assemble(&asm);
            let data = vec![0u8; DATA_LEN];
            let c = Case {
                name: what,
                code: &code,
                data: &data,
                snap,
                flag_mask: ARITH_FLAGS,
            };
            protect(true);
            let (n0, d0) = (HOST_RESOLVES.load(Ordering::SeqCst), tier2_stats().deopts);
            let mut emu = Emulator::with_config(Mode::Jit, cfg);
            let r = testkit::run_emulated_on(&mut emu, true, &c, Mode::Jit, cfg, |_| {});
            let s = testkit::last_state();
            println!(
                "chain {what}: {:?} rip {:#x} rsp {:#x} r8 {} rflags {:#x} host {} deopts {}",
                r.map(|o| digest(&o)),
                s.rip - testkit::window().code,
                s.gpr[4] - testkit::window().data,
                s.gpr[8],
                s.rflags() & ARITH_FLAGS,
                HOST_RESOLVES.load(Ordering::SeqCst) - n0,
                tier2_stats().deopts - d0
            );
            protect(false);
        }
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().expect("exe"))
        .args([
            "--exact",
            "xo1_tier2_host_resolved_fault_raised_once",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHAIN_CHILD, "1")
        .output()
        .expect("child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let line = |what: &str| {
        stdout
            .lines()
            .find_map(|l| {
                l.split_once(&format!("chain {what}: "))
                    .map(|x| x.1.to_string())
            })
            .unwrap_or_else(|| panic!("no {what} line: {stdout}{stderr}"))
    };
    let (t1, t2) = (line("tier1"), line("tier2"));
    assert!(
        t1.starts_with("Err(PageFault)") && t1.contains("host 1"),
        "tier 1: {t1}"
    );
    assert!(
        t2.contains("deopts 1") && t2.split(" deopts").next() == t1.split(" deopts").next(),
        "tier 2 differs from tier 1:\n{t1}\n{t2}"
    );
}

/// Loops whose exit edges the region must check: each stores PENDING_KICK (3)
/// into its own CpuState::pending on its last iteration, after the header's safe point, and reads
/// it back at the exit target. A check on the exit edge leaves the region there and the
/// dispatcher takes the kick, so tier 2 reads 0; a missing one runs on in the region and reads 3
/// (r10 counts them). The shapes: `jz out; jmp top` (the back edge a separate JMP), a loop with
/// two exits, and a loop whose header reads CF, so the region peels its first iteration (entry
/// CF from AND, the back edge's from ADD), which exits when it is the only one.
const EXIT_KERNELS: [(&str, &str); 3] = [
    (
        "jz_out_jmp_top",
        "xor %r9d, %r9d\nxor %r10d, %r10d\nxor %r11d, %r11d\nL0:\ninc %r11d\nmovzbl %r11b, %edx\n\
         movzbl 0x300(%rbx,%rdx), %edx\nmov $8, %r8d\nL1:\nadd %r8, %r9\ncmp $1, %r8d\n\
         mov $0, %esi\ncmove %edx, %esi\nmov %sil, (%r12)\ndec %r8d\njz L2\njmp L1\nL2:\n\
         movzbl (%r12), %eax\nadd %rax, %r10\ndec %rcx\njnz L0\nmov %r9, 0xf00(%rbx)\n\
         mov %r10, 0xf08(%rbx)\n",
    ),
    (
        "two_exits",
        "xor %r9d, %r9d\nxor %r10d, %r10d\nxor %r11d, %r11d\nL0:\ninc %r11d\nmovzbl %r11b, %edx\n\
         movzbl 0x300(%rbx,%rdx), %edx\nmov $8, %r8d\nL1:\nadd %r8, %r9\ncmp $1, %r8d\n\
         mov $0, %esi\ncmove %edx, %esi\nmov %sil, (%r12)\ntest $1, %ecx\njz 1f\ncmp $1, %r8d\n\
         je L2\n1:\ndec %r8d\njz L3\njmp L1\nL2:\nmovzbl (%r12), %eax\nadd %rax, %r10\njmp L4\n\
         L3:\nmovzbl (%r12), %eax\nlea (%r10,%rax,2), %r10\nL4:\ndec %rcx\njnz L0\n\
         mov %r9, 0xf00(%rbx)\nmov %r10, 0xf08(%rbx)\n",
    ),
    (
        "peeled",
        "xor %r9d, %r9d\nxor %r10d, %r10d\nxor %r11d, %r11d\nL0:\ninc %r11d\nmovzbl %r11b, %edx\n\
         movzbl 0x300(%rbx,%rdx), %edx\nmov %ecx, %r8d\nand $1, %r8d\ninc %r8d\nL1:\nadc $0, %r9\n\
         add %r8, %r9\nmov %r8d, %esi\ndec %esi\nmov $0, %eax\ncmovz %edx, %eax\nmov %al, (%r12)\n\
         dec %r8d\njnz L1\nmovzbl (%r12), %eax\nadd %rax, %r10\ndec %rcx\njnz L0\n\
         mov %r9, 0xf00(%rbx)\nmov %r10, 0xf08(%rbx)\n",
    ),
];

#[test]
fn xo1_tier2_loop_exit_checks() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let data = flag_data();
    for (name, asm) in EXIT_KERNELS {
        let code = assemble(asm);
        let run = |mode, cfg| {
            testkit::run_emulated_with(&case(name, &code, &data, 300), mode, cfg, set_pending_ptr)
                .unwrap_or_else(|f| panic!("{name} ({cfg:?}): faulted: {f:?}\n{:#?}", tier2_log()))
        };
        let i = run(Mode::Interp, Config::default());
        for t2 in [1, 32] {
            let before = tier2_stats().regions;
            let cfg = Config {
                tier2: t2,
                ..Config::default()
            };
            let j = run(Mode::Jit, cfg);
            assert_eq!(j.0.gpr[9], i.0.gpr[9], "{name} ({t2} profiled)");
            assert!(
                tier2_stats().regions > before,
                "{name} ({t2} profiled): no region installed:\n{:#?}",
                tier2_log()
            );
            // (at 32 profiled iterations jz_out_jmp_top's region starts at its `jmp L1` and
            // takes the outer loop in: the inner loop is rotated)
            assert_eq!(
                j.0.gpr[10],
                0,
                "{name} ({t2} profiled): a loop exit ran on in the region with a kick pending\n{:#?}",
                tier2_log()
            );
        }
    }
}
