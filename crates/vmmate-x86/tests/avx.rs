//! AVX / AVX2 / FMA3 / F16C / BMI and SSE4.1/4.2 conformance: snippets covering every decoded
//! form, and random instruction streams, run under Rosetta 2 (the oracle, or its golden data
//! `tests/golden/avx*.txt`) and in the emulator: the interpreter and the JIT in each memory
//! ordering mode. Every snippet loads YMM0..YMM15 from the input data first and stores them at
//! the end (the oracle's snapshot holds only the low halves), so the upper halves are compared
//! as data.
//!
//! The input data mixes random bytes with special float values (NaNs of both kinds and signs,
//! infinities, zeros, denormals, conversion limits), as singles and doubles.

use vmmate_x86::Mode;
use vmmate_x86::jit::{Config, Tso};
use vmmate_x86::state::fl;
use vmmate_x86::testkit::{self, Case, GoldenOracle, Rng};

/// YMMk = 32 bytes at RSI + 32 k (data + 0x100..0x300).
fn prologue() -> String {
    (0..16)
        .map(|k| format!("vmovdqu {}(%rsi),%ymm{k}", 32 * k))
        .collect::<Vec<_>>()
        .join("; ")
}

/// YMMk to RDI + 0x200 + 32 k (data + 0x600..0x800).
fn epilogue() -> String {
    let mut v: Vec<String> = (0..16)
        .map(|k| format!("vmovdqu %ymm{k},{}(%rdi)", 0x200 + 32 * k))
        .collect();
    v.push("vzeroupper".into());
    v.join("; ")
}

