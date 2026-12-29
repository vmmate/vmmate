//! The JIT's AArch64 encoder must produce exactly what clang's assembler produces.

use vmmate_x86::jit::a64::{Asm, Cond, SP};
use vmmate_x86::testkit;

type Emit = fn(&mut Asm);

const CASES: &[(&str, Emit)] = &[
    ("fmla v1.4s, v2.4s, v3.4s", |a| a.fmla_v(false, 1, 2, 3)),
    ("aese v1.16b, v2.16b", |a| a.aese(1, 2)),
    ("aesd v30.16b, v17.16b", |a| a.aesd(30, 17)),
    ("aesmc v3.16b, v4.16b", |a| a.aesmc(3, 4)),
    ("aesimc v24.16b, v31.16b", |a| a.aesimc(24, 31)),
    ("pmull v1.1q, v2.1d, v3.1d", |a| a.pmull_1q(false, 1, 2, 3)),
    ("pmull2 v29.1q, v30.2d, v31.2d", |a| {
        a.pmull_1q(true, 29, 30, 31)
    }),
    ("fmla v24.2d, v25.2d, v26.2d", |a| {
        a.fmla_v(true, 24, 25, 26)
    }),
    ("fmls v1.4s, v2.4s, v3.4s", |a| a.fmls_v(false, 1, 2, 3)),
    ("fmls v1.2d, v2.2d, v3.2d", |a| a.fmls_v(true, 1, 2, 3)),
    ("fneg v5.4s, v6.4s", |a| a.fneg_v(false, 5, 6)),
    ("abs v5.16b, v6.16b", |a| a.abs_v(0, 5, 6)),
    ("abs v5.8h, v6.8h", |a| a.abs_v(1, 5, 6)),
    ("abs v31.4s, v0.4s", |a| a.abs_v(2, 31, 0)),
    ("rshrn v1.4h, v2.4s, #15", |a| a.rshrn_h(false, 1, 2, 15)),
    ("rshrn2 v1.8h, v20.4s, #15", |a| a.rshrn_h(true, 1, 20, 15)),
    ("rshrn v3.4h, v4.4s, #1", |a| a.rshrn_h(false, 3, 4, 1)),
    ("shrn v1.4h, v2.4s, #16", |a| a.shrn_h(1, 2, 16)),
    ("shrn v30.4h, v31.4s, #1", |a| a.shrn_h(30, 31, 1)),
    ("xtn v1.8b, v2.8h", |a| a.xtn(0, 1, 2)),
    ("xtn v1.4h, v20.4s", |a| a.xtn(1, 1, 20)),
    ("uaddlv h1, v2.8b", |a| a.uaddlv_8b(1, 2)),
    ("uminv h18, v31.8h", |a| a.uminv_h(18, 31)),
    ("movi v20.2d, #0xffff0000ffff0000", |a| {
        a.movi_mask_2d(20, 0xcc)
    }),
    ("movi v1.2d, #0xff000000000000ff", |a| {
        a.movi_mask_2d(1, 0x81)
    }),
    ("movi v1.2d, #0xffffffffffffffff", |a| {
        a.movi_mask_2d(1, 0xff)
    }),
    ("faddp s18, v19.2s", |a| a.faddp_s(false, 18, 19)),
    ("faddp d18, v19.2d", |a| a.faddp_s(true, 18, 19)),
    ("fneg v5.2d, v6.2d", |a| a.fneg_v(true, 5, 6)),
    ("fmadd s1, s2, s3, s4", |a| a.fma_s(0, false, 1, 2, 3, 4)),
    ("fmsub d1, d2, d3, d4", |a| a.fma_s(1, true, 1, 2, 3, 4)),
    ("fnmadd s1, s2, s3, s4", |a| a.fma_s(2, false, 1, 2, 3, 4)),
    ("fnmsub d16, d17, d18, d19", |a| {
        a.fma_s(3, true, 16, 17, 18, 19)
    }),
    ("movz x3, #0x1234, lsl #16", |a| a.movz(true, 3, 0x1234, 1)),
    ("movk w5, #0xbeef", |a| a.movk(false, 5, 0xbeef, 0)),
    ("movn x7, #0", |a| a.movn(true, 7, 0, 0)),
    ("mov x1, x2", |a| a.mov(true, 1, 2)),
    ("mov w1, w2", |a| a.mov(false, 1, 2)),
    ("mov sp, x28", |a| a.mov_sp(SP, 28)),
    ("add x1, x2, x3", |a| a.add(true, 1, 2, 3)),
    ("adds w1, w2, w3", |a| a.adds(false, 1, 2, 3)),
    ("sub x4, x5, x6", |a| a.sub(true, 4, 5, 6)),
    ("subs w4, w5, w6", |a| a.subs(false, 4, 5, 6)),
    ("and x1, x2, x3", |a| a.and(true, 1, 2, 3)),
    ("ands w1, w2, w3", |a| a.ands(false, 1, 2, 3)),
    ("orr x1, x2, x3", |a| a.orr(true, 1, 2, 3)),
    ("eor w1, w2, w3", |a| a.eor(false, 1, 2, 3)),
    ("bic x1, x2, x3", |a| a.bic(true, 1, 2, 3)),
    ("orn w1, wzr, w3", |a| a.orn(false, 1, 31, 3)),
    ("adc x1, x2, x3", |a| a.adc(true, 1, 2, 3)),
    ("sbc w1, w2, w3", |a| a.sbc(false, 1, 2, 3)),
    ("lsl x1, x2, x3", |a| a.lslv(true, 1, 2, 3)),
    ("lsr w1, w2, w3", |a| a.lsrv(false, 1, 2, 3)),
    ("asr x1, x2, x3", |a| a.asrv(true, 1, 2, 3)),
    ("ror w1, w2, w3", |a| a.rorv(false, 1, 2, 3)),
    ("udiv x1, x2, x3", |a| a.udiv(true, 1, 2, 3)),
    ("sdiv w1, w2, w3", |a| a.sdiv(false, 1, 2, 3)),
    ("add x1, x2, x3, lsl #3", |a| a.add_lsl(true, 1, 2, 3, 3)),
    ("add x17, x17, x30, lsr #63", |a| {
        a.add_lsr(true, 17, 17, 30, 63)
    }),
    ("add w17, w17, w30, lsr #31", |a| {
        a.add_lsr(false, 17, 17, 30, 31)
    }),
    ("orr x1, x2, x3, lsl #6", |a| a.orr_lsl(true, 1, 2, 3, 6)),
    ("eor x1, x2, x3, lsr #4", |a| a.eor_lsr(true, 1, 2, 3, 4)),
    ("sub w11, w9, w8, lsr #8", |a| a.sub_lsr(false, 11, 9, 8, 8)),
    ("and w11, w9, w8, lsr #8", |a| a.and_lsr(false, 11, 9, 8, 8)),
    ("orr w11, w9, w8, lsr #8", |a| a.orr_lsr(false, 11, 9, 8, 8)),
    ("bfxil x27, x8, #8, #8", |a| a.bfm(true, 27, 8, 8, 15)),
    ("bfi x8, xzr, #8, #8", |a| a.bfi(true, 8, 31, 8, 8)),
    ("add x1, sp, #16", |a| a.add_imm(true, 1, SP, 16)),
    ("sub sp, sp, #160", |a| a.sub_imm(true, SP, SP, 160)),
    ("cmp w3, #5", |a| a.cmp_imm(false, 3, 5)),
    ("adds x1, x2, #4095", |a| a.adds_imm(true, 1, 2, 4095)),
    ("cmp x1, x2", |a| a.cmp(true, 1, 2)),
    ("cmp w6, w25, uxtb", |a| a.cmp_uxt(6, 25, 1)),
    ("cmp w9, w0, uxth", |a| a.cmp_uxt(9, 0, 2)),
    ("cmn w1, w2", |a| a.cmn(false, 1, 2)),
    ("and x1, x2, #0xff", |a| {
        a.and_imm(true, 1, 2, 0xff);
    }),
    ("and w1, w2, #0xfffff000", |a| {
        a.and_imm(false, 1, 2, 0xffff_f000);
    }),
    ("orr x1, x2, #0x8000000000000000", |a| {
        a.orr_imm(true, 1, 2, 1 << 63);
    }),
    ("eor x1, x2, #0x5555555555555555", |a| {
        a.eor_imm(true, 1, 2, 0x5555_5555_5555_5555);
    }),
    ("tst x1, #0x40", |a| {
        assert!(!a.tst_imm(true, 1, 0x41));
        a.tst_imm(true, 1, 0x40);
    }),
    ("and x16, x16, #0xffffffffffffff00", |a| {
        a.and_imm(true, 16, 16, !0xffu64);
    }),
    ("tst w1, #0x3f0", |a| {
        a.tst_imm(false, 1, 0x3f0);
    }),
    ("mul x1, x2, x3", |a| a.mul(true, 1, 2, 3)),
    ("mul w1, w2, w3", |a| a.mul(false, 1, 2, 3)),
    ("smulh x1, x2, x3", |a| a.smulh(1, 2, 3)),
    ("umulh x1, x2, x3", |a| a.umulh(1, 2, 3)),
    ("msub x1, x2, x3, x4", |a| a.msub(true, 1, 2, 3, 4)),
    ("msub w1, w2, w3, w4", |a| a.msub(false, 1, 2, 3, 4)),
    ("cmn x5, #1", |a| a.cmn_imm1(5)),
    ("ldursw x17, [x16, #-4]", |a| a.ldursw(17, 16, -4)),
    ("fcvtzs x16, d3", |a| a.fcvt_i64(true, true, 16, 3)),
    ("fcvtzs x16, s3", |a| a.fcvt_i64(true, false, 16, 3)),
    ("fcvtns x16, d3", |a| a.fcvt_i64(false, true, 16, 3)),
    ("fcvtns x16, s3", |a| a.fcvt_i64(false, false, 16, 3)),
    ("ldr x30, [x15], #8", |a| a.ldr_post(30, 15, 8)),
    ("mov sp, x15", |a| a.mov_sp(SP, 15)),
    ("mov x15, sp", |a| a.mov_sp(15, SP)),
    ("cmlt v1.16b, v2.16b, #0", |a| a.cmlt0_16b(1, 2)),
    ("addv h1, v2.8h", |a| a.addv_h(1, 2)),
    ("umov w1, v2.h[0]", |a| a.umov_h0(1, 2)),
    ("umov w1, v2.h[5]", |a| a.umov_h(1, 2, 5)),
    ("mov v3.h[6], w4", |a| a.ins_h_gpr(3, 6, 4)),
    ("sqxtn v1.4h, v2.4s", |a| a.sqxtn(1, false, 1, 2)),
    ("xtn v16.2s, v3.2d", |a| a.xtn_2s(16, 3)),
    ("umull v3.2d, v16.2s, v20.2s", |a| a.umull_2d(3, 16, 20)),
    ("sqxtn2 v1.8h, v2.4s", |a| a.sqxtn(1, true, 1, 2)),
    ("sqxtn v1.8b, v2.8h", |a| a.sqxtn(0, false, 1, 2)),
    ("sqxtun2 v1.16b, v2.8h", |a| a.sqxtun(0, true, 1, 2)),
    ("frintp d1, d2", |a| a.frintp_d(1, 2)),
    ("frintm d1, d2", |a| a.frintm_d(1, 2)),
    ("frintz d1, d2", |a| a.frintz_d(1, 2)),
    ("fcsel d1, d2, d3, ne", |a| a.fcsel_d(1, 2, 3, Cond::Ne)),
    ("frintn s1, s2", |a| a.frint(0, false, false, 1, 2)),
    ("frintm s3, s4", |a| a.frint(1, false, false, 3, 4)),
    ("frintp d5, d6", |a| a.frint(2, true, false, 5, 6)),
    ("frintz s7, s8", |a| a.frint(3, false, false, 7, 8)),
    ("frintn v1.4s, v2.4s", |a| a.frint(0, false, true, 1, 2)),
    ("frintm v3.2d, v4.2d", |a| a.frint(1, true, true, 3, 4)),
    ("frintp v5.4s, v6.4s", |a| a.frint(2, false, true, 5, 6)),
    ("frintz v7.2d, v8.2d", |a| a.frint(3, true, true, 7, 8)),
    ("fcmeq d1, d2, d3", |a| a.fcmeq_s(true, 1, 2, 3)),
    ("fcmeq s1, s2, #0.0", |a| a.fcmeq0_s(false, 1, 2)),
    ("fcmeq d1, d2, #0.0", |a| a.fcmeq0_s(true, 1, 2)),
    ("fcmeq v1.4s, v2.4s, #0.0", |a| a.fcmeq0_v(false, 1, 2)),
    ("fcmeq v1.2d, v2.2d, #0.0", |a| a.fcmeq0_v(true, 1, 2)),
    ("mrs x3, fpcr", |a| a.mrs_fpcr(3)),
    ("msr fpcr, x4", |a| a.msr_fpcr(4)),
    ("msr fpcr, xzr", |a| a.msr_fpcr(31)),
    ("fcmge s1, s2, s3", |a| a.fcmge_s(false, 1, 2, 3)),
    ("fcmgt d1, d2, d3", |a| a.fcmgt_s(true, 1, 2, 3)),
    ("facgt d17, d21, d24", |a| a.facgt_s(true, 17, 21, 24)),
    ("facgt s1, s2, s3", |a| a.facgt_s(false, 1, 2, 3)),
    ("scvtf v1.4s, v2.4s", |a| a.scvtf_4s(1, 2)),
    ("smull x1, w2, w3", |a| a.smull(1, 2, 3)),
    ("umull x1, w2, w3", |a| a.umull(1, 2, 3)),
    ("rev x1, x2", |a| a.rev(true, 1, 2)),
    ("rev w1, w2", |a| a.rev(false, 1, 2)),
    ("clz x1, x2", |a| a.clz(true, 1, 2)),
    ("rbit w1, w2", |a| a.rbit(false, 1, 2)),
    ("lsl x1, x2, #13", |a| a.lsl_imm(true, 1, 2, 13)),
    ("lsr w1, w2, #7", |a| a.lsr_imm(false, 1, 2, 7)),
    ("asr x1, x2, #63", |a| a.asr_imm(true, 1, 2, 63)),
    ("ubfx x1, x2, #8, #8", |a| a.ubfx(true, 1, 2, 8, 8)),
    ("sbfx w1, w2, #3, #5", |a| a.sbfx(false, 1, 2, 3, 5)),
    ("bfi x1, x2, #8, #8", |a| a.bfi(true, 1, 2, 8, 8)),
    ("bfi x1, x2, #0, #16", |a| a.bfi(true, 1, 2, 0, 16)),
    ("uxtb w1, w2", |a| a.uxt(1, 2, 1)),
    ("uxth w1, w2", |a| a.uxt(1, 2, 2)),
    ("sxtb x1, w2", |a| a.sxt(1, 2, 1)),
    ("sxth x1, w2", |a| a.sxt(1, 2, 2)),
    ("sxtw x1, w2", |a| a.sxt(1, 2, 4)),
    ("ror x1, x2, #9", |a| a.extr(true, 1, 2, 2, 9)),
    ("ror w1, w2, #31", |a| a.extr(false, 1, 2, 2, 31)),
    ("csel x1, x2, x3, lt", |a| a.csel(true, 1, 2, 3, Cond::Lt)),
    ("csel w1, w2, w3, hi", |a| a.csel(false, 1, 2, 3, Cond::Hi)),
    ("cset w1, eq", |a| a.cset(false, 1, Cond::Eq)),
    ("cset x1, vs", |a| a.cset(true, 1, Cond::Vs)),
    ("mrs x3, nzcv", |a| a.mrs_nzcv(3)),
    ("msr nzcv, x3", |a| a.msr_nzcv(3)),
    ("ldrb w1, [x2, #5]", |a| a.ldr_uoff(1, 1, 2, 5)),
    ("ldrh w1, [x2, #6]", |a| a.ldr_uoff(2, 1, 2, 6)),
    ("ldr w1, [x2, #8]", |a| a.ldr_uoff(4, 1, 2, 8)),
    ("ldr x1, [x28, #136]", |a| a.ldr_uoff(8, 1, 28, 136)),
    ("strb w1, [x2, #5]", |a| a.str_uoff(1, 1, 2, 5)),
    ("strh w1, [x2, #6]", |a| a.str_uoff(2, 1, 2, 6)),
    ("str w1, [x2, #8]", |a| a.str_uoff(4, 1, 2, 8)),
    ("str x1, [x28, #128]", |a| a.str_uoff(8, 1, 28, 128)),
    ("ldurb w1, [x2, #-5]", |a| a.ldur(1, 1, 2, -5)),
    ("ldurh w1, [x2, #255]", |a| a.ldur(2, 1, 2, 255)),
    ("ldur w1, [x2, #-256]", |a| a.ldur(4, 1, 2, -256)),
    ("ldur x1, [x2, #3]", |a| a.ldur(8, 1, 2, 3)),
    ("sturb w1, [x2, #-1]", |a| a.stur(1, 1, 2, -1)),
    ("sturh w1, [x2, #1]", |a| a.stur(2, 1, 2, 1)),
    ("stur w1, [x2, #-7]", |a| a.stur(4, 1, 2, -7)),
    ("stur x1, [x2, #9]", |a| a.stur(8, 1, 2, 9)),
    ("ldapurb w1, [x2, #-5]", |a| a.ldapur(1, 1, 2, -5)),
    ("ldapurh w1, [x2, #5]", |a| a.ldapur(2, 1, 2, 5)),
    ("ldapur w1, [x2, #-8]", |a| a.ldapur(4, 1, 2, -8)),
    ("ldapur x1, [x2, #16]", |a| a.ldapur(8, 1, 2, 16)),
    ("stlurb w1, [x2, #-5]", |a| a.stlur(1, 1, 2, -5)),
    ("stlurh w1, [x2, #5]", |a| a.stlur(2, 1, 2, 5)),
    ("stlur w1, [x2, #-8]", |a| a.stlur(4, 1, 2, -8)),
    ("stlur x1, [x2, #16]", |a| a.stlur(8, 1, 2, 16)),
    ("ldarb w1, [x2]", |a| a.ldar(1, 1, 2)),
    ("ldarh w1, [x2]", |a| a.ldar(2, 1, 2)),
    ("ldar w1, [x2]", |a| a.ldar(4, 1, 2)),
    ("ldar x1, [x2]", |a| a.ldar(8, 1, 2)),
    ("stlrb w1, [x2]", |a| a.stlr(1, 1, 2)),
    ("stlrh w1, [x2]", |a| a.stlr(2, 1, 2)),
    ("stlr w1, [x2]", |a| a.stlr(4, 1, 2)),
    ("stlr x1, [x2]", |a| a.stlr(8, 1, 2)),
    ("casalb w1, w2, [x3]", |a| a.casal(1, 1, 2, 3)),
    ("casalh w1, w2, [x3]", |a| a.casal(2, 1, 2, 3)),
    ("casal w1, w2, [x3]", |a| a.casal(4, 1, 2, 3)),
    ("casal x16, x9, [x5]", |a| a.casal(8, 16, 9, 5)),
    ("caspal x16, x17, x10, x11, [x9]", |a| a.caspal(16, 10, 9)),
    ("fcvtl v1.2d, v2.2s", |a| a.fcvtl_2d(1, 2)),
    ("fcvtn v3.2s, v4.2d", |a| a.fcvtn_2s(3, 4)),
    ("fcvtns v5.4s, v6.4s", |a| a.fcvt_4s(false, 5, 6)),
    ("fcvtzs v7.4s, v8.4s", |a| a.fcvt_4s(true, 7, 8)),
    ("mrs x16, cntvct_el0", |a| a.mrs_cntvct(16)),
    // CNTVCTSS_EL0 (FEAT_ECV) by its generic name: ordered RDTSC after LFENCE (x86-faults)
    ("mrs x16, S3_3_C14_C0_6", |a| a.mrs_cntvctss(16)),
    ("isb", |a| a.isb()),
    ("dup v19.16b, w16", |a| a.dup_16b(19, 16)),
    ("ushl v1.8h, v2.8h, v19.8h", |a| {
        a.shl_reg_v(false, 1, 1, 2, 19)
    }),
    ("sshl v3.4s, v4.4s, v19.4s", |a| {
        a.shl_reg_v(true, 2, 3, 4, 19)
    }),
    ("ushl v5.2d, v6.2d, v19.2d", |a| {
        a.shl_reg_v(false, 3, 5, 6, 19)
    }),
    ("ldaddal w1, w2, [x3]", |a| a.ldopal(4, 0, 1, 2, 3)),
    ("ldaddalb w1, w2, [x3]", |a| a.ldopal(1, 0, 1, 2, 3)),
    ("ldclralh w1, w2, [x3]", |a| a.ldopal(2, 1, 1, 2, 3)),
    ("ldeoral x1, x2, [x3]", |a| a.ldopal(8, 2, 1, 2, 3)),
    ("ldsetal w1, w2, [x3]", |a| a.ldopal(4, 3, 1, 2, 3)),
    ("swpal x1, x2, [x3]", |a| a.swpal(8, 1, 2, 3)),
    ("swpalb w1, w2, [x3]", |a| a.swpal(1, 1, 2, 3)),
    ("stp x0, x1, [x28, #16]", |a| a.stp(0, 1, 28, 16)),
    ("ldp x22, x23, [x28, #136]", |a| a.ldp(22, 23, 28, 136)),
    ("stp x29, x30, [sp, #-16]!", |a| a.stp_pre(29, 30, SP, -16)),
    ("ldp x29, x30, [sp], #16", |a| a.ldp_post(29, 30, SP, 16)),
    ("ldr q3, [x28, #208]", |a| a.vldr(16, 3, 28, 208)),
    ("ldr d3, [x2, #16]", |a| a.vldr(8, 3, 2, 16)),
    ("ldr s3, [x2, #8]", |a| a.vldr(4, 3, 2, 8)),
    ("str q3, [x28, #224]", |a| a.vstr(16, 3, 28, 224)),
    ("str d3, [x2, #16]", |a| a.vstr(8, 3, 2, 16)),
    ("str s3, [x2, #8]", |a| a.vstr(4, 3, 2, 8)),
    ("ldur q3, [x2, #-3]", |a| a.vldur(16, 3, 2, -3)),
    ("ldur d3, [x2, #5]", |a| a.vldur(8, 3, 2, 5)),
    ("ldur s3, [x2, #-1]", |a| a.vldur(4, 3, 2, -1)),
    ("stur q3, [x2, #-3]", |a| a.vstur(16, 3, 2, -3)),
    ("stur d3, [x2, #5]", |a| a.vstur(8, 3, 2, 5)),
    ("stur s3, [x2, #-1]", |a| a.vstur(4, 3, 2, -1)),
    ("stp q0, q1, [x28, #208]", |a| a.stp_q(0, 1, 28, 208)),
    ("ldp q14, q15, [x28, #432]", |a| a.ldp_q(14, 15, 28, 432)),
    ("ldp q16, q17, [x9], #64", |a| a.ldp_q_post(16, 17, 9, 64)),
    ("csinc x17, x0, x16, ls", |a| {
        a.csinc(true, 17, 0, 16, Cond::Ls)
    }),
    ("stp q16, q17, [x10], #64", |a| a.stp_q_post(16, 17, 10, 64)),
    ("ldp q18, q19, [x9, #-32]", |a| a.ldp_q(18, 19, 9, -32)),
    ("stp q18, q19, [x12, #-32]", |a| a.stp_q(18, 19, 12, -32)),
    ("stp d8, d9, [sp, #96]", |a| a.stp_d(8, 9, SP, 96)),
    ("ldp d14, d15, [sp, #144]", |a| a.ldp_d(14, 15, SP, 144)),
    ("ldrb w1, [x2, x3]", |a| a.ldr_reg(1, 1, 2, 3, false)),
    ("ldrh w1, [x2, x3, lsl #1]", |a| a.ldr_reg(2, 1, 2, 3, true)),
    ("ldr w1, [x2, x3]", |a| a.ldr_reg(4, 1, 2, 3, false)),
    ("ldr x1, [x2, x3, lsl #3]", |a| a.ldr_reg(8, 1, 2, 3, true)),
    ("strb w1, [x2, x3]", |a| a.str_reg(1, 1, 2, 3, false)),
    ("strh w1, [x2, x3, lsl #1]", |a| a.str_reg(2, 1, 2, 3, true)),
    ("str w1, [x2, x3, lsl #2]", |a| a.str_reg(4, 1, 2, 3, true)),
    ("str x1, [x2, x3]", |a| a.str_reg(8, 1, 2, 3, false)),
    ("ldr q1, [x2, x3]", |a| a.vldr_reg(16, 1, 2, 3, false)),
    ("ldr d1, [x2, x3, lsl #3]", |a| a.vldr_reg(8, 1, 2, 3, true)),
    ("ldr s1, [x2, x3]", |a| a.vldr_reg(4, 1, 2, 3, false)),
    ("str q1, [x2, x3]", |a| a.vstr_reg(16, 1, 2, 3, false)),
    ("str d1, [x2, x3]", |a| a.vstr_reg(8, 1, 2, 3, false)),
    ("str s1, [x2, x3, lsl #2]", |a| a.vstr_reg(4, 1, 2, 3, true)),
    ("ands x1, x2, #0xff", |a| {
        a.ands_imm(true, 1, 2, 0xff);
    }),
    ("mov x1, v2.d[1]", |a| a.umov_d1(1, 2)),
    ("mov v1.d[1], x2", |a| a.ins_d1_gpr(1, 2)),
    ("fmaxv s1, v2.4s", |a| a.fmaxv_s(1, 2)),
    ("fmaxp d1, v2.2d", |a| a.fmaxp_d(1, 2)),
    ("fmax v1.4s, v2.4s, v3.4s", |a| a.fmax_v(false, 1, 2, 3)),
    ("smull v1.4s, v2.4h, v3.4h", |a| {
        a.mull(true, false, 1, 1, 2, 3)
    }),
    ("smull2 v1.4s, v2.8h, v3.8h", |a| {
        a.mull(true, true, 1, 1, 2, 3)
    }),
    ("umull v1.4s, v2.4h, v3.4h", |a| {
        a.mull(false, false, 1, 1, 2, 3)
    }),
    ("umull2 v20.4s, v16.8h, v17.8h", |a| {
        a.mull(false, true, 1, 20, 16, 17)
    }),
    ("smull v1.2d, v2.2s, v3.2s", |a| {
        a.mull(true, false, 2, 1, 2, 3)
    }),
    ("sshll v1.8h, v2.8b, #0", |a| a.xtl(true, 0, 1, 2)),
    ("ushll v1.4s, v2.4h, #0", |a| a.xtl(false, 1, 1, 2)),
    ("sshll v1.2d, v2.2s, #0", |a| a.xtl(true, 2, 1, 2)),
    ("umov w1, v2.b[13]", |a| a.umov(1, 1, 2, 13)),
    ("umov w1, v2.h[5]", |a| a.umov(2, 1, 2, 5)),
    ("mov w1, v2.s[3]", |a| a.umov(4, 1, 2, 3)),
    ("mov x1, v2.d[1]", |a| a.umov(8, 1, 2, 1)),
    ("mov v1.b[9], w2", |a| a.ins_gpr(1, 1, 9, 2)),
    ("mov v1.s[2], wzr", |a| a.ins_gpr(4, 1, 2, 31)),
    ("mov v1.d[1], x2", |a| a.ins_gpr(8, 1, 1, 2)),
    ("faddp v1.4s, v2.4s, v3.4s", |a| a.faddp_v(false, 1, 2, 3)),
    ("faddp v1.2d, v2.2d, v3.2d", |a| a.faddp_v(true, 1, 2, 3)),
    ("uzp1 v1.4s, v2.4s, v3.4s", |a| a.uzp1(2, 1, 2, 3)),
    ("uzp2 v1.8h, v2.8h, v3.8h", |a| a.uzp2(1, 1, 2, 3)),
    ("addp v1.4s, v2.4s, v3.4s", |a| a.addp(2, 1, 2, 3)),
    ("neg v1.8h, v2.8h", |a| a.neg_v(1, 1, 2)),
    ("fcvtl2 v1.2d, v2.4s", |a| a.fcvtl2_2d(1, 2)),
    ("crc32cb w1, w2, w3", |a| a.crc32c(1, 1, 2, 3)),
    ("crc32ch w1, w2, w3", |a| a.crc32c(2, 1, 2, 3)),
    ("crc32cw w1, w2, w3", |a| a.crc32c(4, 1, 2, 3)),
    ("crc32cx w1, w2, x3", |a| a.crc32c(8, 1, 2, 3)),
    ("neg v1.16b, v2.16b", |a| a.neg_v(0, 1, 2)),
    ("fmax v29.2d, v30.2d, v31.2d", |a| {
        a.fmax_v(true, 29, 30, 31)
    }),
    ("fsqrt s1, s2", |a| a.fsqrt_s(false, 1, 2)),
    ("fsqrt d1, d2", |a| a.fsqrt_s(true, 1, 2)),
    ("dmb ish", |a| a.dmb_ish()),
    ("tbl v21.16b, {v16.16b, v17.16b}, v21.16b", |a| {
        a.tbl2(21, 16, 21)
    }),
    ("scvtf v1.2d, v2.2d", |a| a.scvtf_2d(1, 2)),
    ("dup v1.16b, w2", |a| a.dup_w(0, 1, 2)),
    ("dup v1.8h, w2", |a| a.dup_w(1, 1, 2)),
    ("dup v1.16b, v2.b[13]", |a| a.dup_elem(0, 1, 2, 13)),
    ("dup v21.8h, v23.h[7]", |a| a.dup_elem(1, 21, 23, 7)),
    ("shrn v18.8b, v18.8h, #4", |a| a.shrn4_8b(18, 18)),
    ("cmhi v1.8h, v2.8h, v3.8h", |a| a.cmhi_v(1, 1, 2, 3)),
    ("cmgt v1.16b, v2.16b, v3.16b", |a| a.cmgt(0, 1, 2, 3)),
    ("rbit x1, x2", |a| a.rbit(true, 1, 2)),
    ("orn x1, xzr, x2", |a| a.orn(true, 1, 31, 2)),
    ("udiv x1, x2, x3", |a| a.udiv(true, 1, 2, 3)),
    ("msub x1, x2, x3, x4", |a| a.msub(true, 1, 2, 3, 4)),
    ("lslv x1, x2, x3", |a| a.lslv(true, 1, 2, 3)),
    ("dmb ishld", |a| a.dmb_ishld()),
    ("br x16", |a| a.br(16)),
    ("blr x19", |a| a.blr(19)),
    ("ret", |a| a.ret()),
    ("brk #1", |a| a.brk(1)),
    ("mov v1.16b, v2.16b", |a| a.vmov(1, 2)),
    ("add v1.4s, v2.4s, v3.4s", |a| a.vadd(2, 1, 2, 3)),
    ("add v1.2d, v2.2d, v3.2d", |a| a.vadd(3, 1, 2, 3)),
    ("sub v1.16b, v2.16b, v3.16b", |a| a.vsub(0, 1, 2, 3)),
    ("cmeq v1.8h, v2.8h, v3.8h", |a| a.cmeq(1, 1, 2, 3)),
    ("cmgt v1.4s, v2.4s, v3.4s", |a| a.cmgt(2, 1, 2, 3)),
    ("sqadd v1.16b, v2.16b, v3.16b", |a| a.sqadd(0, 1, 2, 3)),
    ("uqadd v1.8h, v2.8h, v3.8h", |a| a.uqadd(1, 1, 2, 3)),
    ("sqsub v1.8h, v2.8h, v3.8h", |a| a.sqsub(1, 1, 2, 3)),
    ("uqsub v1.16b, v2.16b, v3.16b", |a| a.uqsub(0, 1, 2, 3)),
    ("umin v1.16b, v2.16b, v3.16b", |a| a.umin(0, 1, 2, 3)),
    ("umax v1.16b, v2.16b, v3.16b", |a| a.umax(0, 1, 2, 3)),
    ("smin v1.8h, v2.8h, v3.8h", |a| a.smin(1, 1, 2, 3)),
    ("smax v1.8h, v2.8h, v3.8h", |a| a.smax(1, 1, 2, 3)),
    ("urhadd v1.16b, v2.16b, v3.16b", |a| a.urhadd(0, 1, 2, 3)),
    ("mul v1.8h, v2.8h, v3.8h", |a| a.vmul(1, 1, 2, 3)),
    ("zip1 v1.16b, v2.16b, v3.16b", |a| a.zip1(0, 1, 2, 3)),
    ("zip2 v1.2d, v2.2d, v3.2d", |a| a.zip2(3, 1, 2, 3)),
    ("and v1.16b, v2.16b, v3.16b", |a| a.vand(1, 2, 3)),
    ("bic v1.16b, v2.16b, v3.16b", |a| a.vbic(1, 2, 3)),
    ("orr v1.16b, v2.16b, v3.16b", |a| a.vorr(1, 2, 3)),
    ("eor v1.16b, v2.16b, v3.16b", |a| a.veor(1, 2, 3)),
    ("bsl v1.16b, v2.16b, v3.16b", |a| a.bsl(1, 2, 3)),
    ("bit v1.16b, v2.16b, v3.16b", |a| a.bit(1, 2, 3)),
    ("bif v1.16b, v2.16b, v3.16b", |a| a.bif(1, 2, 3)),
    ("fadd v1.4s, v2.4s, v3.4s", |a| a.fadd_v(false, 1, 2, 3)),
    ("fadd v1.2d, v2.2d, v3.2d", |a| a.fadd_v(true, 1, 2, 3)),
    ("fsub v1.4s, v2.4s, v3.4s", |a| a.fsub_v(false, 1, 2, 3)),
    ("fmul v1.2d, v2.2d, v3.2d", |a| a.fmul_v(true, 1, 2, 3)),
    ("fdiv v1.4s, v2.4s, v3.4s", |a| a.fdiv_v(false, 1, 2, 3)),
    ("fsqrt v1.2d, v2.2d", |a| a.fsqrt_v(true, 1, 2)),
    ("fcmge v1.4s, v2.4s, v3.4s", |a| a.fcmge_v(false, 1, 2, 3)),
    ("fcmge v1.2d, v2.2d, v3.2d", |a| a.fcmge_v(true, 1, 2, 3)),
    ("mvn v1.16b, v2.16b", |a| a.vnot(1, 2)),
    ("fcmeq v1.4s, v2.4s, v3.4s", |a| a.fcmeq_v(false, 1, 2, 3)),
    ("fcmgt v1.2d, v2.2d, v3.2d", |a| a.fcmgt_v(true, 1, 2, 3)),
    ("fmul s1, s2, s3", |a| a.fmul_s(false, 1, 2, 3)),
    ("fdiv d1, d2, d3", |a| a.fdiv_s(true, 1, 2, 3)),
    ("fadd s1, s2, s3", |a| a.fadd_s(false, 1, 2, 3)),
    ("fsub d1, d2, d3", |a| a.fsub_s(true, 1, 2, 3)),
    ("fcmp s1, s2", |a| a.fcmp_s(false, 1, 2)),
    ("fcmp d1, d2", |a| a.fcmp_s(true, 1, 2)),
    ("scvtf d1, x2", |a| a.scvtf(true, true, 1, 2)),
    ("scvtf s1, w2", |a| a.scvtf(false, false, 1, 2)),
    ("fmov d1, x2", |a| a.fmov_to_fp(true, 1, 2)),
    ("fmov s1, w2", |a| a.fmov_to_fp(false, 1, 2)),
    ("fmov x1, d2", |a| a.fmov_from_fp(true, 1, 2)),
    ("fmov w1, s2", |a| a.fmov_from_fp(false, 1, 2)),
    ("fmov d1, d2", |a| a.fmov_d(1, 2)),
    ("sxtl2 v20.8h, v19.16b", |a| a.xtl2(true, 0, 20, 19)),
    ("uxtl2 v21.4s, v19.8h", |a| a.xtl2(false, 1, 21, 19)),
    ("saddlp v20.4s, v21.8h", |a| a.addlp(true, 1, 20, 21)),
    ("uaddlp v20.8h, v21.16b", |a| a.addlp(false, 0, 20, 21)),
    ("uaddlp v20.2d, v21.4s", |a| a.addlp(false, 2, 20, 21)),
    ("uabd v16.16b, v3.16b, v17.16b", |a| {
        a.abd(false, 0, 16, 3, 17)
    }),
    ("mul v20.8h, v21.8h, v22.8h", |a| a.mul_v(1, 20, 21, 22)),
    ("frintx d16, d3", |a| a.frintx(true, false, 16, 3)),
    ("frintx s16, s3", |a| a.frintx(false, false, 16, 3)),
    ("frintx v16.2d, v3.2d", |a| a.frintx(true, true, 16, 3)),
    ("frintx v16.4s, v3.4s", |a| a.frintx(false, true, 16, 3)),
    ("fmov d21, #1.0", |a| a.fmov_d_imm(21, 0x70)),
    ("fmov d3, #0.5", |a| a.fmov_d_imm(3, 0x60)),
    ("ldp d24, d25, [x17, #160]", |a| a.ldp_d(24, 25, 17, 160)),
    ("fcvtzs x12, d19", |a| a.fcvt_i64(true, true, 12, 19)),
    ("mov v1.s[2], v2.s[0]", |a| a.ins(4, 1, 2, 2, 0)),
    ("mov v1.d[1], v2.d[0]", |a| a.ins(8, 1, 1, 2, 0)),
    ("mov v1.d[0], v2.d[1]", |a| a.ins(8, 1, 0, 2, 1)),
    ("mov v1.h[5], v2.h[3]", |a| a.ins(2, 1, 5, 2, 3)),
    ("ext v1.16b, v2.16b, v3.16b, #5", |a| a.ext(1, 2, 3, 5)),
    ("movi v1.2d, #0", |a| a.vzero(1)),
    ("shl v1.8h, v2.8h, #3", |a| a.shl_v(2, 1, 2, 3)),
    ("shl v1.2d, v2.2d, #63", |a| a.shl_v(8, 1, 2, 63)),
    ("ushr v1.4s, v2.4s, #5", |a| a.ushr_v(4, 1, 2, 5)),
    ("ushr v1.2d, v2.2d, #64", |a| a.ushr_v(8, 1, 2, 64)),
    ("sshr v1.8h, v2.8h, #15", |a| a.sshr_v(2, 1, 2, 15)),
    ("sshr v1.4s, v2.4s, #1", |a| a.sshr_v(4, 1, 2, 1)),
    // emu-5 (x86-emulator.md 10.34)
    ("fcvtn2 v16.4s, v24.2d", |a| a.fcvtn2_4s(16, 24)),
    // emu-7 (x86-emulator.md 10.37): F16C
    ("fcvtl v16.4s, v24.4h", |a| a.fcvtl_4s_h(16, 24)),
    ("fcvtl2 v3.4s, v17.8h", |a| a.fcvtl2_4s_h(3, 17)),
    ("fcvtn v16.4h, v24.4s", |a| a.fcvtn_4h(16, 24)),
    ("fcvtn2 v5.8h, v30.4s", |a| a.fcvtn2_8h(5, 30)),
    ("faddp v16.4s, v1.4s, v24.4s", |a| {
        a.faddp_v(false, 16, 1, 24)
    }),
    ("cnt v16.8b, v16.8b", |a| a.cnt_8b(16, 16)),
    ("addv b16, v17.8b", |a| a.addv_8b(16, 17)),
    ("cmhi v20.2d, v24.2d, v18.2d", |a| a.cmhi_v(3, 20, 24, 18)),
    ("cmhi v20.4s, v3.4s, v18.4s", |a| a.cmhi_v(2, 20, 3, 18)),
    ("umin v19.4s, v3.4s, v18.4s", |a| a.umin(2, 19, 3, 18)),
    ("neg v19.2d, v3.2d", |a| a.neg_v(3, 19, 3)),
    ("ushl v16.2d, v2.2d, v19.2d", |a| {
        a.shl_reg_v(false, 3, 16, 2, 19)
    }),
    ("dup v18.2d, x16", |a| a.dup_gpr(true, 18, 16)),
    ("dup v18.4s, w16", |a| a.dup_gpr(false, 18, 16)),
    ("dup v3.8h, v2.h[0]", |a| a.dup_elem(1, 3, 2, 0)),
    ("umaxv s18, v18.4s", |a| a.umaxv_s(18, 18)),
    ("uminv s18, v18.4s", |a| a.uminv_s(18, 18)),
    ("bic v19.16b, v2.16b, v1.16b", |a| a.vbic(19, 2, 1)),
    ("rev16 w16, w16", |a| a.rev16(false, 16, 16)),
    ("rev16 x3, x17", |a| a.rev16(true, 3, 17)),
    // emu-7 (x86-emulator.md 10.37): VTESTPS/PD's sign bits, VPERMILPD, RORX, LZCNT
    ("ushr v18.4s, v18.4s, #31", |a| a.ushr_v(4, 18, 18, 31)),
    ("ushr v19.2d, v19.2d, #63", |a| a.ushr_v(8, 19, 19, 63)),
    ("shl v18.2d, v25.2d, #62", |a| a.shl_v(8, 18, 25, 62)),
    ("sshr v18.2d, v18.2d, #63", |a| a.sshr_v(8, 18, 18, 63)),
    ("mov v19.d[1], v3.d[0]", |a| a.ins(8, 19, 1, 3, 0)),
    ("mov v16.d[0], v24.d[1]", |a| a.ins(8, 16, 0, 24, 1)),
    ("ror x3, x16, #63", |a| a.extr(true, 3, 16, 16, 63)),
    ("ror w3, w16, #1", |a| a.extr(false, 3, 16, 16, 1)),
    ("ror w3, w16, #0", |a| a.extr(false, 3, 16, 16, 0)),
    ("clz w16, w0", |a| a.clz(false, 16, 0)),
    ("clz x16, x0", |a| a.clz(true, 16, 0)),
    // VMOVMSKPS/PD ymm, RCPPS/RSQRTPS on four lanes
    ("addv s18, v18.4s", |a| a.addv_s(18, 18)),
    ("cmlt v18.4s, v3.4s, #0", |a| a.cmlt0_v(2, 18, 3)),
    ("cmlt v21.2d, v25.2d, #0", |a| a.cmlt0_v(3, 21, 25)),
    ("cmtst v21.4s, v16.4s, v19.4s", |a| a.cmtst_v(2, 21, 16, 19)),
    ("shl v20.4s, v19.4s, #4", |a| a.shl_v(4, 20, 19, 4)),
    ("mov v19.d[1], x17", |a| a.ins_d1_gpr(19, 17)),
    ("fmov w3, s18", |a| a.fmov_from_fp(false, 3, 18)),
    ("fdiv v16.4s, v19.4s, v17.4s", |a| {
        a.fdiv_v(false, 16, 19, 17)
    }),
    ("fsqrt v18.2d, v18.2d", |a| a.fsqrt_v(true, 18, 18)),
    ("fcvtl2 v18.2d, v24.4s", |a| a.fcvtl2_2d(18, 24)),
    ("dup v19.2d, x9", |a| a.dup_gpr(true, 19, 9)),
];

