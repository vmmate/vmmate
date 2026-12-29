//! Shared x86-64 AVX2 pixel-processing kernels for VRA and `maddubs_keep` tests.
//!
//! Assembled on demand through [`testkit::assemble`]. Kernels with RIP-relative constant loads
//! place a symbol immediately after each RIP-relative instruction (which has no trailing
//! immediate) so callers can patch its 4-byte displacement via [`patch_rip_rel`] without
//! hard-coded byte offsets.
//!
//! The operations are those of x264's pixel and motion-compensation functions (Copyright (C)
//! 2003-2024 x264 project, GPL-2.0-or-later, https://code.videolan.org/videolan/x264).
#![allow(
    dead_code,
    reason = "each test binary uses a subset of the shared kernels"
)]

use vmmate_x86::testkit;

/// Assemble one kernel's AT&T x86-64 source into its raw bytes and symbol table.
pub fn assemble(src: &str) -> testkit::Object {
    testkit::assemble(src).expect("assemble avx2 pixel kernel")
}

/// Patch the 32-bit RIP-relative displacement of the instruction immediately preceding
/// `end_label` (which must have no trailing immediate operand) so it addresses `target` when
/// loaded at `code_base`.
pub fn patch_rip_rel(
    code: &mut [u8],
    obj: &testkit::Object,
    end_label: &str,
    code_base: u64,
    target: u64,
) {
    let next_off = obj.sym(end_label);
    let disp_off = next_off - 4;
    let disp = target as i64 - (code_base as i64 + next_off as i64);
    let disp32 = i32::try_from(disp).expect("rip-rel disp32 fits");
    code[disp_off..next_off].copy_from_slice(&disp32.to_le_bytes());
}