/// Memory inputs for snippets: RSI + 0x200..0x2ff (data + 0x300..0x3ff), 32-byte aligned
/// at 0x200, 0x220, ...; outputs at RDI + 0..0x1ff.
const SNIPPETS: &[(&str, &str)] = &[
    (
        "moves",
        "vmovaps %ymm1,%ymm0; vmovups 0x201(%rsi),%ymm2; vmovaps 0x220(%rsi),%xmm3; \
         vmovapd %ymm4,0x20(%rdi); vmovupd %xmm5,0x41(%rdi); vmovdqa 0x240(%rsi),%ymm6; \
         vmovdqu 0x243(%rsi),%xmm7; vmovdqu %ymm8,0x63(%rdi); vmovdqa %xmm9,%xmm10; \
         vmovntps %ymm11,0x80(%rdi); vmovntdq %xmm12,0xa0(%rdi); vlddqu 0x251(%rsi),%ymm13; \
         vmovntdqa 0x260(%rsi),%xmm14; vmovdqa %ymm15,%ymm15",
    ),
    (
        "scalar_moves",
        "vmovss 0x204(%rsi),%xmm0; vmovsd 0x208(%rsi),%xmm1; vmovss %xmm2,%xmm3,%xmm4; \
         vmovsd %xmm5,%xmm6,%xmm7; vmovss %xmm8,0x10(%rdi); vmovsd %xmm9,0x18(%rdi); \
         vmovd %eax,%xmm10; vmovq %rcx,%xmm11; vmovd %xmm12,%edx; vmovq %xmm13,%r8; \
         vmovq 0x210(%rsi),%xmm14; vmovq %xmm15,0x28(%rdi); vmovq %xmm1,%xmm2; \
         vmovd 0x214(%rsi),%xmm3; vmovd %xmm4,0x30(%rdi)",
    ),
    (
        "half_moves",
        "vmovlps 0x200(%rsi),%xmm1,%xmm0; vmovhps 0x208(%rsi),%xmm2,%xmm3; \
         vmovlpd 0x210(%rsi),%xmm4,%xmm5; vmovhpd 0x218(%rsi),%xmm6,%xmm7; \
         vmovlps %xmm8,0x40(%rdi); vmovhps %xmm9,0x48(%rdi); vmovhlps %xmm10,%xmm11,%xmm12; \
         vmovlhps %xmm13,%xmm14,%xmm15; vmovsldup %ymm1,%ymm2; vmovshdup 0x220(%rsi),%xmm3; \
         vmovddup %ymm4,%ymm5; vmovddup 0x228(%rsi),%xmm6",
    ),
    (
        "arith_ps",
        "vaddps %ymm1,%ymm2,%ymm0; vsubps %xmm3,%xmm4,%xmm5; vmulps 0x200(%rsi),%ymm6,%ymm7; \
         vdivps %ymm8,%ymm9,%ymm10; vminps %ymm11,%ymm12,%ymm13; vmaxps 0x221(%rsi),%xmm14,%xmm15; \
         vsqrtps %ymm1,%ymm2; vaddps %ymm0,%ymm0,%ymm0;",
    ),
    (
        "arith_pd",
        "vaddpd %ymm1,%ymm2,%ymm0; vsubpd %xmm3,%xmm4,%xmm5; vmulpd 0x200(%rsi),%ymm6,%ymm7; \
         vdivpd %ymm8,%ymm9,%ymm10; vminpd %ymm11,%ymm12,%ymm13; vmaxpd 0x221(%rsi),%xmm14,%xmm15; \
         vsqrtpd %ymm1,%ymm2; vhaddpd %ymm6,%ymm7,%ymm8; vhaddps %ymm15,%ymm0,%ymm1",
    ),
    (
        "hops",
        "vaddsubpd %ymm3,%ymm4,%ymm5; vhaddpd %ymm6,%ymm7,%ymm8; vhsubpd %xmm9,%xmm10,%xmm11; \
         vaddsubps %ymm12,%ymm13,%ymm14; vhaddps %ymm15,%ymm0,%ymm1; vhsubps 0x240(%rsi),%ymm2,%ymm3",
    ),
    (
        "arith_scalar",
        "vaddss %xmm1,%xmm2,%xmm0; vsubsd %xmm3,%xmm4,%xmm5; vmulss 0x204(%rsi),%xmm6,%xmm7; \
         vdivsd 0x208(%rsi),%xmm8,%xmm9; vminss %xmm10,%xmm11,%xmm12; vmaxsd %xmm13,%xmm14,%xmm15; \
         vsqrtss %xmm1,%xmm2,%xmm3; vsqrtsd %xmm4,%xmm5,%xmm6; vaddss %xmm0,%xmm0,%xmm0",
    ),
    (
        "logic",
        "vandps %ymm1,%ymm2,%ymm0; vandnps %ymm3,%ymm4,%ymm5; vorps 0x200(%rsi),%ymm6,%ymm7; \
         vxorps %xmm8,%xmm9,%xmm10; vandpd %ymm11,%ymm12,%ymm13; vxorpd %ymm14,%ymm14,%ymm14; \
         vpand %ymm1,%ymm2,%ymm3; vpandn %xmm4,%xmm5,%xmm6; vpor 0x220(%rsi),%ymm7,%ymm8; \
         vpxor %ymm9,%ymm10,%ymm11; vpxor %xmm15,%xmm15,%xmm15",
    ),
    (
        "shuffles",
        "vshufps $0x1b,%ymm1,%ymm2,%ymm0; vshufpd $0x5,%ymm3,%ymm4,%ymm5; \
         vunpcklps %ymm6,%ymm7,%ymm8; vunpckhps 0x200(%rsi),%xmm9,%xmm10; \
         vunpcklpd %ymm11,%ymm12,%ymm13; vunpckhpd %ymm14,%ymm15,%ymm0; \
         vpshufd $0x4e,%ymm1,%ymm2; vpshufhw $0x1b,%ymm3,%ymm4; vpshuflw $0xb1,0x220(%rsi),%xmm5; \
         vpermilps $0x93,%ymm6,%ymm7; vpermilpd $0x6,%ymm8,%ymm9; vpermilps %ymm10,%ymm11,%ymm12; \
         vpermilpd %xmm13,%xmm14,%xmm15; vshufps $0xe4,0x240(%rsi),%xmm1,%xmm1",
    ),
    (
        "lanes",
        "vinsertf128 $1,%xmm1,%ymm2,%ymm0; vinsertf128 $0,0x200(%rsi),%ymm3,%ymm4; \
         vextractf128 $1,%ymm5,%xmm6; vextractf128 $0,%ymm7,0x40(%rdi); vextractf128 $1,%ymm8,0x50(%rdi); \
         vperm2f128 $0x21,%ymm9,%ymm10,%ymm11; vperm2f128 $0x08,0x220(%rsi),%ymm12,%ymm13; \
         vperm2f128 $0x83,%ymm14,%ymm15,%ymm14; vbroadcastss 0x204(%rsi),%ymm1; \
         vbroadcastss 0x208(%rsi),%xmm2; vbroadcastsd 0x210(%rsi),%ymm3; \
         vbroadcastf128 0x220(%rsi),%ymm4; vinserti128 $1,%xmm5,%ymm6,%ymm5; \
         vextracti128 $1,%ymm7,%xmm8; vperm2i128 $0x31,%ymm9,%ymm10,%ymm9",
    ),
    (
        "compares",
        "vcmpps $0,%ymm1,%ymm2,%ymm0; vcmpps $1,%ymm3,%ymm4,%ymm5; vcmppd $2,%ymm6,%ymm7,%ymm8; \
         vcmpps $3,%xmm9,%xmm10,%xmm11; vcmppd $4,%ymm12,%ymm13,%ymm14; vcmpps $5,0x200(%rsi),%ymm15,%ymm1; \
         vcmpss $6,%xmm2,%xmm3,%xmm4; vcmpsd $7,%xmm5,%xmm6,%xmm7; vcmpps $0x11,%ymm8,%ymm9,%ymm10; \
         vcmppd $0x1e,%ymm11,%ymm12,%ymm13; vcmpps $0x1d,%ymm14,%ymm15,%ymm0; \
         vcmpss $0x12,%xmm1,%xmm2,%xmm3; vcmpsd $0x18,%xmm4,%xmm5,%xmm6; vcmpps $0x0c,%ymm7,%ymm8,%ymm9; \
         vcmppd $0x1f,%xmm10,%xmm11,%xmm12",
    ),
    (
        "compares_all",
        "vcmpps $8,%ymm1,%ymm2,%ymm0; vcmpps $9,%ymm1,%ymm2,%ymm3; vcmpps $10,%ymm1,%ymm2,%ymm4; \
         vcmpps $11,%ymm1,%ymm2,%ymm5; vcmpps $13,%ymm1,%ymm2,%ymm6; vcmpps $14,%ymm1,%ymm2,%ymm7; \
         vcmpps $15,%ymm1,%ymm2,%ymm8; vcmpps $16,%ymm1,%ymm2,%ymm9; vcmpps $19,%ymm1,%ymm2,%ymm10; \
         vcmpps $20,%ymm1,%ymm2,%ymm11; vcmpps $21,%ymm1,%ymm2,%ymm12; vcmpps $22,%ymm1,%ymm2,%ymm13; \
         vcmpps $23,%ymm1,%ymm2,%ymm14; vcmpps $27,%ymm1,%ymm2,%ymm15",
    ),
    (
        "comi",
        "vcomiss %xmm1,%xmm0; seta %al; setp %cl; vucomiss %xmm2,%xmm3; setb %dl; \
         vcomisd 0x208(%rsi),%xmm4; sete %r8b; vucomisd %xmm5,%xmm6; setbe %r9b",
    ),
    (
        "convert",
        "vcvtps2pd %xmm1,%ymm0; vcvtpd2ps %ymm2,%xmm3; vcvtps2pd 0x200(%rsi),%xmm4; \
         vcvtpd2psy 0x220(%rsi),%xmm5; vcvtdq2ps %ymm6,%ymm7; vcvtps2dq %ymm8,%ymm9; \
         vcvttps2dq %xmm10,%xmm11; vcvtdq2pd %xmm12,%ymm13; vcvtpd2dq %ymm14,%xmm15; \
         vcvttpd2dq %xmm1,%xmm2; vcvtss2sd %xmm3,%xmm4,%xmm5; vcvtsd2ss %xmm6,%xmm7,%xmm8; \
         vcvtsi2ss %eax,%xmm9,%xmm10; vcvtsi2sd %rcx,%xmm11,%xmm12; vcvtsi2ssl 0x204(%rsi),%xmm13,%xmm14; \
         vcvttss2si %xmm15,%edx; vcvtsd2si %xmm1,%r8; vcvttsd2si 0x208(%rsi),%r9d",
    ),
    (
        "int_arith",
        "vpaddb %ymm1,%ymm2,%ymm0; vpaddw %ymm3,%ymm4,%ymm5; vpaddd 0x200(%rsi),%ymm6,%ymm7; \
         vpaddq %xmm8,%xmm9,%xmm10; vpsubb %ymm11,%ymm12,%ymm13; vpsubw %ymm14,%ymm15,%ymm0; \
         vpsubd %ymm1,%ymm2,%ymm3; vpsubq %ymm4,%ymm5,%ymm6; vpaddsb %ymm7,%ymm8,%ymm9; \
         vpaddusw %ymm10,%ymm11,%ymm12; vpsubsw %ymm13,%ymm14,%ymm15; vpsubusb %ymm0,%ymm1,%ymm2; \
         vpmullw %ymm3,%ymm4,%ymm5; vpmulhw %ymm6,%ymm7,%ymm8; vpmulhuw %ymm9,%ymm10,%ymm11; \
         vpmuludq %ymm12,%ymm13,%ymm14; vpmaddwd %ymm15,%ymm0,%ymm1; vpavgb %ymm2,%ymm3,%ymm4; \
         vpavgw %ymm5,%ymm6,%ymm7; vpsadbw %ymm8,%ymm9,%ymm10",
    ),
    (
        "int_cmp_minmax",
        "vpcmpeqb %ymm1,%ymm2,%ymm0; vpcmpeqw %ymm3,%ymm4,%ymm5; vpcmpeqd 0x200(%rsi),%ymm6,%ymm7; \
         vpcmpgtb %ymm8,%ymm9,%ymm10; vpcmpgtw %xmm11,%xmm12,%xmm13; vpcmpgtd %ymm14,%ymm15,%ymm0; \
         vpminub %ymm1,%ymm2,%ymm3; vpmaxub %ymm4,%ymm5,%ymm6; vpminsw %ymm7,%ymm8,%ymm9; \
         vpmaxsw %ymm10,%ymm11,%ymm12; vpcmpeqq %ymm13,%ymm14,%ymm15; vpcmpgtq %ymm0,%ymm1,%ymm2; \
         vpminsb %ymm3,%ymm4,%ymm5; vpminsd %ymm6,%ymm7,%ymm8; vpminuw %ymm9,%ymm10,%ymm11; \
         vpminud %ymm12,%ymm13,%ymm14; vpmaxsb %ymm15,%ymm0,%ymm1; vpmaxsd %ymm2,%ymm3,%ymm4; \
         vpmaxuw %ymm5,%ymm6,%ymm7; vpmaxud %ymm8,%ymm9,%ymm10; vpmulld %ymm11,%ymm12,%ymm13; \
         vpmuldq %ymm14,%ymm15,%ymm0",
    ),
    (
        "int_pack_unpack",
        "vpacksswb %ymm1,%ymm2,%ymm0; vpackssdw %ymm3,%ymm4,%ymm5; vpackuswb 0x200(%rsi),%ymm6,%ymm7; \
         vpackusdw %ymm8,%ymm9,%ymm10; vpunpcklbw %ymm11,%ymm12,%ymm13; vpunpckhwd %ymm14,%ymm15,%ymm0; \
         vpunpckldq %ymm1,%ymm2,%ymm3; vpunpckhqdq %ymm4,%ymm5,%ymm6; vpunpcklqdq %xmm7,%xmm8,%xmm9; \
         vpunpckhbw %ymm10,%ymm11,%ymm12; vpunpcklwd %xmm13,%xmm14,%xmm15; vpunpckhdq %ymm0,%ymm1,%ymm2",
    ),
    (
        "int_shift",
        "vpsllw $3,%ymm1,%ymm0; vpslld $17,%ymm2,%ymm3; vpsllq $33,%xmm4,%xmm5; vpsrlw $15,%ymm6,%ymm7; \
         vpsrld $40,%ymm8,%ymm9; vpsrlq $1,%ymm10,%ymm11; vpsraw $9,%ymm12,%ymm13; vpsrad $31,%ymm14,%ymm15; \
         vpslldq $5,%ymm0,%ymm1; vpsrldq $11,%ymm2,%ymm3; mov $7,%eax; vmovd %eax,%xmm4; \
         vpsllw %xmm4,%ymm5,%ymm6; vpsrld %xmm4,%ymm7,%ymm8; vpsraw %xmm4,%ymm9,%ymm10; \
         vpsrlq 0x200(%rsi),%ymm11,%ymm12; vpsllvd %ymm13,%ymm14,%ymm15; vpsrlq $57,%ymm0,%ymm0; vpsllvq %ymm0,%ymm1,%ymm2; \
         vpsrlvd %xmm3,%xmm4,%xmm5; vpsrlq $57,%ymm6,%ymm6; vpsrlvq %ymm6,%ymm7,%ymm8; vpsravd %ymm9,%ymm10,%ymm11",
    ),
    (
        "ssse3",
        "vpshufb %ymm1,%ymm2,%ymm0; vphaddw %ymm3,%ymm4,%ymm5; vphaddd %ymm6,%ymm7,%ymm8; \
         vphaddsw %ymm9,%ymm10,%ymm11; vpmaddubsw %ymm12,%ymm13,%ymm14; vphsubw %ymm15,%ymm0,%ymm1; \
         vphsubd %xmm2,%xmm3,%xmm4; vphsubsw %ymm5,%ymm6,%ymm7; vpsignb %ymm8,%ymm9,%ymm10; \
         vpsignw %ymm11,%ymm12,%ymm13; vpsignd %ymm14,%ymm15,%ymm0; vpmulhrsw %ymm1,%ymm2,%ymm3; \
         vpabsb %ymm4,%ymm5; vpabsw 0x200(%rsi),%ymm6; vpabsd %xmm7,%xmm8; \
         vpalignr $5,%ymm9,%ymm10,%ymm11; vpalignr $20,%xmm12,%xmm13,%xmm14",
    ),
    (
        "masks_extract",
        "vmovmskps %ymm1,%eax; vmovmskpd %ymm2,%ecx; vpmovmskb %ymm3,%edx; vpmovmskb %xmm4,%r8d; \
         vmovmskps %xmm5,%r9d; vpextrw $3,%xmm6,%r10d; vpinsrw $5,%eax,%xmm7,%xmm8; \
         vpextrb $9,%xmm9,%r11d; vpextrd $2,%xmm10,0x40(%rdi); vpextrq $1,%xmm11,%rbx; \
         vextractps $3,%xmm12,0x48(%rdi); vpinsrb $14,%ecx,%xmm13,%xmm14; vpinsrd $1,0x204(%rsi),%xmm15,%xmm0; \
         vpinsrq $1,%rdx,%xmm1,%xmm2; vpextrw $7,%xmm3,0x50(%rdi); vinsertps $0x9c,%xmm4,%xmm5,%xmm6; \
         vinsertps $0x30,0x208(%rsi),%xmm7,%xmm9",
    ),
    (
        "sse41",
        "vpmovsxbw %xmm1,%ymm0; vpmovsxbd 0x200(%rsi),%ymm2; vpmovsxbq %xmm3,%ymm4; \
         vpmovsxwd %xmm5,%xmm6; vpmovsxwq %xmm7,%ymm8; vpmovsxdq %xmm9,%ymm10; \
         vpmovzxbw %xmm11,%ymm12; vpmovzxbd %xmm13,%xmm14; vpmovzxwq 0x208(%rsi),%ymm15; \
         vpmovzxdq %xmm0,%ymm1; vblendps $0xa5,%ymm2,%ymm3,%ymm4; vblendpd $0x9,%ymm5,%ymm6,%ymm7; \
         vpblendw $0x3c,%ymm8,%ymm9,%ymm10; vpblendd $0x96,%ymm11,%ymm12,%ymm13; \
         vblendvps %ymm14,%ymm15,%ymm0,%ymm1; vblendvpd %xmm2,%xmm3,%xmm4,%xmm5; \
         vpblendvb %ymm6,0x220(%rsi),%ymm7,%ymm8; vphminposuw %xmm9,%xmm10; \
         vmpsadbw $0x2d,%ymm11,%ymm12,%ymm13",
    ),
    (
        "round_dp",
        "vroundps $0,%ymm1,%ymm0; vroundps $9,%ymm2,%ymm3; vroundpd $2,%ymm4,%ymm5; \
         vroundpd $11,%xmm6,%xmm7; vroundss $1,%xmm8,%xmm9,%xmm10; vroundsd $4,0x208(%rsi),%xmm11,%xmm12; \
         vdpps $0xf1,%ymm13,%ymm14,%ymm15; vdpps $0x73,%xmm0,%xmm1,%xmm2; vdppd $0x31,%xmm3,%xmm4,%xmm5;",
    ),
    (
        "ptest",
        "vptest %ymm1,%ymm0; setz %al; setc %cl; vptest %xmm2,%xmm3; setz %dl; setc %r8b; \
         vtestps %ymm4,%ymm5; setz %r9b; setc %r10b; vtestpd %xmm6,%xmm7; setz %r11b; setc %bl; \
         vptest %ymm8,%ymm8; setz %r12b; seta %r13b; xor %r15d,%r15d",
    ),
    (
        "avx2_perm",
        "vpermd %ymm1,%ymm2,%ymm0; vpermps 0x200(%rsi),%ymm3,%ymm4; vpermq $0x1b,%ymm5,%ymm6; \
         vpermpd $0xd8,%ymm7,%ymm8; vpbroadcastb %xmm9,%ymm10; vpbroadcastw 0x204(%rsi),%xmm11; \
         vpbroadcastd %xmm12,%ymm13; vpbroadcastq 0x208(%rsi),%ymm14; vbroadcasti128 0x220(%rsi),%ymm15; \
         vbroadcastss %xmm1,%ymm2; vbroadcastsd %xmm3,%ymm4",
    ),
    (
        "maskmov",
        "vmaskmovps 0x200(%rsi),%ymm1,%ymm0; vmaskmovpd 0x220(%rsi),%xmm2,%xmm3; \
         vmaskmovps %ymm4,%ymm5,0x40(%rdi); vmaskmovpd %ymm6,%ymm7,0x80(%rdi); \
         vpmaskmovd 0x240(%rsi),%ymm8,%ymm9; vpmaskmovq %xmm10,%xmm11,0xc0(%rdi)",
    ),
    (
        "gather",
        "lea 0x200(%rsi),%rbx; vpcmpeqd %ymm1,%ymm1,%ymm1; mov $0x00030001,%eax; vmovd %eax,%xmm2; \
         vpmovzxwd %xmm2,%ymm2; vpgatherdd %ymm1,(%rbx,%ymm2,4),%ymm0; \
         vpcmpeqd %ymm3,%ymm3,%ymm3; vgatherdps %ymm3,0x8(%rbx,%ymm2,8),%ymm4; \
         vpcmpeqq %ymm5,%ymm5,%ymm5; vpmovzxdq %xmm2,%ymm6; vpgatherqq %ymm5,(%rbx,%ymm6,8),%ymm7; \
         vpcmpeqd %xmm8,%xmm8,%xmm8; vpsrld $1,%xmm8,%xmm8; vpgatherdq %xmm8,(%rbx,%xmm2,2),%xmm9; \
         vmovdqa %ymm11,%ymm10; vgatherqps %xmm10,0x10(%rbx,%ymm6,4),%xmm12; \
         vpcmpeqd %xmm13,%xmm13,%xmm13; vgatherdpd %xmm13,(%rbx,%xmm2,8),%xmm14",
    ),
    (
        "fma_ps",
        "vfmadd132ps %ymm1,%ymm2,%ymm0; vfmadd213ps %ymm3,%ymm4,%ymm5; vfmadd231ps 0x200(%rsi),%ymm6,%ymm7; \
         vfmsub132ps %xmm8,%xmm9,%xmm10; vfmsub213ps %ymm11,%ymm12,%ymm13; vfmsub231ps %ymm14,%ymm15,%ymm0; \
         vfnmadd132ps %ymm1,%ymm2,%ymm3; vfnmadd213ps %ymm4,%ymm5,%ymm6; vfnmadd231ps %ymm7,%ymm8,%ymm9; \
         vfnmsub132ps %ymm10,%ymm11,%ymm12; vfnmsub213ps %xmm13,%xmm14,%xmm15; vfnmsub231ps %ymm0,%ymm1,%ymm2; \
         vfmaddsub231ps %ymm3,%ymm4,%ymm5; vfmsubadd213ps %ymm6,%ymm7,%ymm8",
    ),
    (
        "fma_pd",
        "vfmadd132pd %ymm1,%ymm2,%ymm0; vfmadd213pd %ymm3,%ymm4,%ymm5; vfmadd231pd 0x200(%rsi),%ymm6,%ymm7; \
         vfmsub132pd %xmm8,%xmm9,%xmm10; vfmsub213pd %ymm11,%ymm12,%ymm13; vfmsub231pd %ymm14,%ymm15,%ymm0; \
         vfnmadd132pd %ymm1,%ymm2,%ymm3; vfnmadd213pd %ymm4,%ymm5,%ymm6; vfnmadd231pd %ymm7,%ymm8,%ymm9; \
         vfnmsub132pd %ymm10,%ymm11,%ymm12; vfnmsub213pd %xmm13,%xmm14,%xmm15; vfnmsub231pd %ymm0,%ymm1,%ymm2; \
         vfmaddsub132pd %ymm3,%ymm4,%ymm5; vfmsubadd231pd %xmm6,%xmm7,%xmm8",
    ),
    (
        "fma_scalar",
        "vfmadd132ss %xmm1,%xmm2,%xmm0; vfmadd213sd %xmm3,%xmm4,%xmm5; vfmadd231ss 0x204(%rsi),%xmm6,%xmm7; \
         vfmsub132sd %xmm8,%xmm9,%xmm10; vfmsub213ss %xmm11,%xmm12,%xmm13; vfmsub231sd 0x208(%rsi),%xmm14,%xmm15; \
         vfnmadd132ss %xmm1,%xmm2,%xmm3; vfnmadd231sd %xmm4,%xmm5,%xmm6; vfnmsub213ss %xmm7,%xmm8,%xmm9; \
         vfnmsub231sd %xmm10,%xmm11,%xmm12",
    ),
    (
        "f16c",
        "vcvtph2ps %xmm1,%ymm0; vcvtph2ps 0x200(%rsi),%xmm2; vcvtps2ph $0,%ymm3,%xmm4; \
         vcvtps2ph $1,%xmm5,0x40(%rdi); vcvtps2ph $2,%ymm6,0x50(%rdi); vcvtps2ph $3,%xmm7,%xmm8; \
         vcvtps2ph $4,%ymm9,%xmm10",
    ),
    (
        "zero_upper",
        "vaddps %xmm1,%xmm2,%xmm3; vzeroupper; vmovdqu %ymm0,0(%rdi); vmovdqu %ymm3,0x20(%rdi); \
         vmovdqu 0x40(%rsi),%ymm4; vzeroall; vmovdqu %ymm4,0x40(%rdi)",
    ),
    (
        "legacy_keeps_upper",
        "addps %xmm1,%xmm0; movaps 0x200(%rsi),%xmm2; pxor %xmm3,%xmm3; cvtsi2sd %eax,%xmm4; \
         pshufd $0x1b,%xmm5,%xmm6; vaddps %xmm7,%xmm8,%xmm9",
    ),
    (
        "bmi",
        "andn %rax,%rcx,%rdx; setz %r8b; bextr %rcx,%rax,%r9; bextr %ecx,0x204(%rsi),%r10d; \
         blsi %rax,%r11; setc %bl; blsmsk %ecx,%r12d; blsr %rdx,%r13; setc %r14b; \
         bzhi %rcx,%rax,%r15; tzcnt %rax,%rcx; lzcnt %edx,%eax; test %ebx,%ebx",
    ),
    (
        "bmi2",
        "pdep %rcx,%rax,%rdx; pext %rcx,%rax,%r8; pdep %ecx,%eax,%r9d; pext 0x204(%rsi),%ecx,%r10d; \
         mulx %rcx,%r11,%r12; mulx %ecx,%r13d,%r14d; rorx $13,%rax,%r15; rorx $3,%ecx,%ebx; \
         sarx %rcx,%rax,%rdx; shlx %ecx,%eax,%r8d; shrx %rcx,0x208(%rsi),%r9",
    ),
    (
        "sse4_legacy",
        "pmovsxbw %xmm1,%xmm0; pmovzxdq 0x200(%rsi),%xmm2; pblendvb %xmm3,%xmm4; blendvps %xmm5,%xmm6; \
         blendvpd 0x220(%rsi),%xmm7; ptest %xmm8,%xmm9; setz %al; setc %cl; pminsd %xmm10,%xmm11; \
         pmaxud %xmm12,%xmm13; pmulld %xmm14,%xmm15; pcmpgtq %xmm1,%xmm2; packusdw %xmm3,%xmm4; \
         roundps $1,%xmm5,%xmm6; roundsd $3,%xmm7,%xmm8; blendps $5,%xmm9,%xmm10; pblendw $0x81,%xmm11,%xmm12; \
         insertps $0x4a,%xmm13,%xmm14; pextrb $3,%xmm15,%edx; pinsrq $1,%rax,%xmm1; dpps $0xff,%xmm2,%xmm3; \
         dppd $0x33,%xmm4,%xmm5; mpsadbw $5,%xmm6,%xmm7; phminposuw %xmm8,%xmm9; xor %r15d,%r15d",
    ),
    (
        "sse42_strings",
        "pcmpistri $0x0c,%xmm1,%xmm0; mov %ecx,0x40(%rdi); pushf; pop %rax; mov %eax,0x44(%rdi); \
         pcmpistrm $0x44,%xmm2,%xmm3; vmovdqu %xmm0,0x50(%rdi); mov $5,%eax; mov $9,%edx; \
         pcmpestri $0x04,%xmm4,%xmm5; mov %ecx,0x60(%rdi); pcmpestrm $0x18,0x200(%rsi),%xmm6; \
         vmovdqu %xmm0,0x70(%rdi); vpcmpistri $0x00,%xmm7,%xmm8; mov %ecx,0x80(%rdi); \
         mov $-3,%eax; mov $20,%edx; vpcmpestri $0x6d,%xmm9,%xmm10; mov %ecx,0x84(%rdi); \
         pcmpistri $0x3a,%xmm11,%xmm12; mov %ecx,0x88(%rdi)",
    ),
    (
        "crc_movbe",
        "crc32b %al,%ecx; crc32w %dx,%ecx; crc32l %r8d,%ecx; crc32q %r9,%rcx; crc32l 0x204(%rsi),%edx; \
         movbe 0x208(%rsi),%r10; movbe %r11d,0x40(%rdi); movbe 0x210(%rsi),%bx",
    ),
    (
        "xsave",
        "lea 0x500(%rdi),%rbx; and $-64,%rbx; xor %eax,%eax; mov $8,%ecx; \
         2: mov %rax,0x1f8(%rbx,%rcx,8); dec %ecx; jnz 2b; mov $7,%eax; xor %edx,%edx; \
         xsave (%rbx); vpxor %ymm0,%ymm0,%ymm0; vaddps %ymm1,%ymm1,%ymm1; xrstor (%rbx); \
         xor %ecx,%ecx; xgetbv; mov %eax,0x10(%rdi); mov %edx,0x14(%rdi); \
         mov $104,%ecx; xor %eax,%eax; 3: mov %rax,-8(%rbx,%rcx,8); dec %ecx; jnz 3b",
    ),
    (
        // XSAVE's header writes: XSTATE_BV for RFBM = 4 over all-ones bits, XCOMP_BV; MXCSR
        "xsave_header",
        "lea 0x500(%rdi),%rbx; and $-64,%rbx; mov $-1,%rax; mov %rax,0x200(%rbx); \
         mov %rax,0x208(%rbx); mov %rax,0x18(%rbx); mov $4,%eax; xor %edx,%edx; xsave (%rbx); \
         mov 0x200(%rbx),%r8; mov 0x208(%rbx),%r9; mov 0x18(%rbx),%r10; mov 0x240(%rbx),%r11; \
         mov $104,%ecx; xor %eax,%eax; 3: mov %rax,-8(%rbx,%rcx,8); dec %ecx; jnz 3b",
    ),
    (
        "loop",
        "mov $6,%ecx; 1: vfmadd231ps %ymm1,%ymm2,%ymm0; vaddps %ymm3,%ymm0,%ymm3; vmulpd %ymm4,%ymm5,%ymm4; \
         vpaddd %ymm6,%ymm7,%ymm7; vpermilps $0x39,%ymm3,%ymm3; dec %ecx; jnz 1b; vmovups %ymm0,0(%rdi)",
    ),
    // legacy forms emu-perf translates (x86-emulator.md 10.25), and copies of upper halves
    // across integer code, aliases and zero idioms
    (
        "hops_legacy_perf",
        "haddpd %xmm1,%xmm0; haddps %xmm2,%xmm3; hsubpd 0x200(%rsi),%xmm4; hsubps %xmm5,%xmm6; \
         pmaddwd %xmm7,%xmm8; pmulhw 0x210(%rsi),%xmm9; pmulhuw %xmm10,%xmm11; \
         insertps $0x5c,%xmm12,%xmm13; insertps $0xe3,0x204(%rsi),%xmm14; insertps $0x0f,%xmm1,%xmm15; \
         pmovzxwq 0x202(%rsi),%xmm1; pmovsxbq %xmm2,%xmm3; pmuldq %xmm4,%xmm5; pcmpeqq %xmm6,%xmm7; \
         extractps $1,%xmm8,%eax; pextrq $1,%xmm9,%rcx; pextrw $5,%xmm10,0x40(%rdi); \
         pinsrd $3,%edx,%xmm11; pinsrb $14,0x207(%rsi),%xmm12; pblendw $0x3c,0x220(%rsi),%xmm13",
    ),
    (
        // Helper forms a CPU renderer runs
        "render_helper_forms",
        "crc32q %rcx,%rax; crc32b %dl,%eax; crc32l 0x204(%rsi),%r8d; crc32w %cx,%edx; crc32b %ah,%ebx; \
         shlx %ecx,%eax,%r9d; sarx %rdx,%rax,%r10; shrx %ecx,0x204(%rsi),%r11d; shlx %r8,%r9,%r9; \
         vcvttpd2dq %ymm1,%xmm2; vcvtpd2dq %xmm3,%xmm4; vcvttpd2dqy 0x220(%rsi),%xmm5; \
         vcvtps2pd %xmm6,%ymm7; vcvtps2pd 0x200(%rsi),%xmm8; vcvtps2pd 0x210(%rsi),%ymm0; \
         vpmovsxwd %xmm9,%ymm10; vpmovzxbq 0x204(%rsi),%ymm11; vpmovzxbd %xmm12,%ymm13; \
         vpmovsxdq %xmm13,%ymm13; vpinsrb $7,%eax,%xmm14,%xmm15; vpextrb $3,%xmm1,%edx; \
         vinsertps $0x9c,0x204(%rsi),%xmm2,%xmm3; insertps $0x30,%xmm4,%xmm5; pmovzxbd %xmm6,%xmm7; \
         blendps $0xa,%xmm8,%xmm9; packusdw 0x220(%rsi),%xmm10",
    ),
    (
        "copies",
        "vaddps %ymm1,%ymm2,%ymm3; add %rcx,%rax; vmovaps %ymm3,%ymm4; vfmadd231ps %ymm1,%ymm2,%ymm3; \
         vfnmadd231pd %ymm5,%ymm6,%ymm4; vxorps %ymm7,%ymm7,%ymm7; vaddps %ymm7,%ymm4,%ymm8; \
         vpsubq %ymm9,%ymm9,%ymm9; vpaddq %ymm9,%ymm8,%ymm10; vfmadd231pd 0x200(%rsi),%ymm10,%ymm11; \
         vmulpd %ymm11,%ymm3,%ymm12; vdivpd %ymm12,%ymm4,%ymm13; vsubps 0x220(%rsi),%ymm13,%ymm14; \
         vpermpd $0xd8,0x220(%rsi),%ymm15; psignb %xmm1,%xmm2; psignd 0x200(%rsi),%xmm3; psignw %xmm4,%xmm4",
    ),
];

