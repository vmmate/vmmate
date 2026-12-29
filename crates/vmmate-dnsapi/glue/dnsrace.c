// SPDX-License-Identifier: LGPL-2.1-or-later
/* Engine probe (SEH1): DnsQuery_A from 8 threads at once, as Chromium's network service does.
 * With Wine's own unix side (VMMATE_DNSAPI=0) inside an environment, libresolv double-frees its
 * global state and aborts; Wine raises the abort as EXCEPTION_WINE_ASSERTION on the thread's kernel
 * stack, logs "invalid frame" and "Exception frame is not in stack limits", and the process exits
 * with 0x80000101. With VMMATE_DNSAPI=1 (crates/vmmate-dnsapi) it prints its call count and exits 0.
 * Build: aarch64-w64-mingw32-clang -O1 -o dnsrace-a64.exe dnsrace.c -ldnsapi (and x86_64-w64-mingw32-clang
 * for dnsrace-x64.exe). Run: python3 -I dnsrace-ab.py. */
#include <windows.h>
#include <windns.h>
#include <stdio.h>
#include <stdlib.h>

static volatile LONG done_calls, start;
static int iters = 300;

static DWORD WINAPI worker(void *p)
{
    int i;
    while (!start) YieldProcessor();
    for (i = 0; i < iters; i++)
    {
        DNS_RECORDA *rec = NULL;
        DNS_STATUS st = DnsQuery_A(i & 1 ? "seh1-race-a.invalid" : "seh1-race-b.invalid", DNS_TYPE_A,
                                   DNS_QUERY_STANDARD, NULL, (DNS_RECORD **)&rec, NULL);
        if (!st && rec) DnsRecordListFree((DNS_RECORD *)rec, DnsFreeRecordList);
        InterlockedIncrement(&done_calls);
    }
    return 0;
}

int main(int argc, char **argv)
{
    HANDLE t[8];
    int i, n = 8;
    if (argc > 1) iters = atoi(argv[1]);
    for (i = 0; i < n; i++)
    {
        if (!(t[i] = CreateThread(NULL, 0, worker, NULL, 0, NULL)))
        {
            printf("dnsrace: CreateThread failed (%lu)\n", GetLastError());
            return 2;
        }
    }
    start = 1;
    WaitForMultipleObjects(n, t, TRUE, INFINITE);
    printf("dnsrace: %ld DnsQuery calls on %d threads, process alive\n", done_calls, n);
    return 0;
}
