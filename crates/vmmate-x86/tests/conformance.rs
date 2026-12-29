//! Conformance: hand-written x86-64 snippets run natively under Rosetta 2 (the oracle) and in
//! the emulator (interpreter and JIT, each TSO strategy); the full register, flag, XMM and
//! memory state must match. Flags an instruction leaves undefined are masked per snippet.

use vmmate_x86::Mode;
use vmmate_x86::jit::{Config, Tso};
use vmmate_x86::state::fl;
use vmmate_x86::testkit::{self, Case, GoldenOracle, Rng};

const ALL: u64 = fl::ARITH | fl::DF;
const NOAF: u64 = ALL & !fl::AF;
const CO: u64 = fl::CF | fl::OF;
const SZPC: u64 = fl::SF | fl::ZF | fl::PF | fl::CF;

/// (name, AT&T source, defined-flags mask)
const SNIPPETS: &[(&str, &str, u64)] = &[
    (
        "add_sub64",
        "add %rcx,%rax; adc %rdx,%r8; sub %r9,%r10; sbb %r11,%r12",
        ALL,
    ),
    (
        "add_sub8_16",
        "addb %cl,%al; addw %dx,%r8w; sub %ch,%dl; sbbw $7,%r9w; adcb $-1,%r10b",
        ALL,
    ),
    (
        "add_sub32_imm",
        "add $0x7fffffff,%eax; sub $-128,%ecx; adc $1,%edx; cmp $5,%r8d",
        ALL,
    ),
    (
        "logic",
        "and %rcx,%rax; or %edx,%r8d; xor %r9w,%r10w; test %r11b,%r12b",
        NOAF,
    ),
    (
        "logic_imm",
        "and $0x0f0f,%ax; or $-2,%rcx; xorb $0x80,%dl; test $0x100,%r8d",
        NOAF,
    ),
    (
        "inc_dec_neg_not",
        "inc %rax; dec %ecx; neg %dx; not %r8; incb %r9b; decw %r10w",
        ALL,
    ),
    ("neg_zero", "xor %eax,%eax; neg %rax; neg %rcx", ALL),
    (
        "setcc_after_cmp64",
        "cmp %rcx,%rax; seto %r8b; setno %r9b; setb %r10b; setae %r11b; sete %r12b; setne %r13b; setbe %r14b; seta %r15b; \
      cmp %rdx,%rcx; sets %al; setns %ah; setp %dl; setnp %dh; setl %r8b; setge %r9b; setle %r10b; setg %r11b",
        ALL,
    ),
    (
        "setcc_after_cmp8",
        "cmp %cl,%al; seto %r8b; setb %r10b; sete %r12b; setbe %r14b; sets %r15b; setp %r9b; setl %r11b; setle %r13b",
        ALL,
    ),
    (
        "setcc_after_add",
        "add %rcx,%rax; seto %r8b; setb %r10b; sete %r12b; setbe %r14b; sets %r15b; setp %r9b; setl %r11b; setle %r13b",
        ALL,
    ),
    (
        "setcc_after_logic",
        "and %rcx,%rax; setb %r10b; setbe %r14b; sets %r15b; setp %r9b; setl %r11b; setle %r13b",
        NOAF,
    ),
    (
        "setcc_after_inc",
        "stc; inc %eax; setb %r10b; seta %r9b; setl %r11b; clc; dec %cl; setbe %r14b; seto %r8b",
        ALL,
    ),
    ("mul64", "mul %rcx", CO),
    (
        "mul8_16_32",
        "mulb %cl; mov %rax,%r8; mulw %dx; mov %rax,%r9; mov %rdx,%r10; mull %r11d",
        CO,
    ),
    (
        "imul_forms",
        "imul %rdx,%r8; imul $-7,%r9,%r10; imul $1000,%r11d,%r12d; imulw $3,%r13w,%r14w",
        CO,
    ),
    (
        "imul1",
        "imul %rcx; mov %rax,%r8; mov %rdx,%r9; imulb %cl; mov %rax,%r10; imull %r11d",
        CO,
    ),
    (
        "div",
        "mov $7,%ecx; xor %edx,%edx; div %rcx; mov %rax,%r8; mov $1000,%r9d; mov %r10d,%eax; xor %edx,%edx; divl %r9d",
        0,
    ),
    (
        "idiv",
        "mov $-13,%rcx; mov %r8,%rax; cqo; idiv %rcx; mov %rax,%r9; mov $77,%r10w; mov %r11w,%ax; cwd; idivw %r10w",
        0,
    ),
    (
        "div8",
        "mov $9,%cl; movzwl %r8w,%eax; and $0x3ff,%eax; divb %cl",
        0,
    ),
    (
        "shifts_imm",
        "shl $5,%rax; shr $3,%ecx; sar $7,%dx; rol $9,%r8; ror $1,%r9d",
        NOAF,
    ),
    (
        "shift_by_1",
        "shl %rax; setc %r8b; seto %r9b; shr %ecx; seto %r10b; sar %dx; rcl %r11; rcr %r12d",
        NOAF,
    ),
    (
        "shift_cl",
        "shl %cl,%rax; mov %rdx,%rcx; shr %cl,%r8; sar %cl,%r9",
        SZPC,
    ),
    (
        "shift_count_zero",
        "xor %ecx,%ecx; shr %cl,%r8d; rol %cl,%r9d; shl %cl,%r10; shld %cl,%r11d,%r12d; sar $0,%r13d",
        ALL,
    ),
    (
        "tzcnt_lzcnt",
        "tzcnt %rax,%rcx; setc %r8b; lzcnt %edx,%r9d; setz %r10b; xor %r11d,%r11d; tzcnt %r11w,%r12w; lzcnt %r11,%r13",
        fl::CF | fl::ZF,
    ),
    (
        "unaligned_moves",
        "movdqu 1(%rsi),%xmm0; movups %xmm0,3(%rdi); movsd 5(%rsi),%xmm1; movss %xmm1,7(%rdi)",
        ALL,
    ),
    (
        "rotate_cl",
        "and $31,%ecx; rol %cl,%eax; ror %cl,%r8; rcl %cl,%r9d",
        fl::CF,
    ),
    (
        "shift8_16",
        "shlb $3,%al; shrw $5,%cx; sarb $2,%dl; rolw $4,%r8w; rorb $3,%r9b",
        fl::CF,
    ),
    (
        "rcl_rcr_small",
        "stc; rclb $3,%al; rcrw $5,%cx; rclb $9,%dl; rcrb $1,%r8b",
        fl::CF,
    ),
    (
        "shld_shrd",
        "shld $7,%rcx,%rax; shrd $9,%rdx,%r8; shld $3,%r9w,%r10w; shrd $1,%r11d,%r12d",
        SZPC,
    ),
    (
        "shld_cl",
        "and $15,%ecx; inc %ecx; shld %cl,%rdx,%rax; shrd %cl,%r8,%r9",
        SZPC,
    ),
    (
        "bt_reg",
        "bt $5,%rax; setc %r8b; bts %rcx,%rdx; setc %r9b; btr $63,%r10; btc %r11,%r12",
        fl::CF,
    ),
    (
        "bt_mem",
        "mov $100,%ecx; bts %rcx,(%rbx); btr %rcx,8(%rbx); mov $-20,%rdx; btc %rdx,0x40(%rbx); btl $33,0x10(%rbx)",
        fl::CF,
    ),
    // phase 2 native JIT paths (flags dead afterwards, so the fast paths are taken)
    (
        "cmpxchg8b_16b",
        "mov (%rbx),%rax; mov 8(%rbx),%rdx; lock cmpxchg16b (%rbx); setz %r8b; \
         mov $1,%eax; xor %edx,%edx; cmpxchg16b 16(%rbx); setz %r9b; \
         mov 32(%rbx),%eax; mov 36(%rbx),%edx; lock cmpxchg8b 32(%rbx); setz %r10b; \
         mov $5,%eax; cmpxchg8b 40(%rbx); setz %r11b",
        fl::ZF,
    ),
    (
        "pinsrw_pextrw",
        "pinsrw $1,%eax,%xmm0; pinsrw $7,%ecx,%xmm1; pinsrw $3,8(%rbx),%xmm2; pinsrw $12,%r9d,%xmm9; \
         pextrw $0,%xmm3,%r10d; pextrw $5,%xmm4,%eax; pextrw $15,%xmm11,%r12d",
        ALL,
    ),
    // float -> int edges: NaN, +-2^31 boundaries, 2^63, ties-to-even (integer indefinite rules)
    (
        "cvt_f2i_edges",
        "mov $0x41e0000000000000,%rax; movq %rax,%xmm0; cvttsd2si %xmm0,%ecx; cvttsd2si %xmm0,%rdx; \
         mov $0x7ff8000000000000,%rax; movq %rax,%xmm1; cvttsd2si %xmm1,%r8d; cvtsd2si %xmm1,%r9; \
         mov $0x43e0000000000000,%rax; movq %rax,%xmm2; cvttsd2si %xmm2,%r10; cvtsd2si %xmm2,%rbx; \
         mov $0x4004000000000000,%rax; movq %rax,%xmm3; cvtsd2si %xmm3,%r11d; cvttsd2si %xmm3,%rsi; \
         mov $0xc1e0000000200000,%rax; movq %rax,%xmm5; cvttsd2si %xmm5,%r12d; cvttsd2si %xmm5,%rdi; \
         mov $0x41dfffffffc00000,%rax; movq %rax,%xmm6; cvttsd2si %xmm6,%r15d; \
         mov $0x4f000000,%eax; movd %eax,%xmm4; cvttss2si %xmm4,%r13d; cvtss2si %xmm4,%r14",
        ALL,
    ),
    // flags consumed in a later block (producer unknown at translate time: cond_dynamic)
    (
        "flags_across_blocks",
        "cmp %rcx,%rax; jne 1f; nop; 1: setl %r8b; setle %r9b; setb %r10b; setbe %r11b; seto %bl; \
         test %rdx,%rdx; jz 2f; nop; 2: sets %r12b; setle %r13b; setb %bh; \
         cmpl %esi,%edi; ja 3f; 3: setge %r14b; setp %r15b; setbe %cl; \
         testl %esi,%edi; jnz 4f; 4: setl %dl; setg %dh; \
         bt $3,%rax; jc 5f; nop; 5: setnc %al",
        ALL,
    ),
    (
        "mul_dead_flags",
        "mulq %rcx; mov %rax,%r8; mov %rdx,%r9; cmp %rax,%rax; mull %esi; mov %eax,%r10d; mov %edx,%r11d; cmp %rax,%rax; \
         imulq %rdi; mov %rdx,%r12; cmp %rax,%rax; imull %r13d; cmp %rax,%rax",
        ALL,
    ),
    (
        "div_fast_and_slow",
        "mov %rcx,%rax; or $1,%rsi; xor %edx,%edx; divq %rsi; mov %rax,%r8; mov %rdx,%r9; cmp %rax,%rax; \
         mov %rdi,%rax; cqo; or $3,%r10; idivq %r10; mov %rax,%r11; cmp %rax,%rax; \
         mov %r12d,%eax; xor %edx,%edx; or $5,%r13d; divl %r13d; mov %eax,%r14d; cmp %rax,%rax; \
         mov %r15d,%eax; cltd; or $7,%ecx; idivl %ecx; cmp %rax,%rax; \
         mov $1,%edx; mov $3,%esi; mov %rdi,%rax; divq %rsi; cmp %rax,%rax",
        ALL,
    ),
    (
        "bsf_bsr_dead_and_zf",
        "or $1,%rcx; bsf %rcx,%rax; bsr %rcx,%rdx; cmp %rax,%rax; and $0xff00,%esi; bsf %esi,%r9d; setz %r10b; \
         bsr %rsi,%r11; setnz %r12b; cmp %rax,%rax",
        ALL,
    ),
    (
        "bt_family_cf",
        "bt $5,%rax; setc %r8b; bts $40,%rcx; setc %r9b; mov %edx,%r10d; and $31,%r10d; btr %r10d,%esi; setc %r11b; \
         btc %r10,%rdi; adc $0,%r12; btw $3,%r13w; setc %r14b; btsl $7,8(%rbx); setc %r15b; cmp %rax,%rax",
        ALL,
    ),
    (
        "rotate8_16_dead_flags",
        "rorw $8,%ax; rolb $3,%cl; rolw $5,%dx; rorb $1,%r8b; rorw $8,16(%rbx); cmp %rax,%rax",
        ALL,
    ),
    (
        "pshuflw_pshufhw",
        "pshuflw $0x1b,%xmm1,%xmm2; pshufhw $0x4e,%xmm3,%xmm4; pshuflw $0xe4,%xmm5,%xmm5; pshufhw $0x00,%xmm6,%xmm6",
        ALL,
    ),
    (
        "bsf_bsr",
        "or $1,%rcx; bsf %rcx,%rax; bsr %rcx,%rdx; or $0x10,%r8w; bsf %r8w,%r9w; bsr %r8d,%r10d",
        fl::ZF,
    ),
    (
        "popcnt",
        "popcnt %rax,%rcx; popcnt %dx,%r8w; xor %r9d,%r9d; popcnt %r9,%r10",
        ALL,
    ),
    (
        "movzx_movsx",
        "movzbl %cl,%eax; movsbq %dl,%r8; movzwl %r9w,%r10d; movswl %r11w,%r12d; movslq %r13d,%r14; mov %ecx,%r15d",
        ALL,
    ),
    (
        "high8",
        "mov %ah,%cl; mov %dl,%bh; movzbl %ah,%esi; mov $0x12,%ch; add %ch,%dh; xchg %ah,%al",
        ALL,
    ),
    (
        "mov_imm",
        "mov $0x8000,%ax; mov $-1,%ecx; movabs $0x123456789abcdef0,%rdx; movq $-5,%r8; movb $7,%r9b",
        ALL,
    ),
    (
        "memory",
        "and $0xff,%rcx; mov (%rsi),%rax; mov %rcx,8(%rdi); movl $0x12345678,16(%rdi); mov (%rsi,%rcx,4),%edx; \
      mov %r8w,0x20(%rdi,%rcx,2); movb $-1,3(%rsi); addq $9,0x28(%rdi); subl %r9d,0x30(%rdi); orw $0x101,0x34(%rdi)",
        ALL,
    ),
    (
        "rip_relative",
        "lea 1f(%rip),%rax; mov 1f(%rip),%rcx; addq 1f(%rip),%rdx; jmp 2f; 1: .quad 0x1122334455667788; 2:",
        ALL,
    ),
    (
        "lea",
        "lea 0x10(%rax,%rcx,8),%rdx; lea -5(%r8),%r9d; lea (%r10,%r11),%r12w; lea 0x7fffffff(,%r13,4),%r14",
        ALL,
    ),
    (
        "lea_addr32",
        "lea 0x10(%eax,%ecx,2),%rdx; lea -1(%r8d),%r9",
        ALL,
    ),
    (
        "push_pop",
        "push %rax; pushq $-5; pushw $3; popw %r10w; pop %rcx; pop %rdx; push %rsp; pop %r11; pushq 8(%rsi); popq 0x10(%rdi)",
        ALL,
    ),
    (
        "call_ret",
        "call 1f; jmp 2f; 1: pop %r8; push %r8; ret; 2: call 3f; jmp 4f; 3: ret $0; 4:",
        ALL,
    ),
    (
        "call_indirect",
        "lea 1f(%rip),%rax; call *%rax; jmp 2f; 1: mov %rsp,%r9; ret; 2: lea 3f(%rip),%rcx; mov %rcx,(%rdi); call *(%rdi); jmp 4f; 3: ret; 4:",
        ALL,
    ),
    (
        "jmp_indirect",
        "lea 1f(%rip),%rax; jmp *%rax; ud2; 1: lea 2f(%rip),%rcx; mov %rcx,8(%rdi); jmp *8(%rdi); ud2; 2:",
        ALL,
    ),
    (
        "ret_imm",
        "pushq $0; pushq $0; call 1f; jmp 2f; 1: ret $16; 2:",
        ALL,
    ),
    (
        "leave",
        "push %rbp; mov %rsp,%rbp; sub $32,%rsp; movq $5,-8(%rbp); leave",
        ALL,
    ),
    (
        "cmov",
        "cmp %rcx,%rax; cmovo %rdx,%r8; cmovb %rdx,%r9; cmovae %r8,%r10; cmove %rdx,%r11; cmovne %rax,%r12; \
      cmovl %r9d,%r10d; cmovge %r9d,%r13d; cmovle 8(%rsi),%r14; cmovg %cx,%r15w; cmovp %rax,%rdx; cmovs %rcx,%rax",
        ALL,
    ),
    (
        "loop_dec_jnz",
        "mov $10,%ecx; xor %eax,%eax; 1: add %rcx,%rax; dec %rcx; jnz 1b",
        ALL,
    ),
    (
        "loop_insn",
        "mov $5,%ecx; 1: inc %rdx; loop 1b; mov $3,%ecx; 2: dec %r8; cmp $0,%r8; loopne 2b",
        ALL,
    ),
    (
        "jrcxz",
        "xor %ecx,%ecx; jrcxz 1f; ud2; 1: mov $1,%ecx; jrcxz 2f; inc %rax; 2:",
        ALL,
    ),
    (
        "branch_tree",
        "cmp %rcx,%rax; jl 1f; ja 2f; mov $1,%r8; jmp 9f; 1: jb 3f; mov $2,%r8; jmp 9f; 2: jg 4f; mov $3,%r8; jmp 9f; \
      3: mov $4,%r8; jmp 9f; 4: test %al,%al; js 5f; jp 6f; mov $5,%r8; jmp 9f; 5: mov $6,%r8; jmp 9f; 6: mov $7,%r8; 9:",
        ALL,
    ),
    ("rep_movsb", "mov $40,%ecx; rep movsb", ALL),
    (
        "rep_movsb_overlap",
        "lea 1(%rsi),%rdi; mov $20,%ecx; rep movsb",
        ALL,
    ),
    (
        "rep_stos",
        "mov $8,%ecx; rep stosq; mov $5,%ecx; rep stosw; mov $3,%ecx; rep stosb",
        ALL,
    ),
    (
        "lods",
        "lodsb; mov %rax,%r8; lodsw; lodsl; mov %rax,%r9; lodsq",
        ALL,
    ),
    ("std_movsq", "std; mov $4,%ecx; rep movsq; cld", ALL),
    ("std_stosd", "std; mov $3,%ecx; rep stosl; movsb; cld", ALL),
    (
        "cmps_scas",
        "mov $32,%ecx; repe cmpsb; mov %rcx,%r8; mov 0x40(%rdi),%al; mov $64,%ecx; repne scasb; mov $4,%ecx; repe cmpsq",
        ALL,
    ),
    (
        "cmps_equal",
        "mov %rsi,%rdi; mov $16,%ecx; repe cmpsb; scasl",
        ALL,
    ),
    // CMPS in generated code: every size, REPE/REPNE, a common prefix that ends at a
    // planted difference, RCX = 0 keeping the flags of the CMP before, and one without REP
    (
        "cmps_forms",
        "mov %rsi,%r8; mov %rdi,%r9; mov $40,%ecx; rep movsb; mov %r8,%rsi; mov %r9,%rdi; \
         notb 21(%rdi); mov $64,%ecx; repe cmpsb; mov %rcx,%r10; pushf; pop %r11; \
         mov %r8,%rsi; mov %r9,%rdi; mov $10,%ecx; repe cmpsw; mov %rcx,%r12; \
         mov %r8,%rsi; mov %r9,%rdi; mov $3,%ecx; repe cmpsl; mov %rcx,%r13; \
         mov %r8,%rsi; lea 0x200(%r9),%rdi; mov $30,%ecx; repne cmpsb; mov %rcx,%r14; \
         cmp %r8,%r9; xor %ecx,%ecx; repe cmpsl; cmpsw; cmpsb",
        ALL,
    ),
    // conditions on byte/word CMP/SUB/TEST flags set in an earlier block (cond_dynamic)
    (
        "cond_dynamic_small",
        "subb %cl,%al; jz 1f; 1: setbe %r8b; setl %r9b; seta %r10b; subw %cx,%dx; jz 2f; \
         2: setbe %r11b; setle %r12b; testb %cl,%dl; jz 3f; 3: setbe %r13b; setg %r14b; \
         cmpw %cx,%ax; js 4f; 4: setl %r15b; setb %bl",
        ALL,
    ),
    // INC/DEC keep a CF set by a byte/word producer of an earlier block (save_cf)
    (
        "save_cf_small",
        "subb %cl,%al; jz 1f; 1: incl %r8d; adcl $0,%r9d; addb %dl,%cl; jz 2f; 2: decl %r10d; \
         adcl $0,%r11d; subw %dx,%ax; jz 3f; 3: incl %r12d; adcl $0,%r13d; addw %ax,%dx; jz 4f; \
         4: decl %r14d; adcl $0,%r15d; testb %al,%cl; jz 5f; 5: incl %r8d; adcl $0,%r9d",
        ALL,
    ),
    // BT/BTS/BTR/BTC keep ZF (live here: materialized with the new CF)
    (
        "bt_keeps_zf",
        "test %eax,%eax; bt $3,%ecx; setz %r8b; setc %r9b; cmp %ecx,%edx; bt %ecx,%edx; jz 1f; \
         1: setz %r10b; setc %r11b; xor %r12d,%r12d; btsq $37,%r13; sete %r12b; adc $0,%r12d; \
         cmpb %al,%cl; btrw %ax,%r14w; setz %r15b; setc %bl; jz 2f; 2: btcl $31,%r9d; cmovz %r9d,%r8d; sbb %r10d,%r10d",
        fl::CF | fl::ZF | fl::DF,
    ),
    (
        "scas_forms",
        "mov 6(%rdi),%ax; mov $20,%ecx; repne scasw; mov %rcx,%r8; pushf; pop %r9; \
         lea -0x40(%rdi),%rdi; mov (%rdi),%eax; mov $5,%ecx; repe scasl; mov %rcx,%r10; scasb; \
         mov $0x1234567,%eax; scasl; mov 8(%rdi),%rax; scasq",
        ALL,
    ),
    (
        "cvtdq2pd_cld_std",
        "cvtdq2pd %xmm1,%xmm0; cvtdq2pd (%rsi),%xmm2; cvtdq2pd %xmm3,%xmm3; std; pushf; pop %r8; \
         cld; pushf; pop %r9; std; lea 8(%rdi),%rdi; movsb; cld; movsl",
        ALL,
    ),
    // CMPXCHG8B (CASAL when aligned): a match, a mismatch, locked, misaligned; only ZF changes
    (
        "cmpxchg8b_forms",
        // (EBX is stored: it must not hold the data pointer's low half, which depends on
        // where the test window lands; RSI addresses the data)
        "mov $0x11223344,%ebx; cmp %rcx,%rdx; mov (%rsi),%eax; mov 4(%rsi),%edx; cmpxchg8b (%rsi); \
         setz %r8b; cmpxchg8b 8(%rsi); setz %r9b; seto %r10b; lock cmpxchg8b (%rsi); setz %r11b; \
         mov 3(%rsi),%eax; mov 7(%rsi),%edx; lock cmpxchg8b 3(%rsi); setz %r12b; cmpxchg8b 16(%rsi)",
        ALL,
    ),
    // BT m, r (bit strings: the offset selects the element, negative offsets too), SAHF,
    // and the string instructions backward (DF = 1)
    (
        "bt_mem_reg_sahf",
        "lea 0x200(%rsi),%r8; mov $77,%ecx; bt %ecx,(%r8); setc %r9b; mov $-45,%ecx; bt %ecx,(%r8); \
         setc %r10b; mov $-3,%rdx; btq %rdx,8(%r8); setc %r11b; mov $1000,%eax; btw %ax,(%r8); \
         setc %r12b; mov $0x7fffffff,%edx; add $1,%edx; mov $0xd5c5,%eax; sahf; setc %r13b; \
         setz %r14b; sets %r15b; setp %bl; seto %bh; mov $0x0000,%eax; sahf; seto %cl",
        ALL,
    ),
    (
        "strings_backward",
        "lea 0x3f(%rsi),%rsi; lea 0x7f(%rdi),%rdi; std; mov $9,%ecx; rep movsb; lodsb; lodsw; \
         mov $5,%ecx; repne scasb; mov %rcx,%r8; mov $6,%ecx; repe cmpsw; mov %rcx,%r9; pushf; pop %r10; \
         lodsl; mov $3,%ecx; rep stosl; cld; lodsb",
        ALL,
    ),
    // PACKSSDW/PEXTRW/PINSRW, in place and from memory
    (
        "pack_pextrw_pinsrw",
        "movdqu (%rsi),%xmm0; movdqu 16(%rsi),%xmm1; movdqa %xmm0,%xmm2; packssdw %xmm1,%xmm2; \
         movdqa %xmm0,%xmm3; packssdw %xmm3,%xmm3; movdqa %xmm1,%xmm4; packsswb %xmm0,%xmm4; \
         movdqa %xmm1,%xmm5; packuswb 32(%rsi),%xmm5; movdqa %xmm0,%xmm6; packssdw 48(%rsi),%xmm6; \
         pextrw $0,%xmm2,%eax; pextrw $5,%xmm4,%ecx; pextrw $7,%xmm6,%r8d; \
         pinsrw $3,%edx,%xmm7; pinsrw $6,64(%rsi),%xmm8; pinsrw $0,%eax,%xmm7",
        ALL,
    ),
    (
        "x87_cw",
        // truncating 2.5 (directed rounding: the interpreter), then 1.0 natively (an inexact
        // native x87 result would show in MXCSR, an accepted deviation tested in x87.rs)
        "fnstcw (%rdi); movw $0x0e7f,2(%rdi); fldcw 2(%rdi); fnstcw 4(%rdi); mov $0x4004000000000000,%rax; \
         mov %rax,0x20(%rdi); fldl 0x20(%rdi); fistpl 8(%rdi); movw $0x037f,2(%rdi); fldcw 2(%rdi); \
         fnstcw 12(%rdi); fld1; fistpl 16(%rdi); fnstsw 18(%rdi)",
        ALL,
    ),
    // CMPXCHG: Rosetta 2 sets CF/SF/OF/AF/PF from DEST - accumulator; Intel/AMD hardware (SDM
    // "compares the accumulator with the destination", as Bochs/QEMU/FEX implement) from
    // accumulator - DEST. VMMate follows hardware, so only ZF is compared here.
    (
        "xchg_xadd_cmpxchg",
        "xchg %rax,%rcx; xchg %edx,(%rsi); xadd %r8,%r9; lock xadd %r10,8(%rsi); mov (%rsi),%rax; \
      cmpxchg %rcx,(%rsi); setz %r11b; cmpxchg %rdx,8(%rsi); setz %r12b; cmpxchgl %r13d,%r14d",
        fl::ZF | fl::DF,
    ),
    (
        "lock_rmw",
        "lock addq $5,(%rsi); lock incl 8(%rsi); lock orb $0x81,16(%rsi); lock negw 20(%rsi); lock btsq $3,24(%rsi); lock xchg %rax,32(%rsi)",
        fl::CF,
    ),
    ("xadd_same", "xadd %rax,%rax; xadd %ecx,%ecx", ALL),
    // RBP (x29 in the JIT) as the destination of instructions the JIT may run through its
    // interpreter helper: the helper stub used to restore x29 afterwards, undoing the write
    // (VLC's lost critical-section update). RBP is put back at the end.
    (
        "rbp_dest_rmw",
        "mov %rbp,%r13; mov %rcx,%rbp; xchg %rbp,(%rsi); lock xadd %rbp,8(%rsi); mov %rbp,%r8; \
         mov %rdx,%rax; lock cmpxchg %rbp,16(%rsi); setz %r9b; xchg %rbp,%r10; bswap %rbp; \
         xadd %rbp,%r11; lock xchg %rbp,24(%rsi); mov %rbp,%r15; mov %r13,%rbp",
        fl::ZF | fl::DF,
    ),
    (
        "cbw_family",
        "cbw; mov %rax,%r8; cwde; mov %rax,%r9; cdqe; mov %rax,%r10; cqo; mov %rdx,%r11; cdq; mov %rdx,%r12; cwd",
        ALL,
    ),
    (
        "flag_ops",
        "stc; cmc; setc %r8b; clc; setc %r9b; stc; lahf; mov %ah,%cl; and $0xd5,%ecx; mov $0xd5,%ah; sahf; setz %r10b",
        ALL,
    ),
    (
        "pushf_popf",
        "pushq $0x8d5; popfq; pushfq; pop %rax; and $0xcd5,%eax; pushq $0x400; popfq; pushfq; pop %rcx; and $0x4d5,%ecx; cld",
        ALL,
    ),
    (
        "adc_chain",
        "add %rcx,%rax; adc %rdx,%r8; adc $0,%r9; sbb %r10,%r11; sbb $1,%r12b; adc %r13w,%r14w",
        ALL,
    ),
    (
        "ops16",
        "add %cx,%ax; inc %dx; shl $3,%r8w; imul %r9w,%r10w",
        CO,
    ),
    ("bswap", "bswap %rax; bswap %ecx; bswap %r8", ALL),
    (
        "nops",
        "nop; xchg %ax,%ax; nopl (%rax); nopw 0x10(%rax,%rax,1); .byte 0x0f,0x1f,0x84,0,0,0,0,0; pause",
        ALL,
    ),
    (
        "fs_gs_free",
        "mov %rsi,%rax; add $8,%rax; mov (%rax),%rcx",
        ALL,
    ),
    // SSE / SSE2
    (
        "sse_moves",
        "movdqu (%rsi),%xmm0; movdqa 0x10(%rbx),%xmm1; movups %xmm2,(%rdi); movaps %xmm3,%xmm4; movd %eax,%xmm5; \
      movq %rcx,%xmm6; movd %xmm7,%edx; movq %xmm8,%r8; movss (%rsi),%xmm9; movsd 8(%rsi),%xmm10; movss %xmm11,%xmm12; \
      movsd %xmm13,%xmm14; movss %xmm15,0x20(%rdi); movq 0x30(%rsi),%xmm0; movq %xmm1,0x40(%rdi); movdqa %xmm2,0x50(%rbx)",
        ALL,
    ),
    (
        "sse_half_moves",
        "movlps 0x50(%rsi),%xmm2; movhps 0x58(%rsi),%xmm3; movhlps %xmm4,%xmm5; movlhps %xmm6,%xmm7; \
      movlpd %xmm8,0x60(%rdi); movhpd %xmm9,0x68(%rdi); movq %xmm10,%xmm11; movd 4(%rsi),%xmm12; movd %xmm13,8(%rdi); movntdq %xmm14,0x80(%rbx)",
        ALL,
    ),
    (
        "sse_int_add",
        "paddb %xmm1,%xmm0; paddw %xmm2,%xmm3; paddd %xmm4,%xmm5; paddq %xmm6,%xmm7; psubb %xmm8,%xmm9; \
      psubw %xmm10,%xmm11; psubd %xmm12,%xmm13; psubq (%rsi),%xmm14",
        ALL,
    ),
    (
        "sse_int_sat",
        "paddsb %xmm1,%xmm0; paddsw %xmm2,%xmm3; paddusb %xmm4,%xmm5; paddusw %xmm6,%xmm7; psubsb %xmm8,%xmm9; \
      psubsw %xmm10,%xmm11; psubusb %xmm12,%xmm13; psubusw %xmm14,%xmm15",
        ALL,
    ),
    (
        "sse_int_cmp",
        "pcmpeqb %xmm1,%xmm0; pcmpeqw %xmm2,%xmm3; pcmpeqd %xmm4,%xmm4; pcmpgtb %xmm6,%xmm7; pcmpgtw %xmm8,%xmm9; pcmpgtd %xmm10,%xmm11",
        ALL,
    ),
    (
        "sse_int_mul",
        "pmullw %xmm1,%xmm0; pmulhw %xmm2,%xmm3; pmulhuw %xmm4,%xmm5; pmuludq %xmm6,%xmm7; pmaddwd %xmm8,%xmm9; psadbw %xmm10,%xmm11",
        ALL,
    ),
    (
        "sse_int_minmax",
        "pminub %xmm1,%xmm0; pmaxub %xmm2,%xmm3; pminsw %xmm4,%xmm5; pmaxsw %xmm6,%xmm7; pavgb %xmm8,%xmm9; pavgw %xmm10,%xmm11",
        ALL,
    ),
    (
        "sse_unpack_pack",
        "punpcklbw %xmm1,%xmm0; punpcklwd %xmm2,%xmm3; punpckldq %xmm4,%xmm5; punpcklqdq %xmm6,%xmm7; \
      punpckhbw %xmm8,%xmm9; punpckhwd %xmm10,%xmm11; punpckhdq %xmm12,%xmm13; punpckhqdq %xmm14,%xmm15; \
      packsswb %xmm1,%xmm2; packssdw %xmm3,%xmm4; packuswb %xmm5,%xmm6",
        ALL,
    ),
    (
        "sse_logic",
        "pand %xmm1,%xmm0; por %xmm2,%xmm3; pxor %xmm4,%xmm5; pandn %xmm6,%xmm7; andps %xmm8,%xmm9; \
      andnpd %xmm10,%xmm11; orps %xmm12,%xmm13; xorpd %xmm14,%xmm15; pxor %xmm1,%xmm1",
        ALL,
    ),
    (
        "sse_shuffle",
        "pshufd $0x1b,%xmm1,%xmm0; pshufhw $0x93,%xmm2,%xmm3; pshuflw $0xe4,%xmm4,%xmm5; shufps $0x4e,%xmm6,%xmm7; \
      shufpd $1,%xmm8,%xmm9; unpcklps %xmm10,%xmm11; unpckhps %xmm12,%xmm13; unpcklpd %xmm14,%xmm15; unpckhpd %xmm0,%xmm1",
        ALL,
    ),
    (
        "sse_shift_imm",
        "psllw $3,%xmm0; psrld $5,%xmm1; psraw $2,%xmm2; psrlq $33,%xmm3; pslldq $5,%xmm4; psrldq $3,%xmm5; \
      psrad $31,%xmm6; psllq $64,%xmm7; psrlw $16,%xmm8; psraw $20,%xmm9",
        ALL,
    ),
    (
        "sse_shift_xmm",
        "mov $3,%eax; movq %rax,%xmm15; psllw %xmm15,%xmm0; psrld %xmm15,%xmm1; psraw %xmm15,%xmm2; psrlq %xmm15,%xmm3; psllq %xmm14,%xmm4",
        ALL,
    ),
    (
        "sse3",
        "movddup %xmm1,%xmm0; movsldup %xmm2,%xmm3; movshdup %xmm4,%xmm5; addsubps %xmm6,%xmm7; \
      addsubpd %xmm8,%xmm9; haddps %xmm10,%xmm11; haddpd %xmm12,%xmm13; hsubps %xmm14,%xmm15; hsubpd %xmm1,%xmm2",
        ALL,
    ),
    (
        "ssse3",
        "pshufb %xmm1,%xmm0; phaddw %xmm2,%xmm3; phaddd %xmm4,%xmm5; phaddsw %xmm6,%xmm7; pmaddubsw %xmm8,%xmm9; \
      phsubw %xmm10,%xmm11; phsubd %xmm12,%xmm13; phsubsw %xmm14,%xmm15; psignb %xmm1,%xmm3; psignw %xmm2,%xmm4; \
      psignd %xmm5,%xmm6; pmulhrsw %xmm7,%xmm8; pabsb %xmm9,%xmm10; pabsw %xmm11,%xmm12; pabsd %xmm13,%xmm14; \
      palignr $5,%xmm15,%xmm0; palignr $20,%xmm1,%xmm2; palignr $40,%xmm3,%xmm4",
        ALL,
    ),
    (
        // INC/DEC at a block entry must keep the CF of the previous block's producer (a CMP
        // whose lazy flags are still in registers), not the state's stale copy
        "incdec_cf_across_blocks",
        "mov $3,%r12d; xor %r13d,%r13d; 5: mov $1,%eax; cmp $2,%eax; jb 1f; nop; 1: dec %ecx; \
         setc %dl; add %edx,%r13d; mov $5,%eax; cmp $2,%eax; jae 2f; nop; 2: inc %r8d; setc %r9b; \
         add %r9d,%r13d; mov $1,%eax; add $-1,%eax; jb 6f; nop; 6: inc %r14d; setc %r15b; \
         add %r15d,%r13d; mov $1,%rax; cmp $2,%rax; jb 7f; nop; 7: dec %r14; setc %r15b; \
         add %r15d,%r13d; mov $3,%rax; add $-1,%rax; jb 8f; nop; 8: dec %r14d; setc %r15b; \
         add %r15d,%r13d; dec %r12d; jnz 5b; lea 4f(%rip),%rax; cmp $9,%ecx; jmp *%rax; \
         4: dec %ecx; setc %bl",
        ALL,
    ),
    (
        // PSHUFD broadcast (DUP) and 8/16-bit TEST/AND/OR/XOR feeding branches and SETcc
        // straight from NZCV
        "splat_and_narrow_tests",
        "pshufd $0x00,%xmm1,%xmm2; pshufd $0xff,%xmm3,%xmm4; pshufd $0x55,(%rbx),%xmm5; \
         pshufd $0xaa,%xmm6,%xmm6; test %al,%al; sete %cl; jne 1f; inc %r8; 1: testw %dx,%dx; \
         sets %r9b; js 2f; inc %r10; 2: andb $0x81,%r11b; setne %r12b; orw %ax,%dx; jns 3f; \
         inc %r13; 3: xorb %al,%al; setz %r14b; testb $0x80,%cl; setne %r15b",
        ALL,
    ),
    (
        "ssse3_shuffles",
        "pshufb %xmm0,%xmm0; pshufb (%rbx),%xmm1; pshufb %xmm3,%xmm2; palignr $0,%xmm4,%xmm5; \
      palignr $16,%xmm6,%xmm7; palignr $15,%xmm8,%xmm9; palignr $31,%xmm10,%xmm11; palignr $1,%xmm12,%xmm12; \
      palignr $8,0x20(%rbx),%xmm13; palignr $17,0x40(%rbx),%xmm14; palignr $32,%xmm15,%xmm15",
        ALL,
    ),
    (
        "sse_movmsk",
        "pmovmskb %xmm0,%eax; movmskps %xmm1,%ecx; movmskpd %xmm2,%edx; pmovmskb %xmm9,%r8d",
        ALL,
    ),
    (
        "sse_fp_packed",
        "addps %xmm1,%xmm0; subps %xmm2,%xmm3; mulps %xmm4,%xmm5; divps %xmm6,%xmm7; addpd %xmm8,%xmm9; \
      subpd %xmm10,%xmm11; mulpd %xmm12,%xmm13; divpd %xmm14,%xmm15",
        ALL,
    ),
    (
        "sse_fp_scalar",
        "addss %xmm1,%xmm0; subss %xmm2,%xmm3; mulsd %xmm4,%xmm5; divsd %xmm6,%xmm7; addsd (%rsi),%xmm8; mulss 4(%rsi),%xmm9",
        ALL,
    ),
    (
        "sse_fp_sqrt_minmax",
        "sqrtps %xmm1,%xmm0; sqrtsd %xmm2,%xmm3; minps %xmm4,%xmm5; maxpd %xmm6,%xmm7; minss %xmm8,%xmm9; maxsd %xmm10,%xmm11; sqrtss %xmm12,%xmm13; sqrtpd %xmm14,%xmm15",
        ALL,
    ),
    (
        "sse_cvt_int",
        "cvtsi2sd %rax,%xmm0; cvtsi2ss %ecx,%xmm1; cvtsi2sdl %edx,%xmm2; cvtsi2ssq %r8,%xmm3; \
      cvttsd2si %xmm4,%r9; cvtsd2si %xmm5,%r10d; cvttss2si %xmm6,%r11d; cvtss2si %xmm7,%r12",
        ALL,
    ),
    (
        "sse_cvt_fp",
        "cvtss2sd %xmm1,%xmm0; cvtsd2ss %xmm2,%xmm3; cvtdq2ps %xmm4,%xmm5; cvtps2dq %xmm6,%xmm7; cvttps2dq %xmm8,%xmm9; \
      cvtdq2pd %xmm10,%xmm11; cvtpd2dq %xmm12,%xmm13; cvttpd2dq %xmm14,%xmm15; cvtps2pd %xmm0,%xmm1; cvtpd2ps %xmm2,%xmm4",
        ALL,
    ),
    (
        "sse_comi",
        "comisd %xmm1,%xmm0; setb %r8b; setz %r9b; setp %r10b; ucomiss %xmm2,%xmm3; seta %r11b; ucomisd %xmm4,%xmm4",
        ALL,
    ),
    (
        "sse_cmpps",
        "cmpps $0,%xmm1,%xmm0; cmpltps %xmm2,%xmm3; cmplepd %xmm4,%xmm5; cmpunordps %xmm6,%xmm7; cmpneqss %xmm8,%xmm9; \
      cmpnltsd %xmm10,%xmm11; cmpnlepd %xmm12,%xmm13; cmpordps %xmm14,%xmm15",
        ALL,
    ),
    (
        "sse_special_values",
        "movdqu 1f(%rip),%xmm0; movdqu 2f(%rip),%xmm1; movaps %xmm0,%xmm2; addps %xmm1,%xmm2; movaps %xmm0,%xmm3; mulps %xmm1,%xmm3; \
      movaps %xmm0,%xmm4; minps %xmm1,%xmm4; movaps %xmm0,%xmm5; maxps %xmm1,%xmm5; movaps %xmm0,%xmm6; divps %xmm1,%xmm6; \
      movdqu 3f(%rip),%xmm7; movdqu 4f(%rip),%xmm8; movapd %xmm7,%xmm9; subpd %xmm8,%xmm9; movapd %xmm7,%xmm10; sqrtpd %xmm8,%xmm10; \
      cvttpd2dq %xmm7,%xmm11; cvtpd2ps %xmm7,%xmm12; cvtps2pd %xmm0,%xmm13; cvttsd2si %xmm8,%rax; cvtsd2si %xmm7,%ecx; jmp 5f; \
      .p2align 4; 1: .long 0x7f800000, 0xff800000, 0x00000001, 0x7fa00000; 2: .long 0x7f800000, 0x00000000, 0x80000000, 0x7fc00001; \
      3: .quad 0x7ff4000000000001, 0xc1e0000000000000; 4: .quad 0xbff0000000000000, 0x7ff0000000000000; 5:",
        ALL,
    ),
    (
        "xlat_enter",
        "mov %rdi,%rbx; movzbl (%rsi),%eax; xlatb; mov %eax,%r8d; mov $0x80,%eax; xlatb; \
      mov %rsp,%rbp; enter $0x28,$0; mov %rsp,%r9; mov %rbp,%r10; leave; \
      enter $0x10,$3; mov %rsp,%r11; mov %rbp,%r12; leave",
        ALL,
    ),
    (
        "sse_mxcsr",
        "stmxcsr (%rdi); mov (%rdi),%eax; ldmxcsr (%rdi)",
        ALL,
    ),
];

