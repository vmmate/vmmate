/* tgap.exe: per-instruction-class microbenchmark for x86 translators.
 * The same source builds for i386 and x86-64. Every row is a tight timed loop with a fixed iteration count and
 * reports ns per op; an op is one guest instruction of the loop body unless the row's unit says otherwise
 * (call = one call+ret, exc = one exception dispatched and resumed, ...). Each row runs once untimed (translation,
 * page faults), then REPS timed repetitions; min and median are printed. The loop's own sub+jnz is included
 * (sub, not dec: dec keeps CF, so a dec loop measures the lazy-flag carrier; flags/dec_loop_cf_carry measures that).
 *
 *   tgap.exe [filter-substring|all] [divisor]      divisor > 1 shrinks every count (smoke runs only)
 *
 * Output: "TGAP-BEGIN ...", one "TGAP <arch> <class> <row> ..." line per row, "TGAP-DONE <rows>".
 * Build: {i686,x86_64}-w64-mingw32-clang -O2 -o tgap{32,64}.exe tgap.c
 */
#include <windows.h>
#include <stdio.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <cpuid.h>

#define REPS 5

#ifdef __x86_64__
#define ARCH "x64"
#define PSI "rsi"
#define RAX "rax"
#define RBX "rbx"
#define RCX "rcx"
#define RDX "rdx"
#define LEA_LBL(l, r) "leaq " l "(%%rip),%%" r "\n"
#define PUSHF "pushfq\n"
#define POPF "popfq\n"
#define XMMCLOB "xmm0", "xmm1", "xmm2", "xmm3", "xmm4", "xmm5", "xmm6", "xmm7", "xmm8", "xmm9", "xmm10", "xmm11", \
    "xmm12", "xmm13", "xmm14", "xmm15"
#else
#define ARCH "i386"
#define PSI "esi"
#define RAX "eax"
#define RBX "ebx"
#define RCX "ecx"
#define RDX "edx"
#define LEA_LBL(l, r) "movl $" l ",%%" r "\n"
#define PUSHF "pushfl\n"
#define POPF "popfl\n"
#define XMMCLOB "xmm0", "xmm1", "xmm2", "xmm3", "xmm4", "xmm5", "xmm6", "xmm7"
#endif
#define X87CLOB "st", "st(1)", "st(2)", "st(3)", "st(4)", "st(5)", "st(6)", "st(7)"
#define MMXCLOB "mm0", "mm1", "mm2", "mm3", "mm4", "mm5", "mm6", "mm7"

#define M(off) #off "(%%" PSI ")"
#define X2(s) s s
#define X4(s) s s s s
#define X8(s) X4(s) X4(s)

/* loop kernel: n counts down in edi, the 64 KiB data buffer is in esi/rsi; init runs once, then body n times,
 * then fini (x87 kernels pop what init pushed) */
#define KF(fname, init, body, fini)                                                                   \
    static void fname(uint32_t n, uint8_t *b)                                                         \
    {                                                                                                 \
        __asm__ volatile(init "\n1:\n" body "sub $1,%[n]\njnz 1b\n" fini                                 \
                         : [n] "+D"(n), "+S"(b)                                                       \
                         :                                                                            \
                         : "eax", "ebx", "ecx", "edx", "cc", "memory", XMMCLOB, X87CLOB, MMXCLOB);      \
    }
#define K(fname, init, body) KF(fname, init, body, "")
/* the same loop counted down with dec: a dec whose CF comes from the previous iteration's dec */
#define KD(fname, init, body)                                                                         \
    static void fname(uint32_t n, uint8_t *b)                                                         \
    {                                                                                                 \
        __asm__ volatile(init "\n1:\n" body "dec %[n]\njnz 1b\n"                                     \
                         : [n] "+D"(n), "+S"(b)                                                       \
                         :                                                                            \
                         : "eax", "ebx", "ecx", "edx", "cc", "memory", XMMCLOB, X87CLOB, MMXCLOB);      \
    }
#ifdef __x86_64__
#define K64(fname, init, body)                                                                        \
    static void fname(uint32_t n, uint8_t *b)                                                         \
    {                                                                                                 \
        __asm__ volatile(init "\n1:\n" body "sub $1,%[n]\njnz 1b\nvzeroupper\n"                          \
                         : [n] "+D"(n), "+S"(b)                                                       \
                         :                                                                            \
                         : "rax", "rbx", "rcx", "rdx", "r8", "r9", "r10", "r11", "cc", "memory", XMMCLOB); \
    }
#endif

#define INIT_INT "movl $0x12345679,%%eax\nmovl $0x10001,%%ebx\nmovl $7,%%ecx\nmovl $3,%%edx\n"
#define INIT_XMM "movaps " M(256) ",%%xmm0\nmovaps " M(272) ",%%xmm1\nmovaps " M(288) ",%%xmm2\nmovaps " M(304) \
    ",%%xmm3\nmovaps " M(320) ",%%xmm4\nmovaps " M(336) ",%%xmm5\nmovaps " M(352) ",%%xmm6\nmovaps " M(368) ",%%xmm7\n"
#define INIT_MMX "movq " M(256) ",%%mm0\nmovq " M(272) ",%%mm1\nmovq " M(288) ",%%mm2\nmovq " M(304) ",%%mm3\n" \
    "movq " M(320) ",%%mm4\nmovq " M(336) ",%%mm5\npxor %%mm7,%%mm7\n"
/* x87 operands: 128 float 1.5, 132 float 0.75, 136 float 2.0, 144 double 1.0000001, 152 double 0.5, 160 double 3.7,
 * 168 double 1.0; results are stored at 192+ */
#define INIT_X87 "fldl " M(144) "\nfldl " M(152) "\n" /* st0 = 0.5, st1 = 1.0000001 */
#define FINI_X87 "fstp %%st(0)\nfstp %%st(0)\n"

/* ---------------- loop overhead ---------------- */
K(k_empty, "", "")
K(k_nop8, "", X8("nop\n"))
K(k_mov4_sub_loop, INIT_INT, X4("movl %%eax,%%ecx\n"))
KD(k_mov4_dec_loop, INIT_INT, X4("movl %%eax,%%ecx\n"))
/* ---------------- integer ALU ---------------- */
K(k_alu_dep, INIT_INT, X4("addl %%ecx,%%eax\nxorl %%edx,%%eax\nroll $3,%%eax\nsubl %%ebx,%%eax\n"))
K(k_alu_indep, INIT_INT, X4("addl %%ecx,%%eax\nxorl %%ecx,%%ebx\naddl %%eax,%%edx\nxorl $5,%%ecx\n"))
K(k_lea_shift, INIT_INT, X2("leal 4(%%eax,%%ecx,4),%%edx\nshll $2,%%ebx\nshrl $1,%%edx\nsarl $3,%%eax\n"
                            "andl $0xffff,%%ebx\norl %%edx,%%eax\nnotl %%ebx\nnegl %%edx\n"))
