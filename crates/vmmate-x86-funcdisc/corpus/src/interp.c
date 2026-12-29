/* interp.c: a tiny bytecode VM with two dispatchers: a dense switch (jump table) and
 * computed goto (labels-as-values, indirect jumps through a local label table).
 * Also: static handler table, hot/cold split error paths, noreturn trap. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "common.h"

enum op {
    OP_HALT, OP_PUSH, OP_POP, OP_DUP, OP_SWAP, OP_ADD, OP_SUB, OP_MUL, OP_DIV, OP_MOD,
    OP_AND, OP_OR, OP_XOR, OP_SHL, OP_SHR, OP_NEG, OP_JMP, OP_JZ, OP_JNZ, OP_CALL,
    OP_RET, OP_LOAD, OP_STORE, OP_INC, OP_DEC, OP_PRINT, OP_NOP, OP_COUNT
};

#define STACK_MAX 256
#define MEM_MAX 64

struct vm {
    int32_t stack[STACK_MAX];
    int32_t mem[MEM_MAX];
    int32_t rstack[64];
    int sp, rsp;
    uint32_t out;
};

NORETURN COLD static void vm_trap(const char *msg, int pc)
{
    fprintf(stderr, "vm trap: %s at %d\n", msg, pc);
    exit(3);
}

COLD static int32_t vm_div_by_zero(struct vm *m, int pc)
{
    m->out = mix32(m->out, 0xdead0000u | (uint32_t)pc);
    return 0;
}

NOINLINE int32_t run_switch(struct vm *m, const int32_t *code, int len)
{
    int pc = 0;
    int32_t a, b;
    for (;;) {
        if (UNLIKELY(pc < 0 || pc >= len))
            vm_trap("pc out of range", pc);
        int32_t op = code[pc++];
        switch (op) {
        case OP_HALT: return m->sp ? m->stack[m->sp - 1] : 0;
        case OP_PUSH: m->stack[m->sp++] = code[pc++]; break;
        case OP_POP: m->sp--; break;
        case OP_DUP: m->stack[m->sp] = m->stack[m->sp - 1]; m->sp++; break;
        case OP_SWAP: a = m->stack[m->sp - 1]; m->stack[m->sp - 1] = m->stack[m->sp - 2]; m->stack[m->sp - 2] = a; break;
        case OP_ADD: b = m->stack[--m->sp]; m->stack[m->sp - 1] += b; break;
        case OP_SUB: b = m->stack[--m->sp]; m->stack[m->sp - 1] -= b; break;
        case OP_MUL: b = m->stack[--m->sp]; m->stack[m->sp - 1] *= b; break;
        case OP_DIV:
            b = m->stack[--m->sp];
            m->stack[m->sp - 1] = b ? m->stack[m->sp - 1] / b : vm_div_by_zero(m, pc);
            break;
        case OP_MOD:
            b = m->stack[--m->sp];
            m->stack[m->sp - 1] = b ? m->stack[m->sp - 1] % b : vm_div_by_zero(m, pc);
            break;
        case OP_AND: b = m->stack[--m->sp]; m->stack[m->sp - 1] &= b; break;
        case OP_OR: b = m->stack[--m->sp]; m->stack[m->sp - 1] |= b; break;
        case OP_XOR: b = m->stack[--m->sp]; m->stack[m->sp - 1] ^= b; break;
        case OP_SHL: b = m->stack[--m->sp]; m->stack[m->sp - 1] <<= (b & 31); break;
        case OP_SHR: b = m->stack[--m->sp]; m->stack[m->sp - 1] = (int32_t)((uint32_t)m->stack[m->sp - 1] >> (b & 31)); break;
        case OP_NEG: m->stack[m->sp - 1] = -m->stack[m->sp - 1]; break;
        case OP_JMP: pc = code[pc]; break;
        case OP_JZ: a = m->stack[--m->sp]; pc = a == 0 ? code[pc] : pc + 1; break;
        case OP_JNZ: a = m->stack[--m->sp]; pc = a != 0 ? code[pc] : pc + 1; break;
        case OP_CALL: m->rstack[m->rsp++] = pc + 1; pc = code[pc]; break;
        case OP_RET: pc = m->rstack[--m->rsp]; break;
        case OP_LOAD: m->stack[m->sp++] = m->mem[code[pc++] & (MEM_MAX - 1)]; break;
        case OP_STORE: m->mem[code[pc++] & (MEM_MAX - 1)] = m->stack[--m->sp]; break;
        case OP_INC: m->stack[m->sp - 1]++; break;
        case OP_DEC: m->stack[m->sp - 1]--; break;
        case OP_PRINT: m->out = mix32(m->out, (uint32_t)m->stack[--m->sp]); break;
        case OP_NOP: break;
        default: vm_trap("bad opcode", pc - 1);
        }
        if (UNLIKELY(m->sp < 0 || m->sp >= STACK_MAX))
            vm_trap("stack overflow", pc);
    }
}

NOINLINE int32_t run_goto(struct vm *m, const int32_t *code, int len)
{
    static void *const labels[OP_COUNT] = {
        &&l_halt, &&l_push, &&l_pop, &&l_dup, &&l_swap, &&l_add, &&l_sub, &&l_mul, &&l_div, &&l_mod,
        &&l_and, &&l_or, &&l_xor, &&l_shl, &&l_shr, &&l_neg, &&l_jmp, &&l_jz, &&l_jnz, &&l_call,
        &&l_ret, &&l_load, &&l_store, &&l_inc, &&l_dec, &&l_print, &&l_nop
    };
    int pc = 0;
    int32_t a, b;
#define NEXT do { \
        if (UNLIKELY(pc < 0 || pc >= len)) vm_trap("pc out of range", pc); \
        uint32_t o_ = (uint32_t)code[pc++]; \
        if (UNLIKELY(o_ >= OP_COUNT)) vm_trap("bad opcode", pc - 1); \
        goto *labels[o_]; \
    } while (0)
    NEXT;
l_halt: return m->sp ? m->stack[m->sp - 1] : 0;
l_push: m->stack[m->sp++] = code[pc++]; NEXT;
l_pop: m->sp--; NEXT;
l_dup: m->stack[m->sp] = m->stack[m->sp - 1]; m->sp++; NEXT;
l_swap: a = m->stack[m->sp - 1]; m->stack[m->sp - 1] = m->stack[m->sp - 2]; m->stack[m->sp - 2] = a; NEXT;
l_add: b = m->stack[--m->sp]; m->stack[m->sp - 1] += b; NEXT;
l_sub: b = m->stack[--m->sp]; m->stack[m->sp - 1] -= b; NEXT;
l_mul: b = m->stack[--m->sp]; m->stack[m->sp - 1] *= b; NEXT;
l_div: b = m->stack[--m->sp]; m->stack[m->sp - 1] = b ? m->stack[m->sp - 1] / b : vm_div_by_zero(m, pc); NEXT;
l_mod: b = m->stack[--m->sp]; m->stack[m->sp - 1] = b ? m->stack[m->sp - 1] % b : vm_div_by_zero(m, pc); NEXT;
l_and: b = m->stack[--m->sp]; m->stack[m->sp - 1] &= b; NEXT;
l_or: b = m->stack[--m->sp]; m->stack[m->sp - 1] |= b; NEXT;
l_xor: b = m->stack[--m->sp]; m->stack[m->sp - 1] ^= b; NEXT;
l_shl: b = m->stack[--m->sp]; m->stack[m->sp - 1] <<= (b & 31); NEXT;
l_shr: b = m->stack[--m->sp]; m->stack[m->sp - 1] = (int32_t)((uint32_t)m->stack[m->sp - 1] >> (b & 31)); NEXT;
l_neg: m->stack[m->sp - 1] = -m->stack[m->sp - 1]; NEXT;
l_jmp: pc = code[pc]; NEXT;
l_jz: a = m->stack[--m->sp]; pc = a == 0 ? code[pc] : pc + 1; NEXT;
l_jnz: a = m->stack[--m->sp]; pc = a != 0 ? code[pc] : pc + 1; NEXT;
l_call: m->rstack[m->rsp++] = pc + 1; pc = code[pc]; NEXT;
l_ret: pc = m->rstack[--m->rsp]; NEXT;
l_load: m->stack[m->sp++] = m->mem[code[pc++] & (MEM_MAX - 1)]; NEXT;
l_store: m->mem[code[pc++] & (MEM_MAX - 1)] = m->stack[--m->sp]; NEXT;
l_inc: m->stack[m->sp - 1]++; NEXT;
l_dec: m->stack[m->sp - 1]--; NEXT;
l_print: m->out = mix32(m->out, (uint32_t)m->stack[--m->sp]); NEXT;
l_nop: NEXT;
#undef NEXT
}

/* Handler table of static functions (reachable only through data). */
typedef int32_t (*runner_fn)(struct vm *, const int32_t *, int);
static int32_t run_both(struct vm *m, const int32_t *c, int n)
{
    struct vm m2;
    memset(&m2, 0, sizeof m2);
    int32_t a = run_switch(m, c, n);
    int32_t b = run_goto(&m2, c, n);
    m->out ^= m2.out;
    return a ^ b;
}
static int32_t run_twice(struct vm *m, const int32_t *c, int n)
{
    int32_t a = run_switch(m, c, n);
    m->sp = 0;
    return a + run_switch(m, c, n);
}
runner_fn g_runners[] = { run_switch, run_goto, run_both, run_twice };