fn modes() -> Vec<(&'static str, Mode, Config)> {
    vec![
        ("interp", Mode::Interp, Config::default()),
        ("jit", Mode::Jit, Config::default()),
        (
            "jit-exact-de",
            Mode::Jit,
            Config {
                exact_de: true,
                ..Config::default()
            },
        ),
        (
            "jit-tso-rcpc",
            Mode::Jit,
            Config {
                tso: Tso::Rcpc,
                ..Config::default()
            },
        ),
        (
            "jit-tso-acqrel",
            Mode::Jit,
            Config {
                tso: Tso::AcqRel,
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
    ]
}

#[test]
fn snippets_match_rosetta() {
    let _g = testkit::lock();
    let Some(mut oracle) = GoldenOracle::start("conformance") else {
        eprintln!(
            "SKIP: x86 oracle not available (needs Rosetta and the x86_64-apple-darwin target)"
        );
        return;
    };
    let src: String = SNIPPETS
        .iter()
        .map(|(name, body, _)| format!(".globl _{name}\n_{name}:\n{}\n", body.replace("; ", "\n")))
        .chain(std::iter::once(".globl _zz_end\n_zz_end:\n".to_string()))
        .collect();
    let obj = testkit::assemble(&src).expect("assemble snippets");
    let mut failures = Vec::new();
    let mut runs = 0;
    for (name, _, mask) in SNIPPETS {
        let code = obj.func(name);
        for seed in 1..=6u64 {
            let mut rng = Rng(seed * 0x9e37_79b9 + code.len() as u64);
            let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
            let snap = testkit::random_snap(&mut rng, data.len() as u64);
            let case = Case {
                name,
                code,
                data: &data,
                snap,
                flag_mask: *mask,
            };
            let want = oracle.run(code, &data, &snap).unwrap_or_else(|sig| {
                panic!("{name} seed {seed}: faulted under Rosetta (signal {sig})")
            });
            for (mname, mode, cfg) in modes() {
                runs += 1;
                match testkit::run_emulated(&case, mode, cfg) {
                    Ok(got) => {
                        let d = testkit::diff(&want, &got, *mask);
                        if !d.is_empty() {
                            failures.push(format!("{name} seed {seed} [{mname}]:\n{d}"));
                        }
                    }
                    Err(f) => failures.push(format!("{name} seed {seed} [{mname}]: fault {f:?}")),
                }
            }
        }
    }
    eprintln!(
        "{} snippets, {runs} emulator runs, {} mismatches",
        SNIPPETS.len(),
        failures.len()
    );
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures.join("")
    );
}