K(k_partial_reg, INIT_INT, X2("movb %%al,%%ah\naddb %%cl,%%al\nmovw %%ax,%%dx\naddw %%dx,%%bx\nmovzbl %%ah,%%ecx\n"))
K(k_bitops, INIT_INT, X2("bsfl %%ebx,%%ecx\nbsrl %%ebx,%%edx\nbtl %%ecx,%%eax\nadcl $0,%%edx\nbswap %%eax\n"))
K(k_popcnt_lzcnt, INIT_INT, X4("popcntl %%eax,%%ecx\nlzcntl %%ebx,%%edx\ntzcntl %%eax,%%ecx\nandnl %%eax,%%ebx,%%edx\n"))
/* ---------------- flags ---------------- */
K(k_adc_chain, INIT_INT, X8("addl %%ecx,%%eax\nadcl %%edx,%%ebx\n"))
K(k_inc_cf, INIT_INT, X4("addl %%ecx,%%eax\nincl %%ebx\nadcl $0,%%edx\n"))
K(k_cmp_setcc_cmov, INIT_INT, X4("cmpl %%ecx,%%eax\nsetb %%dl\ncmovbl %%ecx,%%ebx\naddl %%edx,%%eax\n"))
K(k_cmp_jcc, INIT_INT, X4("cmpl %%ecx,%%eax\njne 5f\nincl %%ebx\n5:\ntestl %%edx,%%ebx\njz 6f\naddl $3,%%eax\n6:\n"))
K(k_lahf_sahf, INIT_INT, X4("cmpl %%ecx,%%edx\nlahf\nincl %%ebx\nsahf\nadcl $0,%%ebx\n"))
K(k_pushf_popf, INIT_INT, X4(PUSHF POPF))
K(k_shld_shrd, INIT_INT, X4("shrdl $5,%%edx,%%eax\nshldl $3,%%edx,%%ebx\nshrdl %%cl,%%ebx,%%eax\n"))
/* ---------------- multiply / divide ---------------- */
K(k_imul_dep, INIT_INT "movl $3,%%ecx\n", X8("imull %%ecx,%%eax\n"))
K(k_imul_indep, INIT_INT, X4("imull %%ecx,%%eax\nimull %%ecx,%%ebx\nimull $7,%%edx,%%edx\n"))
K(k_mul_wide, INIT_INT, X4("movl %%ebx,%%eax\nmull %%ecx\naddl %%edx,%%ebx\n"))
K(k_div32, INIT_INT "movl $0x7fffffff,%%ebx\n", X4("xorl %%edx,%%edx\nmovl %%ebx,%%eax\ndivl %%ecx\n"))
K(k_idiv32, INIT_INT "movl $-123456789,%%ebx\n", X4("movl %%ebx,%%eax\ncltd\nidivl %%ecx\n"))
#ifdef __x86_64__
K64(k_mul64, "movabsq $0x123456789abcdef1,%%rbx\nmovabsq $0x7777777777,%%rcx\n",
    X4("movq %%rbx,%%rax\nmulq %%rcx\nimulq %%rcx,%%rbx\naddq %%rdx,%%rbx\n"))
K64(k_div64, "movabsq $0x7123456789abcdef,%%rbx\nmovq $7,%%rcx\n", X4("xorl %%edx,%%edx\nmovq %%rbx,%%rax\ndivq %%rcx\n"))
K64(k_alu64, "movabsq $0x123456789abcdef1,%%rax\nmovq $7,%%rcx\nmovq $3,%%rdx\nmovq $5,%%r8\nmovq $9,%%r9\nmovq $1,%%r11\n",
    X4("addq %%rcx,%%rax\nxorq %%rdx,%%r8\nrolq $7,%%r9\nleaq 8(%%rax,%%r8,2),%%r10\nsubq %%r10,%%r9\nandq %%r9,%%r11\n"))
#endif
/* ---------------- memory ---------------- */
K(k_spill_reload, INIT_INT,
  X4("movl %%eax," M(8) "\nmovl " M(8) ",%%ecx\naddl %%ecx,%%eax\nmovl %%eax," M(12) "\nmovl " M(12) ",%%eax\n"))
K(k_load_indep, "", X2("movl " M(0) ",%%eax\nmovl " M(4) ",%%ebx\nmovl " M(8) ",%%ecx\nmovl " M(12) ",%%edx\n"))
K(k_load_index, "movl $1,%%ecx\n",
  X4("movl (%%" PSI ",%%" RCX ",4),%%eax\naddl 16(%%" PSI ",%%" RCX ",4),%%eax\nmovl %%eax,32(%%" PSI ",%%" RCX ",4)\n"))
K(k_store_stream, INIT_INT, X2("movl %%eax," M(64) "\nmovl %%ebx," M(68) "\nmovl %%ecx," M(72) "\nmovl %%edx," M(76) "\n"))
K(k_rmw, INIT_INT, X2("addl %%ecx," M(64) "\nincl " M(68) "\norl $1," M(72) "\nxorl %%edx," M(76) "\n"))
K(k_byte_word, INIT_INT,
  X2("movzbl " M(1) ",%%eax\nmovsbl " M(2) ",%%ebx\nmovzwl " M(4) ",%%ecx\nmovw %%ax," M(70) "\nmovb %%bl," M(73) "\n"))
K(k_unaligned, INIT_INT, X2("movl " M(1) ",%%eax\nmovl %%eax," M(67) "\nmovl " M(13) ",%%ebx\nmovl %%ebx," M(81) "\n"))
K(k_ptr_chase, "", "lea 4096(%%" PSI "),%%" RAX "\n" X8("mov (%%" RAX "),%%" RAX "\n"))
K(k_push_pop, INIT_INT, X2("push %%" RAX "\npush %%" RBX "\npop %%" RCX "\npop %%" RDX "\n"))
K(k_mfence, INIT_INT, X4("movl %%eax," M(64) "\nmfence\n"))
/* ---------------- control flow ---------------- */
K(k_call_ret, INIT_INT "jmp 2f\n3:\naddl $1,%%eax\nret\n2:\n", X8("call 3b\n"))
K(k_icall_mono, INIT_INT "jmp 2f\n3:\naddl $1,%%eax\nret\n2:\n" LEA_LBL("3b", RCX), X8("call *%%" RCX "\n"))
K(k_ijmp_mono, INIT_INT "jmp 2f\n3:\naddl $1,%%eax\njmp *%%" RDX "\n2:\n" LEA_LBL("3b", RCX),
  X4(LEA_LBL("4f", RDX) "jmp *%%" RCX "\n4:\n"))
/* ---------------- x87 (st0 = 0.5, st1 = 1.0000001 on entry to the loop) ---------------- */
KF(k_x87_fadd, INIT_X87, X8("fadd %%st(1),%%st\n"), FINI_X87)
KF(k_x87_fmul, INIT_X87, X8("fmul %%st(1),%%st\n"), FINI_X87)
KF(k_x87_fdiv, INIT_X87, X4("fdiv %%st(1),%%st\n"), FINI_X87)
KF(k_x87_fsqrt, INIT_X87, X4("fsqrt\n"), FINI_X87)
KF(k_x87_mem, "",
   X2("flds " M(128) "\nfmuls " M(132) "\nfadds " M(136) "\nfstps " M(192) "\nfldl " M(144) "\nfmull " M(152) "\nfstpl " M(200) "\n"),
   "")
KF(k_x87_fxch, INIT_X87 "fldl " M(168) "\n",
   X4("fxch %%st(1)\nfadd %%st(2),%%st\nfxch %%st(2)\nfmul %%st(1),%%st\n"), FINI_X87 "fstp %%st(0)\n")
KF(k_x87_fcom_fnstsw, INIT_X87, X4("fucom %%st(1)\nfnstsw %%ax\ntestb $0x45,%%ah\njnz 5f\nincl %%ebx\n5:\n"), FINI_X87)
KF(k_x87_fcomi, INIT_X87, X4("fucomi %%st(1),%%st\njbe 5f\nincl %%ebx\n5:\n"), FINI_X87)
KF(k_x87_fistp_fild, "fldl " M(160) "\n", X2("fld %%st(0)\nfistpl " M(192) "\nfildl " M(192) "\nfstp %%st(0)\n"), "fstp %%st(0)\n")
KF(k_x87_ftol_fldcw, "fldl " M(160) "\n",
   "fnstcw " M(208) "\nmovw " M(208) ",%%ax\norw $0xc00,%%ax\nmovw %%ax," M(210) "\nfldcw " M(210)
   "\nfld %%st(0)\nfistpl " M(212) "\nfldcw " M(208) "\n", "fstp %%st(0)\n")
KF(k_x87_sse_mix, INIT_XMM,
   "flds " M(128) "\nfmuls " M(132) "\nfstps " M(192) "\nmulps %%xmm1,%%xmm0\nflds " M(136) "\nfadds " M(132)
   "\nfstps " M(196) "\naddps %%xmm2,%%xmm3\n", "")