fn modes() -> Vec<(&'static str, Mode, Config)> {
    vec![
        ("interp", Mode::Interp, Config::default()),
        ("jit", Mode::Jit, Config::default()),
        (
            "jit-tso-rcpc",
            Mode::Jit,
            Config {
                tso: Tso::Rcpc,
                ..Config::default()
            },
        ),
        (
            "jit-tso-fence",
            Mode::Jit,
            Config {
                tso: Tso::Fence,
                ..Config::default()
            },
        ),
        (
            "jit-avxq",
            Mode::Jit,
            Config {
                avxq: vmmate_x86::jit::AVXQ_ALL,
                native_forms: true,
                ycache_loop: true,
                ..Config::default()
            },
        ),
        (
            "jit-vra",
            Mode::Jit,
            Config {
                vra: true,
                avxq: vmmate_x86::jit::AVXQ_ALL,
                native_forms: true,
                ycache_loop: true,
                statemap: true,
                ywb: true,
                maddubs_keep: true,
                shuf_single: true,
                ..Config::default()
            },
        ),
        (
            "jit-vra-noywb-de",
            Mode::Jit,
            Config {
                vra: true,
                avxq: vmmate_x86::jit::AVXQ_ALL,
                native_forms: true,
                ywb: false,
                exact_de: true,
                ..Config::default()
            },
        ),
    ]
}