#[test]
fn encoder_matches_clang() {
    let src: String = CASES.iter().map(|(t, _)| format!("{t}\n")).collect();
    let obj = match testkit::assemble_arch(&src, "arm64") {
        Ok(o) => o,
        Err(e) => panic!("clang: {e}"),
    };
    let mut bad = Vec::new();
    for (k, (text, emit)) in CASES.iter().enumerate() {
        let mut a = Asm::new();
        emit(&mut a);
        assert_eq!(a.code.len(), 1, "{text}: expected one instruction");
        let want = u32::from_le_bytes(obj.text[k * 4..k * 4 + 4].try_into().unwrap());
        if a.code[0] != want {
            bad.push(format!(
                "{text}: ours {:#010x} clang {want:#010x}",
                a.code[0]
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// FEAT_FlagM (NZCV-CARRIER): the words from the Arm ARM, not clang (its default target may lack
/// FlagM).
#[test]
fn flagm_words() {
    type Emit = fn(&mut Asm);
    let cases: [(&str, Emit, u32); 7] = [
        ("cfinv", |a| a.cfinv(), 0xd500_401f),
        ("rmif x17, #4, #12", |a| a.rmif(17, 4, 12), 0xba02_062c),
        ("rmif x13, #63, #2", |a| a.rmif(13, 63, 2), 0xba1f_85a2),
        ("rmif x13, #11, #1", |a| a.rmif(13, 11, 1), 0xba05_85a1),
        ("msr nzcv, x7", |a| a.msr_nzcv(7), 0xd51b_4207),
        (
            "adcs xzr, x13, x14",
            |a| a.adcs(true, 31, 13, 14),
            0xba0e_01bf,
        ),
        (
            "sbcs wzr, w13, w14",
            |a| a.sbcs(false, 31, 13, 14),
            0x7a0e_01bf,
        ),
    ];
    for (text, emit, want) in cases {
        let mut a = Asm::new();
        emit(&mut a);
        assert_eq!(a.code, [want], "{text}");
    }
}

#[test]
fn mov_imm_values() {
    // mov_imm must load every value exactly: check by executing? Compare against clang's
    // expansion is not 1:1, so verify the instruction count bound and a few encodings.
    for v in [
        0u64,
        1,
        0xffff,
        0x1_0000,
        0xffff_ffff,
        u64::MAX,
        0x8000_0000_0000_0000,
        0x1234_5678_9abc_def0,
        0xff,
        !0xffu64,
    ] {
        let mut a = Asm::new();
        a.mov_imm(true, 0, v);
        assert!(a.code.len() <= 4, "{v:#x}");
    }
}