KF(k_x87_fild_int, "", X2("fildl " M(16) "\nfimull " M(20) "\nfistpl " M(192) "\n"), "")
KF(k_x87_fsin, INIT_X87, "fld %%st(0)\nfsin\nfstp %%st(0)\n", FINI_X87)
KF(k_x87_fcos, INIT_X87, "fld %%st(0)\nfcos\nfstp %%st(0)\n", FINI_X87)
KF(k_x87_fsincos, INIT_X87, "fld %%st(0)\nfsincos\nfstp %%st(0)\nfstp %%st(0)\n", FINI_X87)
KF(k_x87_fptan, INIT_X87, "fld %%st(0)\nfptan\nfstp %%st(0)\nfstp %%st(0)\n", FINI_X87)
KF(k_x87_fpatan, INIT_X87, "fld %%st(1)\nfld %%st(1)\nfpatan\nfstp %%st(0)\n", FINI_X87)
KF(k_x87_fyl2x, INIT_X87, "fld %%st(1)\nfld %%st(1)\nfyl2x\nfstp %%st(0)\n", FINI_X87)
KF(k_x87_f2xm1, INIT_X87, "fld %%st(0)\nf2xm1\nfstp %%st(0)\n", FINI_X87)
KF(k_x87_frndint, "fldl " M(160) "\n", "fld %%st(0)\nfrndint\nfstp %%st(0)\n", "fstp %%st(0)\n")
/* ---------------- SSE / SSE2 ---------------- */
K(k_ss_chain, INIT_XMM, X4("mulss %%xmm1,%%xmm0\naddss %%xmm2,%%xmm0\n"))
K(k_sd_indep, INIT_XMM, X2("addsd %%xmm1,%%xmm0\nmulsd %%xmm1,%%xmm2\naddsd %%xmm1,%%xmm3\nmulsd %%xmm1,%%xmm4\n"))
K(k_divsqrt, INIT_XMM, X2("divsd %%xmm1,%%xmm0\nsqrtsd %%xmm1,%%xmm2\ndivss %%xmm1,%%xmm3\nsqrtss %%xmm1,%%xmm4\n"))
K(k_ps_indep, INIT_XMM, X2("mulps %%xmm1,%%xmm0\naddps %%xmm1,%%xmm2\nmulps %%xmm1,%%xmm3\naddps %%xmm1,%%xmm4\n"
                           "maxps %%xmm1,%%xmm5\nminps %%xmm1,%%xmm6\n"))
K(k_shuffle, INIT_XMM, X2("shufps $0x1b,%%xmm1,%%xmm0\nunpcklps %%xmm2,%%xmm3\npshufd $0x4e,%%xmm4,%%xmm5\n"
                          "movhlps %%xmm0,%%xmm6\nmovlhps %%xmm3,%%xmm7\nunpckhpd %%xmm1,%%xmm2\n"))
K(k_cvt, INIT_XMM, X2("cvttss2si %%xmm1,%%eax\ncvtsi2ss %%eax,%%xmm3\ncvtss2sd %%xmm1,%%xmm2\ncvtsd2ss %%xmm2,%%xmm4\n"
                      "cvttps2dq %%xmm1,%%xmm5\ncvtdq2ps %%xmm5,%%xmm6\n"))
K(k_sse_ldst, INIT_XMM, X2("movaps " M(256) ",%%xmm0\nmovups " M(260) ",%%xmm1\nmovaps %%xmm0," M(512) "\nmovups %%xmm1," M(532)
                           "\nmovss " M(256) ",%%xmm2\nmovsd " M(264) ",%%xmm3\nmovlps %%xmm3," M(552) "\n"))
K(k_cmp_mask, INIT_XMM, X2("cmpltps %%xmm1,%%xmm0\nandps %%xmm2,%%xmm0\norps %%xmm3,%%xmm0\nmovmskps %%xmm0,%%eax\n"
                           "comiss %%xmm1,%%xmm2\nja 5f\nincl %%ebx\n5:\n"))
K(k_sse2_int, INIT_XMM, "paddd %%xmm1,%%xmm0\npsubw %%xmm1,%%xmm2\npmullw %%xmm1,%%xmm3\npmaddwd %%xmm1,%%xmm4\n"
                        "pand %%xmm1,%%xmm5\npor %%xmm1,%%xmm6\npxor %%xmm1,%%xmm7\npsllw $2,%%xmm0\n")
K(k_sse2_pack, INIT_XMM, "punpcklbw %%xmm7,%%xmm0\npackuswb %%xmm1,%%xmm2\npunpckhwd %%xmm1,%%xmm3\npackssdw %%xmm1,%%xmm4\n"
                         "pshuflw $0x1b,%%xmm1,%%xmm5\npshufhw $0x1b,%%xmm1,%%xmm6\n")
K(k_sse2_sad_avg, INIT_XMM, "psadbw %%xmm1,%%xmm0\npavgb %%xmm1,%%xmm2\npmaxub %%xmm1,%%xmm3\npminsw %%xmm1,%%xmm4\n"
                            "pmulhw %%xmm1,%%xmm5\npcmpeqb %%xmm1,%%xmm6\n")
KF(k_mmx, INIT_MMX, X2("paddw %%mm1,%%mm0\npmullw %%mm1,%%mm2\npunpcklbw %%mm7,%%mm3\npackuswb %%mm1,%%mm4\n"
                       "psadbw %%mm1,%%mm5\n"), "emms\n")
K(k_ssse3, INIT_XMM, "pshufb %%xmm1,%%xmm0\npabsw %%xmm1,%%xmm2\npsignw %%xmm1,%%xmm3\npalignr $3,%%xmm1,%%xmm4\n"
                     "phaddw %%xmm1,%%xmm5\npmulhrsw %%xmm1,%%xmm6\npmaddubsw %%xmm1,%%xmm7\n")
K(k_sse41, INIT_XMM, "pmulld %%xmm1,%%xmm0\npminsd %%xmm1,%%xmm2\npmaxud %%xmm1,%%xmm3\nblendps $5,%%xmm1,%%xmm4\n"
                     "pblendw $0x33,%%xmm1,%%xmm5\nroundps $1,%%xmm1,%%xmm6\npmovzxbw %%xmm1,%%xmm7\nptest %%xmm1,%%xmm2\n")
K(k_sse41_ins_ext, INIT_XMM INIT_INT, X2("pextrd $1,%%xmm1,%%eax\npinsrd $2,%%eax,%%xmm0\npextrb $3,%%xmm1,%%ecx\n"
                                         "insertps $0x10,%%xmm1,%%xmm2\n"))
K(k_sse42_crc, INIT_INT, X4("crc32l %%eax,%%ebx\ncrc32b %%cl,%%edx\n"))
K(k_sse42_pcmpistri, INIT_XMM, X2("pcmpistri $0x0c,%%xmm1,%%xmm0\n"))
#ifdef __x86_64__
#define INIT_YMM "vmovups " M(256) ",%%ymm0\nvmovups " M(288) ",%%ymm1\nvmovups " M(320) ",%%ymm2\nvmovups " M(352) \
    ",%%ymm3\nvmovups " M(256) ",%%ymm4\nvmovups " M(288) ",%%ymm5\nvmovups " M(320) ",%%ymm6\nvmovups " M(352) ",%%ymm7\n"
K64(k_avx_fp, INIT_YMM, "vaddps %%ymm1,%%ymm0,%%ymm0\nvmulps %%ymm1,%%ymm2,%%ymm2\nvaddps %%ymm1,%%ymm3,%%ymm3\n"
                        "vmulps %%ymm1,%%ymm4,%%ymm4\nvmaxps %%ymm1,%%ymm5,%%ymm5\nvshufps $0x1b,%%ymm1,%%ymm6,%%ymm6\n")
K64(k_avx_fma, INIT_YMM, X2("vfmadd231ps %%ymm1,%%ymm2,%%ymm0\nvfmadd231ps %%ymm1,%%ymm2,%%ymm3\nvfmadd231ps %%ymm1,%%ymm2,%%ymm4\n"))
K64(k_avx2_int, INIT_YMM, "vpaddd %%ymm1,%%ymm0,%%ymm0\nvpshufb %%ymm1,%%ymm2,%%ymm2\nvpmulld %%ymm1,%%ymm3,%%ymm3\n"
                          "vpermd %%ymm1,%%ymm4,%%ymm4\nvpsadbw %%ymm1,%%ymm5,%%ymm5\nvpermq $0x4e,%%ymm6,%%ymm6\n")