fn assemble(snips: &[(String, String)]) -> testkit::Object {
    let (pro, epi) = (prologue(), epilogue());
    let src: String = snips
        .iter()
        .map(|(name, body)| {
            format!(
                ".globl _{name}\n_{name}:\n{}\n",
                format!("{pro}; {body}; {epi}").replace("; ", "\n")
            )
        })
        .chain(std::iter::once(".globl _zz_end\n_zz_end:\n".to_string()))
        .collect();
    testkit::assemble(&src).expect("assemble snippets")
}

/// Special single and double values.
const S32: &[u32] = &[
    0x7fc0_0000,
    0xffc0_0000,
    0x7fa0_0001,
    0xff80_0101,
    0x7f80_0000,
    0xff80_0000,
    0,
    0x8000_0000,
    0x0000_0001,
    0x8040_0000,
    0x0080_0000,
    0x3f80_0000,
    0xbf80_0000,
    0x7f7f_ffff,
    0x4f00_0000,
    0xcf00_0000,
    0x3f00_0000,
    0x4040_0000,
    0x4b80_0000,
    0x3380_0000,
    0x477f_e000,
    0x4780_0000,
    0x387f_c000,
    0x3300_0000,
];
const S64: &[u64] = &[
    0x7ff8_0000_0000_0000,
    0xfff8_0000_0000_0000,
    0x7ff4_0000_0000_0001,
    0xfff0_0000_0000_0010,
    0x7ff0_0000_0000_0000,
    0xfff0_0000_0000_0000,
    0,
    0x8000_0000_0000_0000,
    1,
    0x8008_0000_0000_0000,
    0x3ff0_0000_0000_0000,
    0xbff0_0000_0000_0000,
    0x41e0_0000_0000_0000,
    0xc1e0_0000_0020_0000,
    0x3fe0_0000_0000_0000,
    0x4330_0000_0000_0001,
    0x7fef_ffff_ffff_ffff,
];