/// Four-reference 16-row sum of absolute differences over a 16-byte-wide source: source rows
/// broadcast from 16 bytes, reference pairs combined with `vinserti128`, four accumulators
/// (`ymm0..ymm3`), index-register strides with `lea` pointer advances, `xmm6`/`xmm7` saved and
/// restored on the stack, horizontal reduction via `vpackssdw`/`vphaddd`/`vextracti128`, ending
/// in `vzeroupper; ret`.
pub const SAD4: &str = "\
.text
vmovdqu %xmm6, -0x28(%rsp)
vmovdqu %xmm7, -0x18(%rsp)
vpxor %ymm0, %ymm0, %ymm0
vpxor %ymm1, %ymm1, %ymm1
vpxor %ymm2, %ymm2, %ymm2
vpxor %ymm3, %ymm3, %ymm3
lea (%rsi,%rsi,2), %rax
lea (%rdx,%rdx,2), %rdi
vbroadcasti128 (%rcx), %ymm4
vmovdqu (%r8), %xmm5
vinserti128 $1, (%r9), %ymm5, %ymm5
vpsadbw %ymm4, %ymm5, %ymm5
vpaddd %ymm5, %ymm0, %ymm0
vmovdqu (%r10), %xmm6
vinserti128 $1, (%r11), %ymm6, %ymm6
vpsadbw %ymm4, %ymm6, %ymm6
vpaddd %ymm6, %ymm1, %ymm1
vbroadcasti128 (%rcx,%rdx), %ymm4
vmovdqu (%r8,%rsi), %xmm5
vinserti128 $1, (%r9,%rsi), %ymm5, %ymm5
vpsadbw %ymm4, %ymm5, %ymm5
vpaddd %ymm5, %ymm2, %ymm2
vmovdqu (%r10,%rsi), %xmm6
vinserti128 $1, (%r11,%rsi), %ymm6, %ymm6
vpsadbw %ymm4, %ymm6, %ymm6
vpaddd %ymm6, %ymm3, %ymm3
vbroadcasti128 (%rcx,%rdx,2), %ymm4
vmovdqu (%r8,%rsi,2), %xmm5
vinserti128 $1, (%r9,%rsi,2), %ymm5, %ymm5
vpsadbw %ymm4, %ymm5, %ymm5
vpaddd %ymm5, %ymm0, %ymm0
vmovdqu (%r10,%rsi,2), %xmm6
vinserti128 $1, (%r11,%rsi,2), %ymm6, %ymm6
vpsadbw %ymm4, %ymm6, %ymm6
vpaddd %ymm6, %ymm1, %ymm1
vbroadcasti128 (%rcx,%rdi), %ymm4
vmovdqu (%r8,%rax), %xmm5
vinserti128 $1, (%r9,%rax), %ymm5, %ymm5
vpsadbw %ymm4, %ymm5, %ymm5
vpaddd %ymm5, %ymm2, %ymm2
vmovdqu (%r10,%rax), %xmm6
vinserti128 $1, (%r11,%rax), %ymm6, %ymm6
vpsadbw %ymm4, %ymm6, %ymm6
vpaddd %ymm6, %ymm3, %ymm3
lea (%rcx,%rdx,4), %rcx
lea (%r8,%rsi,4), %r8
lea (%r9,%rsi,4), %r9
lea (%r10,%rsi,4), %r10
lea (%r11,%rsi,4), %r11
vbroadcasti128 (%rcx), %ymm4
vmovdqu (%r8), %xmm5
vinserti128 $1, (%r9), %ymm5, %ymm5
vpsadbw %ymm4, %ymm5, %ymm5
vpaddd %ymm5, %ymm0, %ymm0
vmovdqu (%r10), %xmm6
vinserti128 $1, (%r11), %ymm6, %ymm6
vpsadbw %ymm4, %ymm6, %ymm6
vpaddd %ymm6, %ymm1, %ymm1
vbroadcasti128 (%rcx,%rdx), %ymm4
vmovdqu (%r8,%rsi), %xmm5
vinserti128 $1, (%r9,%rsi), %ymm5, %ymm5
vpsadbw %ymm4, %ymm5, %ymm5
vpaddd %ymm5, %ymm2, %ymm2
vmovdqu (%r10,%rsi), %xmm6
vinserti128 $1, (%r11,%rsi), %ymm6, %ymm6
vpsadbw %ymm4, %ymm6, %ymm6
vpaddd %ymm6, %ymm3, %ymm3
vbroadcasti128 (%rcx,%rdx,2), %ymm4
vmovdqu (%r8,%rsi,2), %xmm5
vinserti128 $1, (%r9,%rsi,2), %ymm5, %ymm5
vpsadbw %ymm4, %ymm5, %ymm5
vpaddd %ymm5, %ymm0, %ymm0
vmovdqu (%r10,%rsi,2), %xmm6
vinserti128 $1, (%r11,%rsi,2), %ymm6, %ymm6
vpsadbw %ymm4, %ymm6, %ymm6
vpaddd %ymm6, %ymm1, %ymm1
vbroadcasti128 (%rcx,%rdi), %ymm4
vmovdqu (%r8,%rax), %xmm5
vinserti128 $1, (%r9,%rax), %ymm5, %ymm5
vpsadbw %ymm4, %ymm5, %ymm5
vpaddd %ymm5, %ymm2, %ymm2
vmovdqu (%r10,%rax), %xmm6
vinserti128 $1, (%r11,%rax), %ymm6, %ymm6
vpsadbw %ymm4, %ymm6, %ymm6
vpaddd %ymm6, %ymm3, %ymm3
lea (%rcx,%rdx,4), %rcx
lea (%r8,%rsi,4), %r8
lea (%r9,%rsi,4), %r9
lea (%r10,%rsi,4), %r10
lea (%r11,%rsi,4), %r11
vbroadcasti128 (%rcx), %ymm4
vmovdqu (%r8), %xmm5
vinserti128 $1, (%r9), %ymm5, %ymm5
vpsadbw %ymm4, %ymm5, %ymm5
vpaddd %ymm5, %ymm0, %ymm0
vmovdqu (%r10), %xmm6
vinserti128 $1, (%r11), %ymm6, %ymm6
vpsadbw %ymm4, %ymm6, %ymm6
vpaddd %ymm6, %ymm1, %ymm1
vbroadcasti128 (%rcx,%rdx), %ymm4
vmovdqu (%r8,%rsi), %xmm5
vinserti128 $1, (%r9,%rsi), %ymm5, %ymm5
vpsadbw %ymm4, %ymm5, %ymm5
vpaddd %ymm5, %ymm2, %ymm2
vmovdqu (%r10,%rsi), %xmm6
vinserti128 $1, (%r11,%rsi), %ymm6, %ymm6
vpsadbw %ymm4, %ymm6, %ymm6
vpaddd %ymm6, %ymm3, %ymm3
vbroadcasti128 (%rcx,%rdx,2), %ymm4
vmovdqu (%r8,%rsi,2), %xmm5
vinserti128 $1, (%r9,%rsi,2), %ymm5, %ymm5
vpsadbw %ymm4, %ymm5, %ymm5
vpaddd %ymm5, %ymm0, %ymm0
vmovdqu (%r10,%rsi,2), %xmm6
vinserti128 $1, (%r11,%rsi,2), %ymm6, %ymm6
vpsadbw %ymm4, %ymm6, %ymm6
vpaddd %ymm6, %ymm1, %ymm1
vbroadcasti128 (%rcx,%rdi), %ymm4
vmovdqu (%r8,%rax), %xmm5
vinserti128 $1, (%r9,%rax), %ymm5, %ymm5
vpsadbw %ymm4, %ymm5, %ymm5
vpaddd %ymm5, %ymm2, %ymm2
vmovdqu (%r10,%rax), %xmm6
vinserti128 $1, (%r11,%rax), %ymm6, %ymm6
vpsadbw %ymm4, %ymm6, %ymm6
vpaddd %ymm6, %ymm3, %ymm3
lea (%rcx,%rdx,4), %rcx
lea (%r8,%rsi,4), %r8
lea (%r9,%rsi,4), %r9
lea (%r10,%rsi,4), %r10
lea (%r11,%rsi,4), %r11
vbroadcasti128 (%rcx), %ymm4
vmovdqu (%r8), %xmm5
vinserti128 $1, (%r9), %ymm5, %ymm5
vpsadbw %ymm4, %ymm5, %ymm5
vpaddd %ymm5, %ymm0, %ymm0
vmovdqu (%r10), %xmm6
vinserti128 $1, (%r11), %ymm6, %ymm6
vpsadbw %ymm4, %ymm6, %ymm6
vpaddd %ymm6, %ymm1, %ymm1
vbroadcasti128 (%rcx,%rdx), %ymm4
vmovdqu (%r8,%rsi), %xmm5
vinserti128 $1, (%r9,%rsi), %ymm5, %ymm5
vpsadbw %ymm4, %ymm5, %ymm5
vpaddd %ymm5, %ymm2, %ymm2
vmovdqu (%r10,%rsi), %xmm6
vinserti128 $1, (%r11,%rsi), %ymm6, %ymm6
vpsadbw %ymm4, %ymm6, %ymm6
vpaddd %ymm6, %ymm3, %ymm3
vbroadcasti128 (%rcx,%rdx,2), %ymm4
vmovdqu (%r8,%rsi,2), %xmm5
vinserti128 $1, (%r9,%rsi,2), %ymm5, %ymm5
vpsadbw %ymm4, %ymm5, %ymm5
vpaddd %ymm5, %ymm0, %ymm0
vmovdqu (%r10,%rsi,2), %xmm6
vinserti128 $1, (%r11,%rsi,2), %ymm6, %ymm6
vpsadbw %ymm4, %ymm6, %ymm6
vpaddd %ymm6, %ymm1, %ymm1
vbroadcasti128 (%rcx,%rdi), %ymm4
vmovdqu (%r8,%rax), %xmm5
vinserti128 $1, (%r9,%rax), %ymm5, %ymm5
vpsadbw %ymm4, %ymm5, %ymm5
vpaddd %ymm5, %ymm2, %ymm2
vmovdqu (%r10,%rax), %xmm6
vinserti128 $1, (%r11,%rax), %ymm6, %ymm6
vpsadbw %ymm4, %ymm6, %ymm6
vpaddd %ymm6, %ymm3, %ymm3
vpaddd %ymm2, %ymm0, %ymm0
vpaddd %ymm3, %ymm1, %ymm1
vpackssdw %ymm1, %ymm0, %ymm0
vphaddd %ymm0, %ymm0, %ymm0
vextracti128 $1, %ymm0, %xmm7
vmovdqu %xmm0, (%rbp)
vmovdqu %xmm7, 0x10(%rbp)
vmovdqu -0x28(%rsp), %xmm6
vmovdqu -0x18(%rsp), %xmm7
vzeroupper
ret
";