K64(k_avx_ldst, INIT_YMM, X2("vmovups " M(256) ",%%ymm0\nvmovups %%ymm0," M(512) "\nvbroadcastss " M(260) ",%%ymm1\n"
                             "vmovaps %%ymm1," M(576) "\n"))
K64(k_avx_vex128, INIT_YMM, "vaddps %%xmm1,%%xmm0,%%xmm0\nvmulps %%xmm1,%%xmm2,%%xmm2\nvpaddd %%xmm1,%%xmm3,%%xmm3\n"
                            "vpshufb %%xmm1,%%xmm4,%%xmm4\nvblendvps %%xmm1,%%xmm2,%%xmm5,%%xmm5\nvandps %%xmm1,%%xmm6,%%xmm6\n")
K64(k_sse_x64_hi, INIT_XMM "movaps %%xmm1,%%xmm9\nmovaps %%xmm2,%%xmm10\n",
    X2("mulps %%xmm9,%%xmm8\naddps %%xmm10,%%xmm11\npaddd %%xmm9,%%xmm12\npshufd $0x1b,%%xmm10,%%xmm13\n"))
#endif
/* ---------------- atomics ---------------- */
K(k_lock_add, INIT_INT, X4("lock addl %%ecx," M(64) "\n"))
K(k_lock_xadd, INIT_INT, X4("lock xaddl %%eax," M(64) "\n"))
K(k_lock_cmpxchg, INIT_INT, X2("movl " M(64) ",%%eax\nleal 1(%%eax),%%ecx\nlock cmpxchgl %%ecx," M(64) "\n"))
K(k_xchg_mem, INIT_INT, X4("xchgl %%eax," M(64) "\n"))
K(k_lock_add_unaligned, INIT_INT, X4("lock addl %%ecx," M(66) "\n"))
K(k_cmpxchg8b, INIT_INT, X2("movl " M(64) ",%%eax\nmovl " M(68) ",%%edx\nleal 1(%%eax),%%ebx\nmovl %%edx,%%ecx\n"
                            "lock cmpxchg8b " M(64) "\n"))
#ifdef __x86_64__
K64(k_cmpxchg16b, "", X2("movq " M(64) ",%%rax\nmovq " M(72) ",%%rdx\nleaq 1(%%rax),%%rbx\nmovq %%rdx,%%rcx\n"
                         "lock cmpxchg16b " M(64) "\n"))
#endif
/* ---------------- string ops: n in edx, buffer in ebx ---------------- */
#define KS(fname, setup, op)                                                                        \
    static void fname(uint32_t n, uint8_t *b)                                                       \
    {                                                                                               \
        __asm__ volatile("1:\n" setup op "\nsub $1,%%edx\njnz 1b\n"                                    \
                         : "+d"(n), "+b"(b)                                                         \
                         :                                                                          \
                         : "eax", "ecx", "esi", "edi", "cc", "memory");                              \
    }
#define SRC(o) "lea " #o "(%%" RBX "),%%" PSI "\n"
#ifdef __x86_64__
#define DST(o) "lea " #o "(%%rbx),%%rdi\n"
#else
#define DST(o) "lea " #o "(%%ebx),%%edi\n"
#endif
KS(k_rep_movsd_4k, SRC(8192) DST(16384) "movl $1024,%%ecx\n", "rep movsl")
KS(k_rep_movsb_4k, SRC(8192) DST(16384) "movl $4096,%%ecx\n", "rep movsb")
KS(k_rep_movsb_4k_unal, SRC(8193) DST(16387) "movl $4096,%%ecx\n", "rep movsb")
KS(k_rep_stosd_4k, DST(16384) "movl $1024,%%ecx\nxorl %%eax,%%eax\n", "rep stosl")
KS(k_rep_movsb_64, SRC(8192) DST(16384) "movl $64,%%ecx\n", "rep movsb")
KS(k_rep_stosb_64, DST(16384) "movl $64,%%ecx\nxorl %%eax,%%eax\n", "rep stosb")
KS(k_repe_cmpsb_256, SRC(8192) DST(24576) "movl $256,%%ecx\n", "repe cmpsb")
KS(k_repne_scasb_256, DST(28672) "movl $300,%%ecx\nxorl %%eax,%%eax\n", "repne scasb")
#ifdef __x86_64__
KS(k_rep_movsq_4k, SRC(8192) DST(16384) "movl $512,%%ecx\n", "rep movsq")
#endif
/* ---------------- misc ---------------- */
K(k_rdtsc, "", X4("rdtsc\n"))
K(k_cpuid, "", "xorl %%eax,%%eax\nxorl %%ecx,%%ecx\ncpuid\n")
K(k_pause, "", X8("pause\n"))

/* ---------------- C kernels ---------------- */
static volatile uint32_t sink;

static unsigned __attribute__((noinline)) fib(unsigned n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }
static void k_fib(uint32_t n, uint8_t *b)
{
    (void)b;
    while (n--)
        sink += fib(18); /* 8361 calls */
}

static uint32_t __attribute__((noinline)) f0(uint32_t x) { return x + 1; }
static uint32_t __attribute__((noinline)) f1(uint32_t x) { return x ^ 3; }
static uint32_t __attribute__((noinline)) f2(uint32_t x) { return x * 5; }
static uint32_t __attribute__((noinline)) f3(uint32_t x) { return x - 7; }
static uint32_t (*volatile ftab[4])(uint32_t) = {f0, f1, f2, f3};
static void k_icall_poly4(uint32_t n, uint8_t *b)
{
    uint32_t x = 1, i;
    (void)b;
    for (i = 0; i < n; i++)
        x = ftab[i & 3](x);
    sink = x;
}
static void k_icall_poly_rand(uint32_t n, uint8_t *b)
{
    uint32_t x = 1, r = 12345, i;
    (void)b;
    for (i = 0; i < n; i++)
    {
        r = r * 1103515245u + 12345u;
        x = ftab[(r >> 16) & 3](x);
    }
    sink = x;
}

#define SW_BODY(sel)                                \
    switch (sel)                                    \
    {                                               \
    case 0: x += 3; break;                          \
    case 1: x ^= 0x55; break;                       \
    case 2: x = (x << 1) | 1; break;                \
    case 3: x -= 11; break;                         \
    case 4: x = x * 3 + 1; break;                   \
    case 5: x ^= x >> 3; break;                     \
    case 6: x += 0x1234; break;                     \
    case 7: x = ~x; break;                          \
    case 8: x += i; break;                          \
    case 9: x ^= i << 2; break;                     \
    }
static void k_switch_seq(uint32_t n, uint8_t *b)
{
    uint32_t x = 1, i;
    (void)b;
    for (i = 0; i < n; i++)
        SW_BODY(i % 10)
    sink = x;
}
static void k_switch_rand(uint32_t n, uint8_t *b)
{
    uint32_t x = 1, r = 777, i;
    (void)b;
    for (i = 0; i < n; i++)
    {
        r = r * 1103515245u + 12345u;
        SW_BODY((r >> 16) % 10)
    }
    sink = x;
}
static void k_branch_rand(uint32_t n, uint8_t *b)
{
    uint32_t x = 1, r = 99, i;
    (void)b;
    for (i = 0; i < n; i++)
    {
        r = r * 1103515245u + 12345u;
        if (r & 0x10000)
            x += r;
        else
            x ^= r >> 5;
        __asm__ volatile("" : "+r"(x));
    }
    sink = x;
}

/* boundary: calls into system DLLs through pointers */
static DWORD(WINAPI *p_GetTickCount)(void);
static DWORD(WINAPI *p_GetCurrentThreadId)(void);
static DWORD(WINAPI *p_GetLastError)(void);
static BOOL(WINAPI *p_QPC)(LARGE_INTEGER *);
static LPVOID(WINAPI *p_TlsGetValue)(DWORD);
static size_t(__cdecl *p_strlen)(const char *);
static void *(__cdecl *p_memcpy)(void *, const void *, size_t);
static CRITICAL_SECTION cs;
static DWORD tls_slot;
static HANDLE ev_set;