/// 4096 bytes: per 8-byte slot, random bytes, two special singles or a special double.
fn input(rng: &mut Rng) -> Vec<u8> {
    let mut d = Vec::with_capacity(4096);
    while d.len() < 4096 {
        let v = match rng.below(5) {
            0 | 1 => rng.u64(),
            2 | 3 => *rng.pick(S32) as u64 | (*rng.pick(S32) as u64) << 32,
            _ => *rng.pick(S64),
        };
        d.extend_from_slice(&v.to_le_bytes());
    }
    d
}

/// Run every case against the oracle in every mode; returns the mismatches.
/// The differences between the oracle's and the emulator's final states. Two known
/// deviations are let through:
/// - MXCSR.UE where Rosetta has none: x86 detects tininess after rounding, the host FPU (and so
///   the emulator's SSE and AVX arithmetic alike) before it, so a result that rounds up to the
///   smallest normal raises UE here only (x86-emulator.md 10.24);
/// - `hops` cases (ADDSUB/HSUB): NaNs that differ only in their sign (Rosetta flips the sign of
///   a NaN the subtracting lanes propagate from the second operand; testkit::diff_with).
fn diff(
    want: &(testkit::Snap, Vec<u8>),
    got: &(testkit::Snap, Vec<u8>),
    mask: u64,
    hops: bool,
) -> String {
    let mut g = got.clone();
    if (g.0.mxcsr ^ want.0.mxcsr) & 0xffff == 0x10 && g.0.mxcsr & 0x10 != 0 {
        g.0.mxcsr &= !0x10;
    }
    if hops {
        for k in (0..g.1.len().min(want.1.len())).step_by(4) {
            let w = |d: &[u8]| u32::from_le_bytes(d[k..k + 4].try_into().unwrap_or([0; 4]));
            if testkit::nan_sign_only(w(&want.1), w(&g.1)) {
                g.1[k..k + 4].copy_from_slice(&want.1[k..k + 4]);
            }
        }
    }
    testkit::diff_with(want, &g, mask, hops)
}

fn check(
    oracle: &mut GoldenOracle,
    obj: &testkit::Object,
    names: &[String],
    seeds: u64,
) -> Vec<String> {
    check_mask(oracle, obj, names, seeds, fl::ARITH)
}

fn check_mask(
    oracle: &mut GoldenOracle,
    obj: &testkit::Object,
    names: &[String],
    seeds: u64,
    mask: u64,
) -> Vec<String> {
    let mut failures = Vec::new();
    for name in names {
        let code = obj.func(name);
        for seed in 1..=seeds {
            // (ad-hoc cases: the inputs of the stream they bisect, VMMATE_AVX_INPUTS)
            let len = std::env::var("VMMATE_AVX_INPUTS")
                .ok()
                .and_then(|v| v.parse().ok())
                .filter(|_| name.starts_with("adhoc"))
                .unwrap_or(code.len() as u64);
            let mut rng = Rng(seed * 0x9e37_79b9 + len);
            let data = input(&mut rng);
            let snap = testkit::random_snap(&mut rng, data.len() as u64);
            let case = Case {
                name,
                code,
                data: &data,
                snap,
                flag_mask: fl::ARITH,
            };
            let want = match oracle.run(code, &data, &snap) {
                Ok(w) => w,
                Err(sig) => {
                    failures.push(format!(
                        "{name} seed {seed}: faulted under Rosetta ({sig})\n"
                    ));
                    continue;
                }
            };
            for (mname, mode, cfg) in modes() {
                match testkit::run_emulated(&case, mode, cfg) {
                    Ok(got) => {
                        let d = diff(&want, &got, mask, name.starts_with("hops"));
                        if !d.is_empty() {
                            let mut d = d;
                            if std::env::var("VMMATE_AVX_VERBOSE").is_ok() {
                                for r in 0..16 {
                                    d += &format!(
                                        "  in xmm{r} {:x?} / oracle {:x?} / emu {:x?}\n",
                                        snap.xmm[r], want.0.xmm[r], got.0.xmm[r]
                                    );
                                }
                                d += &format!("  data in {:x?}\n", &data[0x100..0x300]);
                            }
                            failures.push(format!("{name} seed {seed} [{mname}]:\n{d}"));
                        }
                    }
                    Err(f) => failures.push(format!("{name} seed {seed} [{mname}]: fault {f:?}\n")),
                }
            }
        }
    }
    failures
}

/// Fail with the first mismatch of each case (cases fail in every mode alike, mostly).
fn report(failures: &[String]) {
    let mut seen = std::collections::BTreeSet::new();
    let firsts: Vec<&String> = failures
        .iter()
        .filter(|f| seen.insert(f.split(' ').next().unwrap_or("").to_string()))
        .take(400)
        .collect();
    assert!(
        failures.is_empty(),
        "{} mismatches in {} cases (the first of each):\n{}",
        failures.len(),
        seen.len(),
        firsts
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("")
    );
}

#[test]
fn avx_snippets_match_rosetta() {
    let _g = testkit::lock();
    let Some(mut oracle) = GoldenOracle::start("avx") else {
        return;
    };
    let only = std::env::var("VMMATE_AVX_ONLY").unwrap_or_default();
    let mut snips: Vec<(String, String)> = SNIPPETS
        .iter()
        .filter(|(n, _)| only.is_empty() || only.split(',').any(|o| o == *n))
        .map(|(n, b)| (n.to_string(), b.to_string()))
        .collect();
    // (debugging: an ad-hoc snippet, live oracle only)
    if let Ok(body) = std::env::var("VMMATE_AVX_SNIPPET") {
        snips = body
            .split("||")
            .enumerate()
            .map(|(k, b)| (format!("adhoc{k}"), b.trim().to_string()))
            .collect();
    }
    let obj = assemble(&snips);
    let names: Vec<String> = snips.iter().map(|s| s.0.clone()).collect();
    let failures = check(&mut oracle, &obj, &names, 6);
    report(&failures);
}