/// Three-reference sum of absolute differences with full 32-byte source rows paired against
/// reference rows (`vinserti128` + `vpsadbw`), three accumulators (`ymm0..ymm2`), index-register
/// strides and `lea` pointer advances, horizontal reduction, ending in `vzeroupper; ret`.
pub const SAD3: &str = "\
.text
vpxor %ymm0, %ymm0, %ymm0
vpxor %ymm1, %ymm1, %ymm1
vpxor %ymm2, %ymm2, %ymm2
lea (%rsi,%rsi,2), %rax
vmovdqu (%rcx), %ymm3
vmovdqu (%r8), %xmm4
vinserti128 $1, (%r8,%rsi), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm0, %ymm0
vmovdqu (%r9), %xmm4
vinserti128 $1, (%r9,%rsi), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm1, %ymm1
vmovdqu (%r10), %xmm4
vinserti128 $1, (%r10,%rsi), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm2, %ymm2
vmovdqu (%rcx,%rdx), %ymm3
vmovdqu (%r8,%rsi,2), %xmm4
vinserti128 $1, (%r8,%rax), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm0, %ymm0
vmovdqu (%r9,%rsi,2), %xmm4
vinserti128 $1, (%r9,%rax), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm1, %ymm1
vmovdqu (%r10,%rsi,2), %xmm4
vinserti128 $1, (%r10,%rax), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm2, %ymm2
lea (%rcx,%rdx,2), %rcx
lea (%r8,%rsi,4), %r8
lea (%r9,%rsi,4), %r9
lea (%r10,%rsi,4), %r10
vmovdqu (%rcx), %ymm3
vmovdqu (%r8), %xmm4
vinserti128 $1, (%r8,%rsi), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm0, %ymm0
vmovdqu (%r9), %xmm4
vinserti128 $1, (%r9,%rsi), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm1, %ymm1
vmovdqu (%r10), %xmm4
vinserti128 $1, (%r10,%rsi), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm2, %ymm2
vmovdqu (%rcx,%rdx), %ymm3
vmovdqu (%r8,%rsi,2), %xmm4
vinserti128 $1, (%r8,%rax), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm0, %ymm0
vmovdqu (%r9,%rsi,2), %xmm4
vinserti128 $1, (%r9,%rax), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm1, %ymm1
vmovdqu (%r10,%rsi,2), %xmm4
vinserti128 $1, (%r10,%rax), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm2, %ymm2
lea (%rcx,%rdx,2), %rcx
lea (%r8,%rsi,4), %r8
lea (%r9,%rsi,4), %r9
lea (%r10,%rsi,4), %r10
vmovdqu (%rcx), %ymm3
vmovdqu (%r8), %xmm4
vinserti128 $1, (%r8,%rsi), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm0, %ymm0
vmovdqu (%r9), %xmm4
vinserti128 $1, (%r9,%rsi), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm1, %ymm1
vmovdqu (%r10), %xmm4
vinserti128 $1, (%r10,%rsi), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm2, %ymm2
vmovdqu (%rcx,%rdx), %ymm3
vmovdqu (%r8,%rsi,2), %xmm4
vinserti128 $1, (%r8,%rax), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm0, %ymm0
vmovdqu (%r9,%rsi,2), %xmm4
vinserti128 $1, (%r9,%rax), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm1, %ymm1
vmovdqu (%r10,%rsi,2), %xmm4
vinserti128 $1, (%r10,%rax), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm2, %ymm2
lea (%rcx,%rdx,2), %rcx
lea (%r8,%rsi,4), %r8
lea (%r9,%rsi,4), %r9
lea (%r10,%rsi,4), %r10
vmovdqu (%rcx), %ymm3
vmovdqu (%r8), %xmm4
vinserti128 $1, (%r8,%rsi), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm0, %ymm0
vmovdqu (%r9), %xmm4
vinserti128 $1, (%r9,%rsi), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm1, %ymm1
vmovdqu (%r10), %xmm4
vinserti128 $1, (%r10,%rsi), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm2, %ymm2
vmovdqu (%rcx,%rdx), %ymm3
vmovdqu (%r8,%rsi,2), %xmm4
vinserti128 $1, (%r8,%rax), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm0, %ymm0
vmovdqu (%r9,%rsi,2), %xmm4
vinserti128 $1, (%r9,%rax), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm1, %ymm1
vmovdqu (%r10,%rsi,2), %xmm4
vinserti128 $1, (%r10,%rax), %ymm4, %ymm4
vpsadbw %ymm3, %ymm4, %ymm4
vpaddd %ymm4, %ymm2, %ymm2
vpackssdw %ymm1, %ymm0, %ymm0
vpackssdw %ymm2, %ymm2, %ymm2
vphaddd %ymm2, %ymm0, %ymm0
vextracti128 $1, %ymm0, %xmm3
vpaddd %xmm3, %xmm0, %xmm0
vmovdqu %xmm0, (%rbp)
vzeroupper
ret
";