static void k_GetTickCount(uint32_t n, uint8_t *b) { (void)b; while (n--) sink += p_GetTickCount(); }
static void k_GetCurrentThreadId(uint32_t n, uint8_t *b) { (void)b; while (n--) sink += p_GetCurrentThreadId(); }
static void k_GetLastError(uint32_t n, uint8_t *b) { (void)b; while (n--) sink += p_GetLastError(); }
static void k_QPC(uint32_t n, uint8_t *b)
{
    LARGE_INTEGER c;
    (void)b;
    while (n--)
    {
        p_QPC(&c);
        sink += (uint32_t)c.QuadPart;
    }
}
static void k_TlsGetValue(uint32_t n, uint8_t *b) { (void)b; while (n--) sink += (uint32_t)(uintptr_t)p_TlsGetValue(tls_slot); }
static void k_strlen16(uint32_t n, uint8_t *b) { while (n--) sink += (uint32_t)p_strlen((const char *)b + 1024); }
static void k_memcpy64(uint32_t n, uint8_t *b) { while (n--) p_memcpy(b + 2048, b + 1024 + (n & 7), 64); }
static void k_critsec(uint32_t n, uint8_t *b)
{
    (void)b;
    while (n--)
    {
        EnterCriticalSection(&cs);
        sink++;
        LeaveCriticalSection(&cs);
    }
}
static void k_heap64(uint32_t n, uint8_t *b)
{
    HANDLE h = GetProcessHeap();
    (void)b;
    while (n--)
    {
        void *p = HeapAlloc(h, 0, 64);
        ((volatile char *)p)[0] = 1;
        HeapFree(h, 0, p);
    }
}
static void k_wait_signaled(uint32_t n, uint8_t *b) { (void)b; while (n--) sink += WaitForSingleObject(ev_set, 0); }
static void k_switch_thread(uint32_t n, uint8_t *b) { (void)b; while (n--) sink += SwitchToThread(); }

/* TLS */
static __thread uint32_t tvar;
static uint32_t gvar;
static void __attribute__((noinline)) tls_inc(void) { tvar++; }
static void __attribute__((noinline)) glob_inc(void) { gvar++; }
static void k_tls_var(uint32_t n, uint8_t *b) { (void)b; while (n--) tls_inc(); }
static void k_glob_var(uint32_t n, uint8_t *b) { (void)b; while (n--) glob_inc(); }
#ifdef __x86_64__
K(k_teb_read, "", X8("movq %%gs:0x30,%%rax\n"))
#else
K(k_teb_read, "", X8("movl %%fs:0x18,%%eax\n"))
#endif

/* exceptions: a vectored handler resumes every exception this program raises on purpose */
static volatile uintptr_t resume_at;
static LONG CALLBACK veh(EXCEPTION_POINTERS *ep)
{
    DWORD c = ep->ExceptionRecord->ExceptionCode;
    if (c == 0xE0000095u)
        return EXCEPTION_CONTINUE_EXECUTION;
    if (c == EXCEPTION_ACCESS_VIOLATION && resume_at)
    {
#ifdef __x86_64__
        ep->ContextRecord->Rip = resume_at;
#else
        ep->ContextRecord->Eip = resume_at;
#endif
        return EXCEPTION_CONTINUE_EXECUTION;
    }
    return EXCEPTION_CONTINUE_SEARCH;
}
static void k_raise_veh(uint32_t n, uint8_t *b) { (void)b; while (n--) RaiseException(0xE0000095u, 0, 0, NULL); }
static void k_av_veh(uint32_t n, uint8_t *b)
{
    (void)b;
    while (n--)
    {
#ifdef __x86_64__
        __asm__ volatile("leaq 2f(%%rip),%%rax\nmovq %%rax,%0\nxorl %%ecx,%%ecx\nmovl 16(%%rcx),%%eax\n2:\n"
                         : "=m"(resume_at) : : "rax", "rcx", "memory");
#else
        __asm__ volatile("movl $2f,%0\nxorl %%ecx,%%ecx\nmovl 16(%%ecx),%%eax\n2:\n"
                         : "=m"(resume_at) : : "eax", "ecx", "memory");
#endif
    }
    resume_at = 0;
}

/* JIT / self-modifying code (a JS-engine pattern): "mov eax, imm32; ret" written at run time */
static uint8_t *jit;    /* 64 KiB RWX */
static uint8_t *jit_rw; /* 4 KiB, toggled RW <-> RX */
typedef uint32_t(__cdecl *jfn)(void);
static void emit(uint8_t *p, uint32_t imm)
{
    p[0] = 0xb8;
    memcpy(p + 1, &imm, 4);
    p[5] = 0xc3;
}
static void k_jit_call(uint32_t n, uint8_t *b)
{
    (void)b;
    emit(jit, 42);
    while (n--)
        sink += ((jfn)jit)();
}
static void k_jit_patch_call(uint32_t n, uint8_t *b)
{
    (void)b;
    while (n--)
    {
        emit(jit + 64, n);
        sink += ((jfn)(jit + 64))();
    }
}
static void k_jit_patch_flush_call(uint32_t n, uint8_t *b)
{
    (void)b;
    while (n--)
    {
        emit(jit + 128, n);
        FlushInstructionCache(GetCurrentProcess(), jit + 128, 6);
        sink += ((jfn)(jit + 128))();
    }
}
static void k_jit_new_code(uint32_t n, uint8_t *b)
{
    uint32_t i = 0;
    (void)b;
    while (n--)
    {
        uint8_t *p = jit + 4096 + (i++ % 900) * 64; /* a ring over 14 pages: new code, then overwritten code */
        emit(p, n);
        sink += ((jfn)p)();
    }
}
static void k_jit_data_on_code_page(uint32_t n, uint8_t *b)
{
    (void)b;
    emit(jit + 61440, 7);
    while (n--)
    {
        ((volatile uint32_t *)(jit + 61440 + 2048))[0] += 1;
        sink += ((jfn)(jit + 61440))();
    }
}
static void k_jit_vprotect_cycle(uint32_t n, uint8_t *b)
{
    DWORD old;
    (void)b;
    while (n--)
    {
        VirtualProtect(jit_rw, 4096, PAGE_READWRITE, &old);
        emit(jit_rw, n);
        VirtualProtect(jit_rw, 4096, PAGE_EXECUTE_READ, &old);
        sink += ((jfn)jit_rw)();
    }
}

/* two threads */
static volatile LONG shared_ctr __attribute__((aligned(128)));
static volatile LONG ping __attribute__((aligned(128)));
static volatile LONG stop_thr;
static uint32_t thr_n;
static DWORD WINAPI contend_thr(void *a)
{
    uint32_t i;
    (void)a;
    for (i = 0; i < thr_n; i++)
        InterlockedIncrement(&shared_ctr);
    return 0;
}
static void k_lock_contended(uint32_t n, uint8_t *b)
{
    HANDLE t;
    uint32_t i;
    (void)b;
    thr_n = n;
    t = CreateThread(NULL, 0, contend_thr, NULL, 0, NULL);
    for (i = 0; i < n; i++)
        InterlockedIncrement(&shared_ctr);
    WaitForSingleObject(t, INFINITE);
    CloseHandle(t);
}
static DWORD WINAPI pong_thr(void *a)
{
    LONG v = 1;
    (void)a;
    while (!stop_thr)
    {
        if (ping == v)
        {
            ping = v + 1;
            v += 2;
        }
        else
            __asm__ volatile("pause");
    }
    return 0;
}
static void k_pingpong(uint32_t n, uint8_t *b)
{
    HANDLE t;
    LONG v = 1;
    (void)b;
    ping = 0;
    stop_thr = 0;
    t = CreateThread(NULL, 0, pong_thr, NULL, 0, NULL);
    while (n--)
    {
        ping = v;
        while (ping != v + 1)
            __asm__ volatile("pause");
        v += 2;
    }
    stop_thr = 1;
    WaitForSingleObject(t, INFINITE);
    CloseHandle(t);
}