/* Assembler: a sparse-ish switch over mnemonic hashes. */
NOINLINE static int mnemonic(const char *s)
{
    uint32_t h = 0;
    while (*s)
        h = h * 31u + (unsigned char)*s++;
    switch (h) {
    case 3198325u: return OP_HALT; /* "halt" */
    case 3452698u: return OP_PUSH; /* "push" */
    case 99464u: return OP_DUP;    /* "dup" */
    case 96417u: return OP_ADD;    /* "add" */
    case 114240u: return OP_SUB;   /* "sub" */
    case 108484u: return OP_MUL;   /* "mul" */
    case 104430u: return OP_INC;   /* "inc" */
    case 99330u: return OP_DEC;    /* "dec" */
    case 105858u: return OP_JMP;   /* "jmp" */
    case 106085u: return OP_JNZ;   /* "jnz" */
    default: return -1;
    }
}

static int32_t g_prog[128];

NOINLINE static int build_program(int n)
{
    int k = 0;
    /* mem[0] = n; acc = 0; loop: acc += mem[0]*3; mem[0]--; while mem[0] */
    g_prog[k++] = OP_PUSH; g_prog[k++] = n;
    g_prog[k++] = OP_STORE; g_prog[k++] = 0;
    g_prog[k++] = OP_PUSH; g_prog[k++] = 0;
    g_prog[k++] = OP_STORE; g_prog[k++] = 1;
    int loop = k;
    g_prog[k++] = OP_LOAD; g_prog[k++] = 0;
    g_prog[k++] = OP_PUSH; g_prog[k++] = 3;
    g_prog[k++] = OP_MUL;
    g_prog[k++] = OP_LOAD; g_prog[k++] = 1;
    g_prog[k++] = OP_ADD;
    g_prog[k++] = OP_DUP;
    g_prog[k++] = OP_PRINT;
    g_prog[k++] = OP_STORE; g_prog[k++] = 1;
    g_prog[k++] = OP_LOAD; g_prog[k++] = 0;
    g_prog[k++] = OP_DEC;
    g_prog[k++] = OP_DUP;
    g_prog[k++] = OP_STORE; g_prog[k++] = 0;
    g_prog[k++] = OP_JNZ; g_prog[k++] = loop;
    g_prog[k++] = OP_LOAD; g_prog[k++] = 1;
    g_prog[k++] = OP_PUSH; g_prog[k++] = 7;
    g_prog[k++] = OP_MOD;
    g_prog[k++] = OP_HALT;
    return k;
}

int main(int argc, char **argv)
{
    (void)argv;
    int len = build_program(10 + argc);
    uint32_t h = 0;
    for (unsigned i = 0; i < sizeof g_runners / sizeof g_runners[0]; i++) {
        struct vm m;
        memset(&m, 0, sizeof m);
        int32_t r = g_runners[i](&m, g_prog, len);
        h = mix32(h, (uint32_t)r);
        h = mix32(h, m.out);
    }
    static const char *const names[] = { "halt", "push", "dup", "add", "sub", "mul", "inc", "dec", "jmp", "jnz", "nope" };
    for (unsigned i = 0; i < sizeof names / sizeof names[0]; i++)
        h = mix32(h, (uint32_t)mnemonic(names[i]));
    printf("interp %08x\n", h);
    return 0;
}