/// Two-pass 8-byte-wide pixel-block Hadamard difference: pairs rows from `(%rcx)` (stride
/// `%rdx`, 3*stride `%r10`) and `(%r8)` (stride `%r9`, 3*stride `%r11`), widens and differences
/// with adjacent `vpmaddubsw` by the +1/-1 multiplier in `ymm7`, runs vertical and horizontal
/// add/subtract butterflies, takes `vpabsw` and `vpmaxsw`, and accumulates into `ymm6`.
pub const HAD8X4: &str = "\
.text
vmovdqu (%rcx), %xmm0
vinserti128 $1, (%rcx,%rdx,2), %ymm0, %ymm0
vmovdqu (%rcx,%rdx), %xmm1
vinserti128 $1, (%rcx,%r10), %ymm1, %ymm1
vmovdqu (%r8), %xmm2
vinserti128 $1, (%r8,%r9,2), %ymm2, %ymm2
vmovdqu (%r8,%r9), %xmm3
vinserti128 $1, (%r8,%r11), %ymm3, %ymm3
vpunpcklbw %ymm2, %ymm0, %ymm4
vpunpckhbw %ymm2, %ymm0, %ymm0
vpunpcklbw %ymm3, %ymm1, %ymm2
vpunpckhbw %ymm3, %ymm1, %ymm1
vpmaddubsw %ymm7, %ymm4, %ymm4
vpmaddubsw %ymm7, %ymm2, %ymm2
vpmaddubsw %ymm7, %ymm0, %ymm0
vpmaddubsw %ymm7, %ymm1, %ymm1
vpaddw %ymm2, %ymm4, %ymm3
vpsubw %ymm2, %ymm4, %ymm4
vpaddw %ymm1, %ymm0, %ymm2
vpsubw %ymm1, %ymm0, %ymm0
vphaddw %ymm4, %ymm3, %ymm1
vphsubw %ymm4, %ymm3, %ymm3
vpaddw %ymm3, %ymm1, %ymm4
vpsubw %ymm3, %ymm1, %ymm1
vphaddw %ymm0, %ymm2, %ymm3
vphsubw %ymm0, %ymm2, %ymm2
vpaddw %ymm2, %ymm3, %ymm0
vpsubw %ymm2, %ymm3, %ymm2
vperm2i128 $0x01, %ymm4, %ymm4, %ymm3
vpaddw %ymm3, %ymm4, %ymm4
vpsubw %ymm3, %ymm1, %ymm1
vperm2i128 $0x01, %ymm0, %ymm0, %ymm3
vpaddw %ymm3, %ymm0, %ymm0
vpsubw %ymm3, %ymm2, %ymm2
vpabsw %ymm0, %ymm0
vpabsw %ymm1, %ymm1
vpabsw %ymm2, %ymm2
vpabsw %ymm4, %ymm4
vpmaxsw %ymm1, %ymm0, %ymm0
vpmaxsw %ymm4, %ymm2, %ymm2
vpaddw %ymm2, %ymm0, %ymm0
vpaddw %ymm0, %ymm6, %ymm6
lea (%rcx,%rdx,4), %rcx
lea (%r8,%r9,4), %r8
vmovdqu (%rcx), %xmm0
vinserti128 $1, (%rcx,%rdx,2), %ymm0, %ymm0
vmovdqu (%rcx,%rdx), %xmm1
vinserti128 $1, (%rcx,%r10), %ymm1, %ymm1
vmovdqu (%r8), %xmm2
vinserti128 $1, (%r8,%r9,2), %ymm2, %ymm2
vmovdqu (%r8,%r9), %xmm3
vinserti128 $1, (%r8,%r11), %ymm3, %ymm3
vpunpcklbw %ymm2, %ymm0, %ymm4
vpunpckhbw %ymm2, %ymm0, %ymm0
vpunpcklbw %ymm3, %ymm1, %ymm2
vpunpckhbw %ymm3, %ymm1, %ymm1
vpmaddubsw %ymm7, %ymm4, %ymm4
vpmaddubsw %ymm7, %ymm2, %ymm2
vpmaddubsw %ymm7, %ymm0, %ymm0
vpmaddubsw %ymm7, %ymm1, %ymm1
vpaddw %ymm2, %ymm4, %ymm3
vpsubw %ymm2, %ymm4, %ymm4
vpaddw %ymm1, %ymm0, %ymm2
vpsubw %ymm1, %ymm0, %ymm0
vphaddw %ymm4, %ymm3, %ymm1
vphsubw %ymm4, %ymm3, %ymm3
vpaddw %ymm3, %ymm1, %ymm4
vpsubw %ymm3, %ymm1, %ymm1
vphaddw %ymm0, %ymm2, %ymm3
vphsubw %ymm0, %ymm2, %ymm2
vpaddw %ymm2, %ymm3, %ymm0
vpsubw %ymm2, %ymm3, %ymm2
vperm2i128 $0x01, %ymm4, %ymm4, %ymm3
vpaddw %ymm3, %ymm4, %ymm4
vpsubw %ymm3, %ymm1, %ymm1
vperm2i128 $0x01, %ymm0, %ymm0, %ymm3
vpaddw %ymm3, %ymm0, %ymm0
vpsubw %ymm3, %ymm2, %ymm2
vpabsw %ymm0, %ymm0
vpabsw %ymm1, %ymm1
vpabsw %ymm2, %ymm2
vpabsw %ymm4, %ymm4
vpmaxsw %ymm1, %ymm0, %ymm0
vpmaxsw %ymm4, %ymm2, %ymm2
vpaddw %ymm2, %ymm0, %ymm0
vpaddw %ymm0, %ymm6, %ymm6
ret
";