/* ---------------- table ---------------- */
enum { F_NONE, F_SSSE3, F_SSE41, F_SSE42, F_BMI, F_AVX, F_AVX2, F_FMA, F_CX16 };
static const char *fname_[] = {"", "ssse3", "sse4.1", "sse4.2", "popcnt+lzcnt+bmi1", "avx", "avx2", "fma", "cx16"};
static int feat[16];

struct row
{
    const char *cls, *name;
    void (*fn)(uint32_t, uint8_t *);
    uint32_t iters, ops;
    const char *unit;
    int need;
};
#define R(c, nm, f, it, op, u, nd) {c, nm, f, it, op, u, nd},
static const struct row rows[] = {
    R("base", "empty_loop", k_empty, 20000000, 1, "iter", F_NONE)
    R("base", "nop8", k_nop8, 4000000, 8, "instr", F_NONE)
    R("base", "mov4_sub_jnz_loop", k_mov4_sub_loop, 4000000, 1, "iter", F_NONE)
    R("flags", "dec_loop_cf_carry_mov4", k_mov4_dec_loop, 4000000, 1, "iter", F_NONE)
    R("int", "alu_dep", k_alu_dep, 4000000, 16, "instr", F_NONE)
    R("int", "alu_indep", k_alu_indep, 4000000, 16, "instr", F_NONE)
    R("int", "lea_shift_logic", k_lea_shift, 4000000, 16, "instr", F_NONE)
    R("int", "partial_reg_8_16", k_partial_reg, 4000000, 10, "instr", F_NONE)
    R("int", "bsf_bsr_bt_bswap", k_bitops, 4000000, 10, "instr", F_NONE)
    R("int", "popcnt_lzcnt_tzcnt_andn", k_popcnt_lzcnt, 4000000, 16, "instr", F_BMI)
#ifdef __x86_64__
    R("int", "alu64_rex", k_alu64, 2000000, 24, "instr", F_NONE)
#endif
    R("flags", "add_adc_chain", k_adc_chain, 4000000, 16, "instr", F_NONE)
    R("flags", "inc_keeps_cf_adc", k_inc_cf, 4000000, 12, "instr", F_NONE)
    R("flags", "cmp_setcc_cmov", k_cmp_setcc_cmov, 4000000, 16, "instr", F_NONE)
    R("flags", "cmp_test_jcc", k_cmp_jcc, 4000000, 20, "instr", F_NONE)
    R("flags", "lahf_sahf", k_lahf_sahf, 2000000, 20, "instr", F_NONE)
    R("flags", "pushf_popf", k_pushf_popf, 2000000, 8, "instr", F_NONE)
    R("flags", "shld_shrd", k_shld_shrd, 2000000, 12, "instr", F_NONE)
    R("muldiv", "imul32_dep", k_imul_dep, 4000000, 8, "instr", F_NONE)
    R("muldiv", "imul32_indep", k_imul_indep, 4000000, 12, "instr", F_NONE)
    R("muldiv", "mul32_wide_edx", k_mul_wide, 4000000, 12, "instr", F_NONE)
    R("muldiv", "div32", k_div32, 1000000, 12, "instr", F_NONE)
    R("muldiv", "idiv32_cdq", k_idiv32, 1000000, 12, "instr", F_NONE)
#ifdef __x86_64__
    R("muldiv", "mul64_imul64", k_mul64, 2000000, 16, "instr", F_NONE)
    R("muldiv", "div64", k_div64, 1000000, 12, "instr", F_NONE)
#endif
    R("mem", "spill_reload_stlf", k_spill_reload, 2000000, 20, "instr", F_NONE)
    R("mem", "load_indep", k_load_indep, 4000000, 8, "instr", F_NONE)
    R("mem", "load_store_base_index_disp", k_load_index, 4000000, 12, "instr", F_NONE)
    R("mem", "store_stream", k_store_stream, 4000000, 8, "instr", F_NONE)
    R("mem", "rmw_mem_alu", k_rmw, 4000000, 8, "instr", F_NONE)
    R("mem", "byte_word_movzx_movsx", k_byte_word, 4000000, 10, "instr", F_NONE)
    R("mem", "unaligned_ld_st", k_unaligned, 4000000, 8, "instr", F_NONE)
    R("mem", "ptr_chase_l1", k_ptr_chase, 4000000, 8, "load", F_NONE)
    R("mem", "push_pop", k_push_pop, 4000000, 8, "instr", F_NONE)
    R("tso", "store_mfence", k_mfence, 1000000, 8, "instr", F_NONE)
    R("ctl", "call_ret_direct", k_call_ret, 2000000, 8, "call", F_NONE)
    R("ctl", "call_reg_indirect_mono", k_icall_mono, 2000000, 8, "call", F_NONE)
    R("ctl", "jmp_reg_indirect_mono", k_ijmp_mono, 2000000, 8, "ijmp", F_NONE)
    R("ctl", "call_mem_indirect_poly4_seq", k_icall_poly4, 4000000, 1, "call", F_NONE)
    R("ctl", "call_mem_indirect_poly4_rand", k_icall_poly_rand, 4000000, 1, "call", F_NONE)
    R("ctl", "switch10_jumptable_seq", k_switch_seq, 4000000, 1, "case", F_NONE)
    R("ctl", "switch10_jumptable_rand", k_switch_rand, 4000000, 1, "case", F_NONE)
    R("ctl", "branch_unpredictable", k_branch_rand, 4000000, 1, "iter", F_NONE)
    R("ctl", "recursive_fib18", k_fib, 2000, 8361, "call", F_NONE)
    R("x87", "fadd_st_chain", k_x87_fadd, 4000000, 8, "instr", F_NONE)
    R("x87", "fmul_st_chain", k_x87_fmul, 4000000, 8, "instr", F_NONE)
    R("x87", "fdiv_st_chain", k_x87_fdiv, 4000000, 4, "instr", F_NONE)
    R("x87", "fsqrt_chain", k_x87_fsqrt, 2000000, 4, "instr", F_NONE)
    R("x87", "fld_fop_fstp_mem_m32_m64", k_x87_mem, 2000000, 14, "instr", F_NONE)
    R("x87", "fxch_heavy", k_x87_fxch, 2000000, 16, "instr", F_NONE)
    R("x87", "fucom_fnstsw_test_jcc", k_x87_fcom_fnstsw, 2000000, 16, "instr", F_NONE)
    R("x87", "fucomi_jcc", k_x87_fcomi, 2000000, 8, "instr", F_NONE)
    R("x87", "fistp_fild_m32", k_x87_fistp_fild, 2000000, 8, "instr", F_NONE)
    R("x87", "ftol_fnstcw_fldcw", k_x87_ftol_fldcw, 2000000, 8, "instr", F_NONE)
    R("x87", "x87_sse_interleave", k_x87_sse_mix, 2000000, 8, "instr", F_NONE)
    R("x87", "fild_fimul_fistp", k_x87_fild_int, 2000000, 6, "instr", F_NONE)
    R("x87t", "fsin", k_x87_fsin, 500000, 1, "fsin+fld+fstp", F_NONE)
    R("x87t", "fcos", k_x87_fcos, 500000, 1, "fcos+fld+fstp", F_NONE)
    R("x87t", "fsincos", k_x87_fsincos, 500000, 1, "fsincos+fld+2fstp", F_NONE)
    R("x87t", "fptan", k_x87_fptan, 500000, 1, "fptan+fld+2fstp", F_NONE)
    R("x87t", "fpatan", k_x87_fpatan, 500000, 1, "fpatan+2fld+fstp", F_NONE)
    R("x87t", "fyl2x", k_x87_fyl2x, 500000, 1, "fyl2x+2fld+fstp", F_NONE)
    R("x87t", "f2xm1", k_x87_f2xm1, 500000, 1, "f2xm1+fld+fstp", F_NONE)
    R("x87t", "frndint", k_x87_frndint, 1000000, 1, "frndint+fld+fstp", F_NONE)
    R("sse", "mulss_addss_chain", k_ss_chain, 4000000, 8, "instr", F_NONE)
    R("sse", "addsd_mulsd_indep", k_sd_indep, 4000000, 8, "instr", F_NONE)
    R("sse", "div_sqrt_ss_sd", k_divsqrt, 2000000, 8, "instr", F_NONE)
    R("sse", "ps_arith_indep", k_ps_indep, 4000000, 12, "instr", F_NONE)
    R("sse", "shufps_unpck_pshufd", k_shuffle, 4000000, 12, "instr", F_NONE)
    R("sse", "cvt_int_float", k_cvt, 2000000, 12, "instr", F_NONE)
    R("sse", "movaps_movups_movss_ldst", k_sse_ldst, 2000000, 14, "instr", F_NONE)
    R("sse", "cmpps_movmsk_comiss", k_cmp_mask, 2000000, 12, "instr", F_NONE)
    R("simdint", "sse2_int_arith", k_sse2_int, 4000000, 8, "instr", F_NONE)
    R("simdint", "sse2_pack_unpack", k_sse2_pack, 4000000, 6, "instr", F_NONE)
    R("simdint", "psadbw_pavgb_pmulhw", k_sse2_sad_avg, 4000000, 6, "instr", F_NONE)
    R("simdint", "mmx_mixed", k_mmx, 4000000, 10, "instr", F_NONE)
    R("simdint", "ssse3_pshufb_pabs_phadd", k_ssse3, 4000000, 7, "instr", F_SSSE3)
    R("sse4", "sse41_pmulld_blend_round_ptest", k_sse41, 4000000, 8, "instr", F_SSE41)
    R("sse4", "sse41_pextr_pinsr_insertps", k_sse41_ins_ext, 4000000, 8, "instr", F_SSE41)
    R("sse4", "sse42_crc32", k_sse42_crc, 4000000, 8, "instr", F_SSE42)
    R("sse4", "sse42_pcmpistri", k_sse42_pcmpistri, 2000000, 2, "instr", F_SSE42)
#ifdef __x86_64__
    R("sse", "x64_xmm8_15", k_sse_x64_hi, 4000000, 8, "instr", F_NONE)
    R("avx", "avx_ymm_fp", k_avx_fp, 4000000, 6, "instr", F_AVX)
    R("avx", "fma3_ymm", k_avx_fma, 4000000, 6, "instr", F_FMA)
    R("avx", "avx2_ymm_int_perm", k_avx2_int, 4000000, 6, "instr", F_AVX2)
    R("avx", "avx_ymm_ldst_bcast", k_avx_ldst, 4000000, 8, "instr", F_AVX)
    R("avx", "vex128_mixed", k_avx_vex128, 4000000, 6, "instr", F_AVX)
#endif
    R("str", "rep_movsd_4k", k_rep_movsd_4k, 100000, 1, "rep4KiB", F_NONE)
    R("str", "rep_movsb_4k", k_rep_movsb_4k, 100000, 1, "rep4KiB", F_NONE)
    R("str", "rep_movsb_4k_unaligned", k_rep_movsb_4k_unal, 100000, 1, "rep4KiB", F_NONE)
#ifdef __x86_64__
    R("str", "rep_movsq_4k", k_rep_movsq_4k, 100000, 1, "rep4KiB", F_NONE)
#endif
    R("str", "rep_stosd_4k", k_rep_stosd_4k, 100000, 1, "rep4KiB", F_NONE)
    R("str", "rep_movsb_64", k_rep_movsb_64, 2000000, 1, "rep64B", F_NONE)
    R("str", "rep_stosb_64", k_rep_stosb_64, 2000000, 1, "rep64B", F_NONE)
    R("str", "repe_cmpsb_256", k_repe_cmpsb_256, 500000, 1, "rep256B", F_NONE)
    R("str", "repne_scasb_300", k_repne_scasb_256, 500000, 1, "rep300B", F_NONE)
    R("atomic", "lock_add", k_lock_add, 2000000, 4, "instr", F_NONE)
    R("atomic", "lock_xadd", k_lock_xadd, 2000000, 4, "instr", F_NONE)
    R("atomic", "lock_cmpxchg", k_lock_cmpxchg, 2000000, 6, "instr", F_NONE)
    R("atomic", "xchg_mem", k_xchg_mem, 2000000, 4, "instr", F_NONE)
    R("atomic", "lock_add_unaligned", k_lock_add_unaligned, 2000000, 4, "instr", F_NONE)
    R("atomic", "lock_cmpxchg8b", k_cmpxchg8b, 1000000, 10, "instr", F_NONE)
#ifdef __x86_64__
    R("atomic", "lock_cmpxchg16b", k_cmpxchg16b, 1000000, 10, "instr", F_CX16)
#endif
    R("atomic", "lock_inc_contended_2thr", k_lock_contended, 2000000, 1, "inc/thread", F_NONE)
    R("atomic", "pingpong_2thr", k_pingpong, 100000, 1, "roundtrip", F_NONE)
    R("misc", "rdtsc", k_rdtsc, 1000000, 4, "instr", F_NONE)
    R("misc", "cpuid", k_cpuid, 100000, 1, "cpuid", F_NONE)
    R("misc", "pause", k_pause, 1000000, 8, "instr", F_NONE)
    R("tls", "teb_self_read", k_teb_read, 4000000, 8, "instr", F_NONE)
    R("tls", "thread_var_inc_call", k_tls_var, 4000000, 1, "call", F_NONE)
    R("tls", "global_var_inc_call", k_glob_var, 4000000, 1, "call", F_NONE)
    R("tls", "TlsGetValue", k_TlsGetValue, 2000000, 1, "call", F_NONE)
    R("sys", "GetLastError", k_GetLastError, 2000000, 1, "call", F_NONE)
    R("sys", "GetCurrentThreadId", k_GetCurrentThreadId, 1000000, 1, "call", F_NONE)
    R("sys", "GetTickCount", k_GetTickCount, 1000000, 1, "call", F_NONE)
    R("sys", "QueryPerformanceCounter", k_QPC, 200000, 1, "call", F_NONE)
    R("sys", "msvcrt_strlen16", k_strlen16, 2000000, 1, "call", F_NONE)
    R("sys", "msvcrt_memcpy64", k_memcpy64, 2000000, 1, "call", F_NONE)
    R("sys", "critsec_enter_leave", k_critsec, 1000000, 1, "pair", F_NONE)
    R("sys", "HeapAlloc_Free_64", k_heap64, 1000000, 1, "pair", F_NONE)
    R("sys", "WaitForSingleObject_signaled", k_wait_signaled, 100000, 1, "call", F_NONE)
    R("sys", "SwitchToThread", k_switch_thread, 2000, 1, "call", F_NONE)
    R("seh", "RaiseException_veh_continue", k_raise_veh, 20000, 1, "exception", F_NONE)
    R("seh", "access_violation_veh_resume", k_av_veh, 20000, 1, "exception", F_NONE)
    R("jit", "call_generated_code", k_jit_call, 4000000, 1, "call", F_NONE)
    R("jit", "patch_imm_then_call", k_jit_patch_call, 20000, 1, "patch+call", F_NONE)
    R("jit", "patch_flushicache_call", k_jit_patch_flush_call, 20000, 1, "patch+flush+call", F_NONE)
    R("jit", "new_code_ring_call", k_jit_new_code, 20000, 1, "emit+call", F_NONE)
    R("jit", "data_write_on_code_page", k_jit_data_on_code_page, 20000, 1, "store+call", F_NONE)
    R("jit", "virtualprotect_wx_cycle", k_jit_vprotect_cycle, 20000, 1, "2xVP+call", F_NONE)
};

