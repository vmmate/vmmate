/* Shared helpers for the funcdisc ground-truth corpus. Deterministic, no IO besides stdout. */
#ifndef CORPUS_COMMON_H
#define CORPUS_COMMON_H
#include <stdint.h>

#define NOINLINE __attribute__((noinline))
#define NORETURN __attribute__((noreturn))
#define COLD __attribute__((cold, noinline))
#define USED __attribute__((used))
#define UNLIKELY(x) __builtin_expect(!!(x), 0)

#if defined(__i386__)
#define CC_STDCALL __attribute__((stdcall))
#define CC_FASTCALL __attribute__((fastcall))
#else
#define CC_STDCALL
#define CC_FASTCALL
#endif

static inline uint32_t mix32(uint32_t h, uint32_t v)
{
    h ^= v + 0x9e3779b9u + (h << 6) + (h >> 2);
    return h;
}

#endif