/// Wide Hadamard transform keeping 8-10 dirty `ymm` values live next to the multiplier in
/// `ymm10`: loads the multiplier via a RIP-relative `vmovdqa` as its first instruction
/// (`rip_mul_end`), runs two `vpmaddubsw` + butterfly stages using `ymm0..ymm10`, applies two
/// RIP-relative `vpand` masks (`rip_mask1_end`, `rip_mask2_end`), and saves intermediate vectors
/// to 32-byte-aligned stack slots `0x28(%rsp)` and `0x48(%rsp)` before returning.
pub const HAD4WIDE: &str = "\
.text
vmovdqa 0(%rip), %ymm10
rip_mul_end:
vmovdqu (%rcx), %xmm0
vinserti128 $1, (%rcx,%rdx), %ymm0, %ymm0
vmovdqu (%rcx,%rdx,2), %xmm1
vinserti128 $1, (%rcx,%r8), %ymm1, %ymm1
vmovdqu 0x10(%rcx), %xmm2
vinserti128 $1, 0x10(%rcx,%rdx), %ymm2, %ymm2
vmovdqu 0x10(%rcx,%rdx,2), %xmm3
vinserti128 $1, 0x10(%rcx,%r8), %ymm3, %ymm3
vmovdqu 0x80(%rcx), %xmm4
vinserti128 $1, 0x80(%rcx,%rdx), %ymm4, %ymm4
vmovdqu 0x80(%rcx,%rdx,2), %xmm5
vinserti128 $1, 0x80(%rcx,%r8), %ymm5, %ymm5
vmovdqu 0x90(%rcx), %xmm6
vinserti128 $1, 0x90(%rcx,%rdx), %ymm6, %ymm6
vmovdqu 0x90(%rcx,%rdx,2), %xmm7
vinserti128 $1, 0x90(%rcx,%r8), %ymm7, %ymm7
vpunpcklbw %ymm4, %ymm0, %ymm8
vpunpcklbw %ymm5, %ymm1, %ymm9
vpunpcklbw %ymm6, %ymm2, %ymm0
vpunpcklbw %ymm7, %ymm3, %ymm1
vpunpckhbw %ymm4, %ymm2, %ymm2
vpunpckhbw %ymm5, %ymm3, %ymm3
vpmaddubsw %ymm10, %ymm8, %ymm8
vpmaddubsw %ymm10, %ymm9, %ymm9
vpmaddubsw %ymm10, %ymm0, %ymm0
vpmaddubsw %ymm10, %ymm1, %ymm1
vpmaddubsw %ymm10, %ymm2, %ymm2
vpmaddubsw %ymm10, %ymm3, %ymm3
vpaddw %ymm9, %ymm8, %ymm4
vpsubw %ymm9, %ymm8, %ymm5
vpaddw %ymm1, %ymm0, %ymm6
vpsubw %ymm1, %ymm0, %ymm7
vpaddw %ymm6, %ymm4, %ymm8
vpsubw %ymm6, %ymm4, %ymm9
vpaddw %ymm7, %ymm5, %ymm0
vpsubw %ymm7, %ymm5, %ymm1
vpaddw %ymm3, %ymm2, %ymm4
vpsubw %ymm3, %ymm2, %ymm5
vphaddw %ymm9, %ymm8, %ymm6
vphsubw %ymm9, %ymm8, %ymm7
vphaddw %ymm1, %ymm0, %ymm2
vphsubw %ymm1, %ymm0, %ymm3
vpaddw %ymm7, %ymm6, %ymm8
vpsubw %ymm7, %ymm6, %ymm9
vpaddw %ymm3, %ymm2, %ymm0
vpsubw %ymm3, %ymm2, %ymm1
vpabsw %ymm8, %ymm8
vpabsw %ymm9, %ymm9
vpabsw %ymm0, %ymm0
vpabsw %ymm1, %ymm1
vpabsw %ymm4, %ymm4
vpabsw %ymm5, %ymm5
vpmaxsw %ymm9, %ymm8, %ymm8
vpmaxsw %ymm1, %ymm0, %ymm0
vpmaxsw %ymm5, %ymm4, %ymm4
vpaddw %ymm0, %ymm8, %ymm8
vpaddw %ymm4, %ymm8, %ymm8
vpand 0(%rip), %ymm8, %ymm8
rip_mask1_end:
vmovdqa %ymm8, 0x28(%rsp)
vmovdqa %ymm0, 0x48(%rsp)
lea 0x100(%rcx), %rcx
vmovdqu (%rcx), %xmm0
vinserti128 $1, (%rcx,%rdx), %ymm0, %ymm0
vmovdqu (%rcx,%rdx,2), %xmm1
vinserti128 $1, (%rcx,%r8), %ymm1, %ymm1
vmovdqu 0x10(%rcx), %xmm2
vinserti128 $1, 0x10(%rcx,%rdx), %ymm2, %ymm2
vmovdqu 0x10(%rcx,%rdx,2), %xmm3
vinserti128 $1, 0x10(%rcx,%r8), %ymm3, %ymm3
vmovdqu 0x80(%rcx), %xmm4
vinserti128 $1, 0x80(%rcx,%rdx), %ymm4, %ymm4
vmovdqu 0x80(%rcx,%rdx,2), %xmm5
vinserti128 $1, 0x80(%rcx,%r8), %ymm5, %ymm5
vmovdqu 0x90(%rcx), %xmm6
vinserti128 $1, 0x90(%rcx,%rdx), %ymm6, %ymm6
vmovdqu 0x90(%rcx,%rdx,2), %xmm7
vinserti128 $1, 0x90(%rcx,%r8), %ymm7, %ymm7
vpunpcklbw %ymm4, %ymm0, %ymm8
vpunpcklbw %ymm5, %ymm1, %ymm9
vpunpcklbw %ymm6, %ymm2, %ymm0
vpunpcklbw %ymm7, %ymm3, %ymm1
vpunpckhbw %ymm4, %ymm2, %ymm2
vpunpckhbw %ymm5, %ymm3, %ymm3
vpmaddubsw %ymm10, %ymm8, %ymm8
vpmaddubsw %ymm10, %ymm9, %ymm9
vpmaddubsw %ymm10, %ymm0, %ymm0
vpmaddubsw %ymm10, %ymm1, %ymm1
vpmaddubsw %ymm10, %ymm2, %ymm2
vpmaddubsw %ymm10, %ymm3, %ymm3
vpaddw %ymm9, %ymm8, %ymm4
vpsubw %ymm9, %ymm8, %ymm5
vpaddw %ymm1, %ymm0, %ymm6
vpsubw %ymm1, %ymm0, %ymm7
vpaddw %ymm6, %ymm4, %ymm8
vpsubw %ymm6, %ymm4, %ymm9
vpaddw %ymm7, %ymm5, %ymm0
vpsubw %ymm7, %ymm5, %ymm1
vpaddw %ymm3, %ymm2, %ymm4
vpsubw %ymm3, %ymm2, %ymm5
vphaddw %ymm9, %ymm8, %ymm6
vphsubw %ymm9, %ymm8, %ymm7
vphaddw %ymm1, %ymm0, %ymm2
vphsubw %ymm1, %ymm0, %ymm3
vpaddw %ymm7, %ymm6, %ymm8
vpsubw %ymm7, %ymm6, %ymm9
vpaddw %ymm3, %ymm2, %ymm0
vpsubw %ymm3, %ymm2, %ymm1
vpabsw %ymm8, %ymm8
vpabsw %ymm9, %ymm9
vpabsw %ymm0, %ymm0
vpabsw %ymm1, %ymm1
vpabsw %ymm4, %ymm4
vpabsw %ymm5, %ymm5
vpmaxsw %ymm9, %ymm8, %ymm8
vpmaxsw %ymm1, %ymm0, %ymm0
vpmaxsw %ymm5, %ymm4, %ymm4
vpaddw %ymm0, %ymm8, %ymm8
vpaddw %ymm4, %ymm8, %ymm8
vpand 0(%rip), %ymm8, %ymm8
rip_mask2_end:
vpaddw 0x28(%rsp), %ymm8, %ymm8
vpaddw 0x48(%rsp), %ymm0, %ymm0
vpaddw %ymm0, %ymm8, %ymm0
vmovdqa %ymm0, 0x28(%rsp)
ret
";