static uint8_t *buf;

static void init_buf(void)
{
    static const float xf[32] = {1.0f, 1.5f, 0.75f, 2.0f, 1.25f, 0.5f, 3.0f, 1.0001f,
                                 1.0000001f, 1.0000001f, 1.0000001f, 1.0000001f, 1e-7f, 1e-7f, 1e-7f, 1e-7f,
                                 0.9f, 1.1f, 2.5f, 0.3f, 4.0f, 0.25f, 1.75f, 0.6f,
                                 1.2f, 0.8f, 1.3f, 0.7f, 1.4f, 0.65f, 1.6f, 0.55f};
    static const double xd[5] = {1.0000001, 0.5, 3.7, 1.0, 2.0};
    int i;
    memset(buf, 0, 65536);
    for (i = 0; i < 16; i++)
        buf[i] = (uint8_t)(i * 37 + 1);
    ((uint32_t *)(buf + 16))[0] = 12345;
    ((uint32_t *)(buf + 16))[1] = 3;
    ((float *)(buf + 128))[0] = 1.5f;
    ((float *)(buf + 128))[1] = 0.75f;
    ((float *)(buf + 128))[2] = 2.0f;
    memcpy(buf + 144, xd, sizeof(xd));
    memcpy(buf + 256, xf, sizeof(xf));
    memcpy(buf + 1024, "abcdefghijklmnop", 17);
    for (i = 0; i < 64; i++)
        *(uintptr_t *)(buf + 4096 + i * 64) = (uintptr_t)(buf + 4096 + ((i + 1) % 64) * 64);
    for (i = 0; i < 4096; i++)
        buf[8192 + i] = (uint8_t)(i * 7 + 3);
    memcpy(buf + 24576, buf + 8192, 4096);
    memset(buf + 28672, 0x5a, 299);
}