/// Random streams: `{y}` YMM registers, `{x}` XMM, `{m}`/`{n}` 32/16-byte memory (any
/// alignment), `{a}` 32-byte aligned memory, `{s}`/`{q}` 4/8-byte memory, `{r}`/`{R}` 32/64-bit
/// GPRs, `{i}` an immediate byte, `{c}` a compare predicate.
const FORMS: &[&str] = &[
    "vmovaps {y},{y}",
    "vmovups {m},{y}",
    "vmovups {y},{m}",
    "vmovaps {a},{y}",
    "vmovdqu {n},{x}",
    "vmovss {s},{x}",
    "vmovsd {x},{x},{x}",
    "vmovq {q},{x}",
    "vmovd {r},{x}",
    "vaddps {y},{y},{y}",
    "vaddps {m},{y},{y}",
    "vsubpd {y},{y},{y}",
    "vmulps {x},{x},{x}",
    "vmulpd {m},{y},{y}",
    "vdivps {y},{y},{y}",
    "vminpd {y},{y},{y}",
    "vmaxps {n},{x},{x}",
    "vsqrtps {y},{y}",
    "vsqrtpd {m},{y}",
    "vaddss {x},{x},{x}",
    "vmulsd {q},{x},{x}",
    "vdivss {s},{x},{x}",
    "vandps {y},{y},{y}",
    "vxorpd {m},{y},{y}",
    "vorps {x},{x},{x}",
    "vandnpd {y},{y},{y}",
    "vshufps ${i},{y},{y},{y}",
    "vshufpd ${i},{m},{y},{y}",
    "vunpcklps {y},{y},{y}",
    "vunpckhpd {y},{y},{y}",
    "vpermilps ${i},{y},{y}",
    "vpermilpd ${i},{y},{y}",
    "vpermilps {y},{y},{y}",
    "vblendps ${i},{y},{y},{y}",
    "vblendvps {y},{y},{y},{y}",
    "vblendvpd {x},{x},{x},{x}",
    "vcmpps ${c},{y},{y},{y}",
    "vcmppd ${c},{m},{y},{y}",
    "vcmpss ${c},{x},{x},{x}",
    "vinsertf128 $1,{x},{y},{y}",
    "vinsertf128 $0,{n},{y},{y}",
    "vextractf128 $1,{y},{x}",
    "vperm2f128 ${i},{y},{y},{y}",
    "vbroadcastss {s},{y}",
    "vbroadcastsd {q},{y}",
    "vbroadcastss {x},{y}",
    "vcvtdq2ps {y},{y}",
    "vcvtps2dq {y},{y}",
    "vcvttps2dq {m},{y}",
    "vcvtps2pd {x},{y}",
    "vcvtpd2ps {y},{x}",
    "vcvtdq2pd {x},{y}",
    "vcvttpd2dq {y},{x}",
    "vcvtss2sd {x},{x},{x}",
    "vfmadd231ps {y},{y},{y}",
    "vfmadd213pd {m},{y},{y}",
    "vfmsub132ps {y},{y},{y}",
    "vfnmadd231pd {y},{y},{y}",
    "vfnmsub213ps {x},{x},{x}",
    "vfmadd231ss {x},{x},{x}",
    "vfmsub213sd {q},{x},{x}",
    "vpaddd {y},{y},{y}",
    "vpaddb {m},{y},{y}",
    "vpsubw {y},{y},{y}",
    "vpmulld {y},{y},{y}",
    "vpmullw {y},{y},{y}",
    "vpmuludq {y},{y},{y}",
    "vpminsd {y},{y},{y}",
    "vpmaxub {y},{y},{y}",
    "vpcmpeqb {y},{y},{y}",
    "vpcmpgtd {m},{y},{y}",
    "vpand {y},{y},{y}",
    "vpxor {y},{y},{y}",
    "vpor {x},{x},{x}",
    "vpshufb {y},{y},{y}",
    "vpshufd ${i},{y},{y}",
    "vpalignr ${i},{y},{y},{y}",
    "vpunpcklbw {y},{y},{y}",
    "vpackssdw {y},{y},{y}",
    "vpackuswb {y},{y},{y}",
    "vpslld ${i},{y},{y}",
    "vpsrlq ${i},{y},{y}",
    "vpsraw ${i},{y},{y}",
    "vpsrldq ${i},{y},{y}",
    "vpsllvd {y},{y},{y}",
    "vpsrlq $57,{y},%ymm15; vpsrlvq %ymm15,{y},{y}",
    "vpermd {y},{y},{y}",
    "vpermq ${i},{y},{y}",
    "vpbroadcastd {x},{y}",
    "vpbroadcastb {s},{y}",
    "vpmovzxbw {x},{y}",
    "vpmovsxdq {n},{y}",
    "vpblendd ${i},{y},{y},{y}",
    "vpblendvb {y},{y},{y},{y}",
    "vpmovmskb {y},{r}",
    "vmovmskps {y},{r}",
    "vroundps ${i},{y},{y}",
    "vhaddps {y},{y},{y}",
    "vpabsw {y},{y}",
    "vpsadbw {y},{y},{y}",
    "vzeroupper",
    "addps {x},{x}",
    "mulsd {x},{x}",
    "pshufd ${i},{x},{x}",
    "andn {R},{R},{R}",
    "bextr {r},{r},{r}",
    "blsr {R},{R}",
    "bzhi {R},{R},{R}",
    "pdep {R},{R},{R}",
    "pext {r},{r},{r}",
    "shlx {R},{R},{R}",
    "sarx {r},{r},{r}",
    "rorx ${i},{R},{R}",
];

fn random_stream(rng: &mut Rng, n: usize) -> String {
    let regs32 = ["%eax", "%ecx", "%edx", "%r8d", "%r9d", "%r10d", "%r11d"];
    let regs64 = ["%rax", "%rcx", "%rdx", "%r8", "%r9", "%r10", "%r11"];
    let mut out = Vec::new();
    for _ in 0..n {
        let f = *rng.pick(FORMS);
        // memory inputs RSI + 0x200..0x2e0, outputs RDI + 0..0x1c0
        let mem = |rng: &mut Rng, align: u64| {
            if rng.below(3) == 0 {
                format!("{}(%rdi)", align * rng.below(0x1c0 / align))
            } else {
                format!("{}(%rsi)", 0x200 + align * rng.below(0xe0 / align))
            }
        };
        let mut s = f.to_string();
        while let Some(p) = s.find('{') {
            let k = &s[p..p + 3];
            let v = match k {
                "{y}" => format!("%ymm{}", rng.below(16)),
                "{x}" => format!("%xmm{}", rng.below(16)),
                "{m}" | "{n}" => {
                    let al = if rng.below(2) == 0 { 1 } else { 4 };
                    mem(rng, al)
                }
                "{a}" => mem(rng, 32),
                "{s}" => mem(rng, 4),
                "{q}" => mem(rng, 8),
                "{r}" => rng.pick(&regs32).to_string(),
                "{R}" => rng.pick(&regs64).to_string(),
                "{c}" => rng.below(32).to_string(),
                _ => match rng.below(3) {
                    0 => rng.below(8),
                    1 => rng.below(40),
                    _ => rng.below(256),
                }
                .to_string(),
            };
            s.replace_range(p..p + 3, &v);
        }
        out.push(s);
    }
    out.join("; ")
}