/// Six-tap half-sample vertical/horizontal/diagonal filter loop iteration over 32 pixels:
/// second instruction is `vmovdqa (%r9), %ymm1`; uses `vpunpck*` pairs, adjacent `vpmaddubsw`
/// pairs across three multiplier registers (`ymm13`, `ymm14`, `ymm15`), `vperm2i128` +
/// `vpalignr` horizontal tap shifts, `vpmulhrsw` rounding (`ymm12`), `vpackuswb`, `vpermq`, a
/// RIP-relative `vpshufb` (`rip_shuf_end`), aligned plane stores, ending in `add $32, %r10` and
/// a backward `jl` to its first instruction.
pub const FILTER6: &str = "\
.text
filter6_start:
vmovdqa (%r9,%r8), %ymm0
vmovdqa (%r9), %ymm1
lea (%r9,%r8,2), %rax
vpunpcklbw %ymm0, %ymm1, %ymm2
vpunpckhbw %ymm0, %ymm1, %ymm3
vpmaddubsw %ymm13, %ymm2, %ymm2
vpmaddubsw %ymm13, %ymm3, %ymm3
vmovdqa (%rax), %ymm4
vmovdqa (%rax,%r8), %ymm5
vpunpcklbw %ymm5, %ymm4, %ymm6
vpunpckhbw %ymm5, %ymm4, %ymm7
vpmaddubsw %ymm14, %ymm6, %ymm6
vpmaddubsw %ymm14, %ymm7, %ymm7
vpaddw %ymm6, %ymm2, %ymm2
vpaddw %ymm7, %ymm3, %ymm3
vmovdqa (%rax,%r8,2), %ymm6
lea (%rax,%r8,2), %rax
vmovdqa (%rax,%r8), %ymm7
vpunpcklbw %ymm7, %ymm6, %ymm8
vpunpckhbw %ymm7, %ymm6, %ymm9
vpmaddubsw %ymm15, %ymm8, %ymm8
vpmaddubsw %ymm15, %ymm9, %ymm9
vpaddw %ymm8, %ymm2, %ymm2
vpaddw %ymm9, %ymm3, %ymm3
vpmulhrsw %ymm12, %ymm2, %ymm8
vpmulhrsw %ymm12, %ymm3, %ymm9
vpackuswb %ymm9, %ymm8, %ymm8
vpermq $0xd8, %ymm8, %ymm8
vmovdqa %ymm8, (%rdx,%r10)
vmovdqu 0x10(%r9,%r8,2), %ymm6
vperm2i128 $0x21, %ymm6, %ymm4, %ymm7
vpalignr $1, %ymm4, %ymm7, %ymm0
vpalignr $2, %ymm4, %ymm7, %ymm1
vpalignr $3, %ymm4, %ymm7, %ymm5
vpalignr $4, %ymm4, %ymm7, %ymm6
vpalignr $5, %ymm4, %ymm7, %ymm7
vpunpcklbw %ymm0, %ymm4, %ymm8
vpunpckhbw %ymm0, %ymm4, %ymm9
vpmaddubsw %ymm13, %ymm8, %ymm8
vpmaddubsw %ymm13, %ymm9, %ymm9
vpunpcklbw %ymm5, %ymm1, %ymm0
vpunpckhbw %ymm5, %ymm1, %ymm4
vpmaddubsw %ymm14, %ymm0, %ymm0
vpmaddubsw %ymm14, %ymm4, %ymm4
vpaddw %ymm0, %ymm8, %ymm8
vpaddw %ymm4, %ymm9, %ymm9
vpunpcklbw %ymm7, %ymm6, %ymm0
vpunpckhbw %ymm7, %ymm6, %ymm4
vpmaddubsw %ymm15, %ymm0, %ymm0
vpmaddubsw %ymm15, %ymm4, %ymm4
vpaddw %ymm0, %ymm8, %ymm8
vpaddw %ymm4, %ymm9, %ymm9
vpmulhrsw %ymm12, %ymm8, %ymm0
vpmulhrsw %ymm12, %ymm9, %ymm1
vpackuswb %ymm1, %ymm0, %ymm0
vpermq $0xd8, %ymm0, %ymm0
vmovdqa %ymm0, (%rsi,%r10)
vperm2i128 $0x21, %ymm3, %ymm2, %ymm4
vpalignr $2, %ymm2, %ymm4, %ymm5
vpalignr $4, %ymm2, %ymm4, %ymm6
vpalignr $6, %ymm2, %ymm4, %ymm7
vpalignr $8, %ymm2, %ymm4, %ymm10
vpalignr $10, %ymm2, %ymm4, %ymm11
vpaddw %ymm11, %ymm2, %ymm2
vpaddw %ymm10, %ymm5, %ymm5
vpaddw %ymm7, %ymm6, %ymm6
vpsubw %ymm5, %ymm6, %ymm7
vpsllw $2, %ymm7, %ymm7
vpaddw %ymm7, %ymm2, %ymm2
vpsllw $4, %ymm6, %ymm6
vpaddw %ymm6, %ymm2, %ymm2
vpsubw %ymm5, %ymm2, %ymm2
vperm2i128 $0x21, %ymm2, %ymm3, %ymm4
vpalignr $2, %ymm3, %ymm4, %ymm5
vpalignr $4, %ymm3, %ymm4, %ymm6
vpalignr $6, %ymm3, %ymm4, %ymm7
vpalignr $8, %ymm3, %ymm4, %ymm10
vpalignr $10, %ymm3, %ymm4, %ymm11
vpaddw %ymm11, %ymm3, %ymm3
vpaddw %ymm10, %ymm5, %ymm5
vpaddw %ymm7, %ymm6, %ymm6
vpsubw %ymm5, %ymm6, %ymm7
vpsllw $2, %ymm7, %ymm7
vpaddw %ymm7, %ymm3, %ymm3
vpsllw $4, %ymm6, %ymm6
vpaddw %ymm6, %ymm3, %ymm3
vpsubw %ymm5, %ymm3, %ymm3
vpmulhrsw %ymm12, %ymm2, %ymm2
vpmulhrsw %ymm12, %ymm3, %ymm3
vpackuswb %ymm3, %ymm2, %ymm2
vpshufb 0(%rip), %ymm2, %ymm2
rip_shuf_end:
vmovdqa %ymm2, (%r11,%r10)
vmovdqa %ymm8, (%rcx,%r10)
add $32, %r9
add $32, %r10
jl filter6_start
";