static double qpc_ns(void)
{
    static double f;
    LARGE_INTEGER c;
    if (!f)
    {
        LARGE_INTEGER q;
        QueryPerformanceFrequency(&q);
        f = 1e9 / (double)q.QuadPart;
    }
    QueryPerformanceCounter(&c);
    return (double)c.QuadPart * f;
}

static int cmpd(const void *a, const void *b)
{
    double x = *(const double *)a, y = *(const double *)b;
    return x < y ? -1 : x > y;
}

static void detect(char *brand)
{
    unsigned a, b, c, d, i;
    memset(brand, 0, 49);
    __get_cpuid(1, &a, &b, &c, &d);
    feat[F_SSSE3] = (c >> 9) & 1;
    feat[F_SSE41] = (c >> 19) & 1;
    feat[F_SSE42] = (c >> 20) & 1;
    feat[F_CX16] = (c >> 13) & 1;
    int popcnt = (c >> 23) & 1, fma = (c >> 12) & 1, avx = (c >> 28) & 1, osx = (c >> 27) & 1;
    if (avx && osx)
    {
        unsigned lo, hi;
        __asm__ volatile("xgetbv" : "=a"(lo), "=d"(hi) : "c"(0));
        avx = (lo & 6) == 6;
    }
    else
        avx = 0;
    feat[F_AVX] = avx;
    feat[F_FMA] = avx && fma;
    unsigned b7 = 0, lzcnt = 0;
    if (__get_cpuid_max(0, NULL) >= 7)
    {
        __cpuid_count(7, 0, a, b7, c, d);
    }
    feat[F_AVX2] = avx && ((b7 >> 5) & 1);
    if (__get_cpuid_max(0x80000000, NULL) >= 0x80000001)
    {
        __get_cpuid(0x80000001, &a, &b, &c, &d);
        lzcnt = (c >> 5) & 1;
    }
    feat[F_BMI] = popcnt && lzcnt && ((b7 >> 3) & 1);
    if (__get_cpuid_max(0x80000000, NULL) >= 0x80000004)
        for (i = 0; i < 3; i++)
            __get_cpuid(0x80000002 + i, (unsigned *)(brand + 16 * i), (unsigned *)(brand + 16 * i + 4),
                        (unsigned *)(brand + 16 * i + 8), (unsigned *)(brand + 16 * i + 12));
}

int main(int argc, char **argv)
{
    const char *filter = argc > 1 && strcmp(argv[1], "all") ? argv[1] : NULL;
    unsigned divisor = argc > 2 ? (unsigned)atoi(argv[2]) : 1;
    unsigned mult = argc > 3 ? (unsigned)atoi(argv[3]) : 1;
    HMODULE k32 = GetModuleHandleA("kernel32.dll"), crt = LoadLibraryA("msvcrt.dll");
    char brand[49];
    unsigned short cw0;
    unsigned i, done = 0, f;
    if (!divisor)
        divisor = 1;
    if (!mult || mult > 1000)
        mult = 1;
    setvbuf(stdout, NULL, _IONBF, 0);
    buf = VirtualAlloc(NULL, 65536, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
    jit = VirtualAlloc(NULL, 65536, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE);
    jit_rw = VirtualAlloc(NULL, 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READ);
    p_GetTickCount = (void *)GetProcAddress(k32, "GetTickCount");
    p_GetCurrentThreadId = (void *)GetProcAddress(k32, "GetCurrentThreadId");
    p_GetLastError = (void *)GetProcAddress(k32, "GetLastError");
    p_QPC = (void *)GetProcAddress(k32, "QueryPerformanceCounter");
    p_TlsGetValue = (void *)GetProcAddress(k32, "TlsGetValue");
    p_strlen = (void *)GetProcAddress(crt, "strlen");
    p_memcpy = (void *)GetProcAddress(crt, "memcpy");
    InitializeCriticalSection(&cs);
    tls_slot = TlsAlloc();
    TlsSetValue(tls_slot, (void *)(uintptr_t)7);
    ev_set = CreateEventA(NULL, TRUE, TRUE, NULL);
    AddVectoredExceptionHandler(1, veh);
    detect(brand);
    __asm__ volatile("fnstcw %0" : "=m"(cw0));
    printf("TGAP-BEGIN arch=%s reps=%d divisor=%u mult=%u cw0=%#x brand=\"%s\" features:", ARCH, REPS, divisor, mult, cw0, brand);
    for (f = 1; f < sizeof(fname_) / sizeof(fname_[0]); f++)
        printf(" %s=%d", fname_[f], feat[f]);
    printf("\n");
    for (i = 0; i < sizeof(rows) / sizeof(rows[0]); i++)
    {
        const struct row *r = &rows[i];
        int x87 = !strcmp(r->cls, "x87") || !strcmp(r->cls, "x87t"), pass;
        if (filter && !strstr(r->name, filter) && strcmp(r->cls, filter))
            continue;
        if (r->need && !feat[r->need])
        {
            printf("TGAP %s %-8s %-34s SKIP no-%s\n", ARCH, r->cls, r->name, fname_[r->need]);
            continue;
        }
        /* x87 rows run twice: CW 0x27f (53-bit precision: the MSVC CRT default, what Windows games run) and CW 0x37f
         * (64-bit precision: the x87 power-on and mingw/gcc default), the latter as class x87pc64 / x87tpc64 */
        for (pass = 0; pass < (x87 ? 2 : 1); pass++)
        {
            double t[REPS], first, t0;
            uint64_t n64 = (uint64_t)r->iters * mult / divisor / (pass ? 8 : 1);
            uint32_t n = n64 > 0xffffffffu ? 0xffffffffu : (uint32_t)n64;
            unsigned short cw = pass ? 0x37f : 0x27f;
            char cls[16], name[48];
            int k;
            snprintf(cls, sizeof(cls), "%s%s", r->cls, pass ? "pc64" : "");
            snprintf(name, sizeof(name), "%s%s", r->name, pass ? "_pc64" : "");
            if (!n)
                n = 1;
            if (x87)
                __asm__ volatile("fldcw %0" : : "m"(cw));
            init_buf();
            t0 = qpc_ns();
            r->fn(n, buf);
            first = (qpc_ns() - t0) / ((double)n * r->ops);
            for (k = 0; k < REPS; k++)
            {
                init_buf();
                t0 = qpc_ns();
                r->fn(n, buf);
                t[k] = (qpc_ns() - t0) / ((double)n * r->ops);
            }
            if (x87)
                __asm__ volatile("fldcw %0" : : "m"(cw0));
            qsort(t, REPS, sizeof(t[0]), cmpd);
            printf("TGAP %s %-8s %-34s iters=%u ops=%u unit=%s ns_op_min=%.4f ns_op_med=%.4f ns_op_first=%.4f\n", ARCH,
                   cls, name, n, r->ops, r->unit, t[0], t[REPS / 2], first);
            done++;
        }
    }
    printf("TGAP-DONE %u sink=%u tvar=%u gvar=%u\n", done, (unsigned)sink, tvar, gvar);
    return 0;
}