#[test]
fn random_avx_streams_match_rosetta() {
    let _g = testkit::lock();
    let Some(mut oracle) = GoldenOracle::start("avx_random") else {
        return;
    };
    let n: usize = std::env::var("VMMATE_AVX_STREAMS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(64);
    let mut rng = Rng(0x6176_785f_7261_6e64);
    let snips: Vec<(String, String)> = (0..n)
        .map(|k| (format!("r{k}"), random_stream(&mut rng, 24)))
        .collect();
    let obj = assemble(&snips);
    // (debugging: the streams, one per line, with their code lengths: VMMATE_AVX_INPUTS)
    if let Ok(path) = std::env::var("VMMATE_AVX_DUMP") {
        let text: String = snips
            .iter()
            .map(|(n, b)| format!("{n}\t{}\t{b}\n", obj.func(n).len()))
            .collect();
        let _ = std::fs::write(path, text);
    }
    let names: Vec<String> = snips.iter().map(|s| s.0.clone()).collect();
    let failures = check(&mut oracle, &obj, &names, 2);
    report(&failures);
}

// ---------------------------------------------------------------------------------------------
// Without the oracle

/// The decoder's #UD rules: LOCK/66/F2/F3/REX before VEX, vvvv where none is allowed, VEX.L
/// where it must be 0 or 1.
#[test]
fn vex_prefix_rules() {
    use vmmate_x86::decode::{decode, decode32};
    // vaddps ymm0, ymm1, ymm2: C5 F4 58 C2
    assert!(decode(&[0xc5, 0xf4, 0x58, 0xc2], 0).is_ok());
    for p in [0xf0u8, 0x66, 0xf2, 0xf3, 0x40, 0x48] {
        assert!(
            decode(&[p, 0xc5, 0xf4, 0x58, 0xc2], 0).is_err(),
            "prefix {p:#x} before VEX"
        );
    }
    // a segment prefix is fine
    assert!(decode(&[0x64, 0xc5, 0xf4, 0x58, 0xc2], 0).is_ok());
    // vmovaps ymm0, ymm1 with vvvv != 1111b: #UD
    assert!(decode(&[0xc5, 0xfc, 0x28, 0xc1], 0).is_ok());
    assert!(decode(&[0xc5, 0xf4, 0x28, 0xc1], 0).is_err());
    // vmovd xmm0, eax with VEX.L = 1: #UD
    assert!(decode(&[0xc5, 0xf9, 0x6e, 0xc0], 0).is_ok());
    assert!(decode(&[0xc5, 0xfd, 0x6e, 0xc0], 0).is_err());
    // vperm2f128 needs VEX.L = 1
    assert!(decode(&[0xc4, 0xe3, 0x6d, 0x06, 0xc1, 0x20], 0).is_ok());
    assert!(decode(&[0xc4, 0xe3, 0x69, 0x06, 0xc1, 0x20], 0).is_err());
    // 32-bit mode: C5 with a ModRM-looking second byte is LDS (unsupported), with the top
    // bits 11 it is VEX
    assert!(decode32(&[0xc5, 0xf4, 0x58, 0xc2], 0).is_ok());
    assert!(decode32(&[0xc5, 0x34, 0x58, 0xc2], 0).is_err());
    let i = decode(&[0xc4, 0x41, 0x74, 0x58, 0xc2], 0).unwrap();
    assert_eq!((i.vex, i.vreg, i.len), (2, 1, 5));
    // VCMPPS takes imm8[4:0] only
    let i = decode(&[0xc5, 0xf4, 0xc2, 0xc2, 0x25], 0).unwrap();
    assert_eq!(i.ops[2], vmmate_x86::decode::Operand::Imm(5));
    // CLWB (66 0F AE /6), PTWRITE (F3 0F AE /4), 66 XGETBV: not XSAVEOPT/XSAVE/XGETBV
    use vmmate_x86::decode::Op;
    for b in [
        &[0x66u8, 0x0f, 0xae, 0x30][..],
        &[0xf3, 0x0f, 0xae, 0x20],
        &[0x66, 0x0f, 0x01, 0xd0],
    ] {
        assert!(
            decode(b, 0).map_or(true, |i| !matches!(i.op, Op::Xsave(_) | Op::Xgetbv)),
            "{b:x?}"
        );
    }
}

/// XSAVE/XRSTOR round trip and the header, in every mode (XSAVEC's compacted form too).
#[test]
fn xsave_layout() {
    let _g = testkit::lock();
    let body = "lea 0x1c0(%rdi),%rbx; and $-64,%rbx; xor %eax,%eax; mov $8,%ecx; \
                2: mov %rax,0x1f8(%rbx,%rcx,8); mov %rax,0x5f8(%rbx,%rcx,8); dec %ecx; jnz 2b; \
                mov $7,%eax; xor %edx,%edx; vpcmpeqd %ymm5,%ymm5,%ymm5; xsave (%rbx); xsavec 0x400(%rbx); \
                mov $-1,%r14; mov %r14,0x220(%rbx); xrstor (%rbx); \
                mov 0x200(%rbx),%r8; mov 0x208(%rbx),%r9; mov 0x600(%rbx),%r10; mov 0x608(%rbx),%r11; \
                mov 0x290(%rbx),%r12; mov 0x298(%rbx),%r13; vzeroall; xrstor 0x400(%rbx); \
                vmovdqu %ymm5,0x40(%rdi)";
    let obj = assemble(&[("t".to_string(), body.to_string())]);
    let code = obj.func("t");
    let mut rng = Rng(5);
    let data = input(&mut rng);
    let snap = testkit::random_snap(&mut rng, data.len() as u64);
    let case = Case {
        name: "t",
        code,
        data: &data,
        snap,
        flag_mask: fl::ARITH,
    };
    let mut first: Option<(testkit::Snap, Vec<u8>)> = None;
    for (mname, mode, cfg) in modes() {
        let mut got = testkit::run_emulated(&case, mode, cfg).expect("run");
        got.0.mxcsr &= !testkit::NO_DE;
        let s = &got.0;
        assert_eq!(s.gpr[8], 7, "[{mname}] XSTATE_BV");
        assert_eq!(s.gpr[9], 0, "[{mname}] XCOMP_BV (standard form)");
        assert_eq!(s.gpr[10], 7, "[{mname}] XSAVEC XSTATE_BV");
        assert_eq!(s.gpr[11], 7 | 1 << 63, "[{mname}] XSAVEC XCOMP_BV");
        // YMM5's upper half (all ones) at 576 + 5 * 16
        assert_eq!(
            (s.gpr[12], s.gpr[13]),
            (u64::MAX, u64::MAX),
            "[{mname}] AVX area"
        );
        assert_eq!(&got.1[0x440..0x460], &[0xff; 32], "[{mname}] YMM5 restored");
        match &first {
            None => first = Some(got),
            Some(w) => assert_eq!(testkit::diff(w, &got, fl::ARITH), "", "[{mname}]"),
        }
    }
}

/// Run `body` (with the prologue and epilogue) in every mode; all must agree.
fn run_all(body: &str, seed: u64) -> (testkit::Snap, Vec<u8>) {
    let obj = assemble(&[("t".to_string(), body.to_string())]);
    let code = obj.func("t");
    let mut rng = Rng(seed);
    let data = input(&mut rng);
    let snap = testkit::random_snap(&mut rng, data.len() as u64);
    let case = Case {
        name: "t",
        code,
        data: &data,
        snap,
        flag_mask: fl::ARITH,
    };
    let mut first: Option<(testkit::Snap, Vec<u8>)> = None;
    for (mname, mode, cfg) in modes() {
        let mut got = testkit::run_emulated(&case, mode, cfg).expect("run");
        got.0.mxcsr &= !testkit::NO_DE;
        match &first {
            None => first = Some(got),
            Some(w) => {
                let d = testkit::diff(w, &got, fl::ARITH);
                assert!(
                    d.is_empty(),
                    "{body} [{mname}] differs from the interpreter:\n{d}"
                );
            }
        }
    }
    first.unwrap()
}

/// The forms the JIT translates run without the interpreter helper (in a loop, so a fast path
/// that falls back shows as many calls).
#[test]
fn translated_forms_skip_the_helper() {
    use std::sync::atomic::Ordering;
    use vmmate_x86::jit::{HELPER_PROFILE, helper_profile};
    let _g = testkit::lock();
    HELPER_PROFILE.store(true, Ordering::SeqCst);
    let vex = || {
        helper_profile()
            .iter()
            .filter(|(k, _)| k.starts_with("V."))
            .map(|e| e.1)
            .sum::<u64>()
    };
    let before = vex();
    // finite, NaN-free operands: zeros and small integers
    let body = "vpxor %ymm0,%ymm0,%ymm0; mov $3,%eax; vmovd %eax,%xmm1; vpbroadcastd %xmm1,%ymm1; \
        vcvtdq2ps %ymm1,%ymm2; vmovaps %ymm2,%ymm3; mov $40,%ecx; 1: \
        vaddps %ymm2,%ymm3,%ymm4; vmulps %ymm0,%ymm0,%ymm5; vsubpd %ymm4,%ymm4,%ymm6; \
        vdivps %ymm2,%ymm3,%ymm7; vminps %ymm2,%ymm7,%ymm8; vmaxpd %xmm2,%xmm8,%xmm9; \
        vfmadd231ps %ymm2,%ymm3,%ymm4; vfmsub213pd %ymm3,%ymm2,%ymm6; vfnmadd132ss %xmm2,%xmm3,%xmm7; \
        vandps %ymm2,%ymm3,%ymm10; vxorps %ymm10,%ymm10,%ymm10; vorpd %ymm4,%ymm5,%ymm11; \
        vpaddd %ymm1,%ymm1,%ymm12; vpsubb %ymm12,%ymm1,%ymm13; vpcmpeqb %ymm12,%ymm13,%ymm14; \
        vpmovmskb %ymm14,%edx; vpmovmskb %xmm14,%r8d; vpand %ymm1,%ymm12,%ymm13; \
        vpshufb %ymm12,%ymm13,%ymm14; vpshufd $0x1b,%ymm12,%ymm13; vshufps $0x44,%ymm2,%ymm3,%ymm15; \
        vunpcklps %ymm2,%ymm3,%ymm15; vpslld $3,%ymm12,%ymm13; vpsrldq $4,%ymm12,%ymm13; \
        vmovups %ymm4,0x40(%rdi); vmovdqu 0x40(%rdi),%ymm9; vmovaps %xmm3,0x80(%rdi); \
        vmovups 0x81(%rsi),%xmm10; vbroadcastss 0x204(%rsi),%ymm11; vbroadcastsd 0x208(%rsi),%ymm11; \
        vinsertf128 $1,%xmm2,%ymm3,%ymm11; vextractf128 $1,%ymm11,%xmm12; \
        vperm2f128 $0x21,%ymm2,%ymm3,%ymm13; vpermilps $0xb1,%ymm2,%ymm13; \
        vblendvps %ymm14,%ymm2,%ymm3,%ymm13; vblendps $0x5a,%ymm2,%ymm3,%ymm13; \
        vmovss 0x204(%rsi),%xmm13; vmovsd %xmm2,0x88(%rdi); vmovq %xmm2,%rax; vmovd %eax,%xmm13; \
        vcmpps $1,%ymm2,%ymm3,%ymm13; vsqrtps %ymm3,%ymm13; vcvtsi2sd %eax,%xmm13,%xmm13; \
        vpermd %ymm12,%ymm1,%ymm13; vpermps 0x200(%rsi),%ymm1,%ymm13; \
        vcvtdq2pd %xmm1,%ymm13; vcvtdq2pd 0x200(%rsi),%ymm13; vcvtdq2pd %xmm1,%xmm13; \
        vstmxcsr 0x90(%rdi); vldmxcsr 0x90(%rdi); \
        vzeroupper; dec %ecx; jnz 1b";
    run_all(body, 3);
    let n = vex() - before;
    assert_eq!(n, 0, "{:?}", helper_profile());
}

/// The legacy SSE3/SSSE3/SSE4.1 forms emu-perf translates (x86-emulator.md 10.25) run without
/// the interpreter helper on NaN-free operands.
#[test]
fn legacy_perf_forms_skip_the_helper() {
    use std::sync::atomic::Ordering;
    use vmmate_x86::jit::{HELPER_PROFILE, helper_profile};
    let _g = testkit::lock();
    HELPER_PROFILE.store(true, Ordering::SeqCst);
    let all = || helper_profile().iter().map(|e| e.1).sum::<u64>();
    let before = all();
    let body = "pxor %xmm0,%xmm0; mov $3,%eax; movd %eax,%xmm1; pshufd $0,%xmm1,%xmm1; \
        cvtdq2ps %xmm1,%xmm2; cvtdq2pd %xmm1,%xmm3; movaps %xmm2,%xmm4; movapd %xmm3,%xmm5; \
        mov $40,%ecx; 1: haddpd %xmm3,%xmm5; hsubpd %xmm3,%xmm5; haddps %xmm2,%xmm4; \
        hsubps %xmm2,%xmm4; pmaddwd %xmm1,%xmm6; pmulhw %xmm1,%xmm7; pmulhuw %xmm1,%xmm7; \
        insertps $0x5c,%xmm2,%xmm8; insertps $0x10,0x204(%rsi),%xmm8; pmovzxbw %xmm1,%xmm9; \
        pmovsxwd 0x200(%rsi),%xmm9; pmovzxbq 0x202(%rsi),%xmm9; pminsd %xmm1,%xmm10; \
        pmaxud %xmm1,%xmm10; pmulld %xmm1,%xmm11; pmuldq %xmm1,%xmm11; pcmpeqq %xmm1,%xmm12; \
        pcmpgtq %xmm1,%xmm12; packusdw %xmm1,%xmm13; extractps $2,%xmm2,%eax; \
        pextrb $5,%xmm1,%edx; pextrq $1,%xmm1,0x40(%rdi); pinsrd $2,%eax,%xmm14; \
        pinsrb $1,0x205(%rsi),%xmm14; blendps $5,%xmm2,%xmm15; pblendw $0x0f,%xmm1,%xmm15; \
        blendvpd %xmm0,%xmm3,%xmm5; vpmaddwd %ymm1,%ymm6,%ymm6; vpminsd %ymm1,%ymm10,%ymm10; \
        vpmulld %ymm1,%ymm11,%ymm11; vpmovzxbw %xmm1,%xmm9; vinsertps $0x10,%xmm2,%xmm8,%xmm8; \
        vpinsrd $1,%eax,%xmm14,%xmm14; vpextrd $1,%xmm14,%edx; vpermq $0x4e,%ymm1,%ymm6; \
        vpermpd $0x1b,0x200(%rsi),%ymm7; vpsignw %ymm1,%ymm6,%ymm6; psignd %xmm1,%xmm7; \
        crc32q %rax,%rdx; crc32b %al,%edx; shlx %ecx,%eax,%r9d; sarx %rdx,%rax,%r10; \
        vcvttpd2dq %ymm3,%xmm11; vcvtps2pd %xmm2,%ymm12; vpmovsxwd %xmm1,%ymm13; dec %ecx; jnz 1b";
    run_all(body, 3);
    let n = all() - before;
    assert_eq!(n, 0, "{:?}", helper_profile());
}

/// XPERF-AVX (`Config::avxq`'s AVXQ_FORMS): PHMINPOSUW and VPHMINPOSUW (register and
/// memory) run without the helper with the lever, and through it without.
#[test]
fn avxq_forms_skip_the_helper() {
    use std::sync::atomic::Ordering;
    use vmmate_x86::jit::{AVXQ_FORMS, HELPER_PROFILE, helper_profile};
    let _g = testkit::lock();
    HELPER_PROFILE.store(true, Ordering::SeqCst);
    let forms = || {
        helper_profile()
            .iter()
            .filter(|(k, _)| k.starts_with("Phminposuw") || k.starts_with("V.Phminposuw"))
            .map(|e| e.1)
            .sum::<u64>()
    };
    let body = "mov $40,%ecx; 1: phminposuw %xmm1,%xmm2; phminposuw 0x200(%rsi),%xmm3; \
        vphminposuw %xmm4,%xmm5; vphminposuw 0x210(%rsi),%xmm6; phminposuw %xmm7,%xmm7; \
        dec %ecx; jnz 1b";
    let obj = assemble(&[("t".to_string(), body.to_string())]);
    let mut rng = Rng(5);
    let data = input(&mut rng);
    let case = Case {
        name: "t",
        code: obj.func("t"),
        data: &data,
        snap: testkit::random_snap(&mut rng, data.len() as u64),
        flag_mask: fl::ARITH,
    };
    let mut counts = Vec::new();
    for avxq in [0, AVXQ_FORMS] {
        let before = forms();
        let cfg = Config {
            avxq,
            ..Config::default()
        };
        testkit::run_emulated(&case, Mode::Jit, cfg).expect("run");
        counts.push(forms() - before);
    }
    assert_eq!(counts, [200, 0], "{:?}", helper_profile());
    // and the results, on minima that repeat (first index), every mode against the interpreter
    for seed in 1..=8 {
        run_all(
            "pminuw %xmm1,%xmm2; punpcklwd %xmm2,%xmm2; phminposuw %xmm2,%xmm3; \
             vphminposuw %xmm1,%xmm4; pxor %xmm5,%xmm5; vphminposuw %xmm5,%xmm5; \
             phminposuw 0x200(%rsi),%xmm6",
            seed,
        );
    }
}

/// i386 (WoW64) code decodes VEX the same way for YMM0..7 (register forms: the VEX bytes are
/// the same in both modes), BMI's W1 forms are 32-bit there, and a C5 whose next byte is not
/// 11xxxxxx is LDS. The interpreter runs a register-only sequence in both modes alike.
#[test]
fn vex_in_32_bit_mode() {
    use vmmate_x86::{CpuState, decode, interp};
    let body = "vaddps %ymm1,%ymm2,%ymm0; vfmadd231ps %ymm3,%ymm4,%ymm5; vpermd %ymm6,%ymm7,%ymm6; \
                vpshufb %ymm1,%ymm2,%ymm3; vinsertf128 $1,%xmm4,%ymm5,%ymm7; vpmovmskb %ymm3,%eax; \
                andn %ecx,%edx,%ebx; pdep %ecx,%edx,%esi; vzeroupper; vpbroadcastb %xmm1,%ymm2";
    let obj = assemble(&[("t".to_string(), body.to_string())]);
    // the body alone: after the prologue's 16 VMOVDQUs (5 bytes each up to ymm3's disp8...),
    // found by decoding from the start in 64-bit mode
    let all = obj.func("t");
    let mut at = 0;
    for _ in 0..16 {
        at += decode::decode(&all[at..], 0).unwrap().len as usize;
    }
    let mut rng = Rng(9);
    let run = |m32: bool, rng: &mut Rng| {
        let mut c = CpuState::new();
        for r in 0..8 {
            c.xmm[r] = [rng.u64(), rng.u64()];
            c.ymmh[r] = [rng.u64(), rng.u64()];
            c.gpr[r] = rng.u64() & 0xffff_ffff;
        }
        c.bits32 = m32 as u64;
        let mut p = at;
        for _ in 0..10 {
            let i = decode::decode_mode(&all[p..], 0x1000, m32).unwrap();
            p += i.len as usize;
            // SAFETY: register-only instructions.
            unsafe { interp::exec(&mut c, &i).unwrap() };
        }
        c
    };
    let a = run(false, &mut Rng(9));
    let b = run(true, &mut rng);
    assert_eq!(a.xmm[..8], b.xmm[..8]);
    assert_eq!(a.ymmh[..8], b.ymmh[..8]);
    for r in [0, 1, 2, 3, 5, 6, 7] {
        assert_eq!(a.gpr[r] & 0xffff_ffff, b.gpr[r] & 0xffff_ffff, "r{r}");
    }
    // C5 /r with mod != 11 in 32-bit mode: LDS (not supported: #UD), not VEX
    assert!(decode::decode32(&[0xc5, 0x06], 0).is_err());
}
