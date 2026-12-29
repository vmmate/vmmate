/* stdinwake.exe <expected bytes> [ticks]: a program reading its standard input (a host pipe) through
 * synchronous ReadFile, as a console tool or vmmate's helper does (patches-arm64/0023: such a read is
 * an idle wait for the wineserver's clock tick).
 *
 * Prints "ready", then reads until end of input (or a console's Ctrl+Z), upper-casing what it reads to stdout ("data: ...").
 * Around the first read, which the harness lets block for seconds (the clock parks meanwhile), it
 * compares the time the shared user data says (GetTickCount64, read from KUSER_SHARED_DATA) with the
 * performance counter (a host clock): if the wakeup from the read did not unpark the clock, the tick
 * count would lag by up to a second. With "ticks", every later read is checked the same way.
 * Exit 0 when the byte count matches and every check held; prints BAD lines otherwise. */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <ctype.h>

static LONGLONG qpc_ms(void)
{
    LARGE_INTEGER c, f;
    QueryPerformanceCounter(&c);
    QueryPerformanceFrequency(&f);
    return c.QuadPart * 1000 / f.QuadPart;
}

int main(int argc, char **argv)
{
    HANDLE in = GetStdHandle(STD_INPUT_HANDLE);
    long expected = argc > 1 ? atol(argv[1]) : -1;
    int every = argc > 2 && !strcmp(argv[2], "ticks");
    char buf[4096];
    DWORD got;
    long total = 0;
    int reads = 0, bad = 0;

    printf("ready\n");
    fflush(stdout);
    for (;;)
    {
        ULONGLONG t0 = GetTickCount64();
        LONGLONG q0 = qpc_ms();
        BOOL ok = ReadFile(in, buf, sizeof(buf), &got, NULL);
        ULONGLONG t1 = GetTickCount64();
        LONGLONG q1 = qpc_ms();
        if (!ok || !got) break;
        if (memchr(buf, 0x1a, got))  /* a console's end of input (Ctrl+Z, as vmmate's `run` types it) */
        {
            got = (DWORD)((char *)memchr(buf, 0x1a, got) - buf);
            if (got) { for (DWORD i = 0; i < got; i++) buf[i] = (char)toupper((unsigned char)buf[i]);
                       printf("data: %.*s\n", (int)got, buf); total += got; }
            break;
        }
        if (reads++ == 0 || every)
        {
            LONGLONG dt = (LONGLONG)(t1 - t0), dq = q1 - q0;
            /* the tick count moves in 15.6 ms steps; a parked clock that missed the wakeup lags by
             * up to its 1 s parked interval */
            if (dq - dt > 100 || dt - dq > 100)
            {
                printf("BAD read %d: tick count advanced %lld ms while %lld ms passed\n", reads, dt, dq);
                bad++;
            }
            else printf("read %d waited %lld ms, tick count %lld ms\n", reads, dq, dt);
        }
        for (DWORD i = 0; i < got; i++) buf[i] = (char)toupper((unsigned char)buf[i]);
        printf("data: %.*s\n", (int)got, buf);
        total += got;
    }
    printf("total %ld bytes in %d reads\n", total, reads);
    if (expected >= 0 && total != expected) { printf("BAD expected %ld bytes\n", expected); bad++; }
    fflush(stdout);
    return bad ? 1 : 0;
}
