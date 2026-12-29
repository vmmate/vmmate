/* dllhost.c: loads corpusdll through its import library, so the exe gets import thunks
 * for the DLL's exports as well as the CRT's. */
#include <stdio.h>
#include "common.h"

typedef int (*corpus_cb)(int);
__declspec(dllimport) corpus_cb corpus_get_callback(unsigned i);
__declspec(dllimport) int corpus_add(int a, int b);
__declspec(dllimport) int corpus_tail(int v);
__declspec(dllimport) int corpus_switch(int code);
__declspec(dllimport) int corpus_checked(int v);
__declspec(dllimport) int __stdcall corpus_stdcall(int a, int b, int c);
__declspec(dllimport) int corpus_format(char *out, int n, int v);
__declspec(dllimport) extern volatile long corpus_dll_counter;
extern unsigned long fwd_GetCurrentProcessId(void);

int main(int argc, char **argv)
{
    (void)argv;
    uint32_t h = 0;
    for (unsigned i = 0; i < 5; i++) {
        corpus_cb cb = corpus_get_callback(i);
        if (cb)
            h = mix32(h, (uint32_t)cb(argc + (int)i));
    }
    h = mix32(h, (uint32_t)corpus_add(2, 3));
    h = mix32(h, (uint32_t)corpus_tail(argc));
    for (int i = -1; i < 16; i++)
        h = mix32(h, (uint32_t)corpus_switch(i));
    h = mix32(h, (uint32_t)corpus_checked(argc));
    h = mix32(h, (uint32_t)corpus_stdcall(1, 2, 3));
    char buf[64];
    h = mix32(h, (uint32_t)corpus_format(buf, sizeof buf, argc));
    h = mix32(h, (uint32_t)corpus_dll_counter > 0);
    h = mix32(h, fwd_GetCurrentProcessId() != 0);
    printf("dllhost %08x\n", h);
    return 0;
}