/// Bilinear two-row chroma interpolation loop iteration, ending in `sub $2, %r11d` and a
/// backward `jg` to its own first instruction.
pub const CHROMA2: &str = "\
.text
chroma2_start:
vmovdqu (%rsi), %ymm0
vmovdqu 1(%rsi), %ymm1
vmovdqu (%rsi,%r8), %ymm2
vmovdqu 1(%rsi,%r8), %ymm3
vpunpcklbw %ymm1, %ymm0, %ymm4
vpunpckhbw %ymm1, %ymm0, %ymm0
vpunpcklbw %ymm3, %ymm2, %ymm5
vpunpckhbw %ymm3, %ymm2, %ymm2
vpmaddubsw %ymm6, %ymm4, %ymm4
vpmaddubsw %ymm6, %ymm0, %ymm0
vpmaddubsw %ymm7, %ymm5, %ymm5
vpmaddubsw %ymm7, %ymm2, %ymm2
vpaddw %ymm5, %ymm4, %ymm4
vpaddw %ymm2, %ymm0, %ymm0
vpaddw %ymm8, %ymm4, %ymm4
vpaddw %ymm8, %ymm0, %ymm0
vpsrlw $6, %ymm4, %ymm4
vpsrlw $6, %ymm0, %ymm0
vpackuswb %ymm0, %ymm4, %ymm4
vpermq $0xd8, %ymm4, %ymm4
vmovdqu %ymm4, (%rdi)
vmovdqu (%rsi,%r8,2), %ymm5
vmovdqu %ymm5, (%rdi,%rdx)
lea (%rsi,%r8,2), %rsi
lea (%rdi,%rdx,2), %rdi
sub $2, %r11d
jg chroma2_start
";
