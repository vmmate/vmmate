/* msgq attach guard (docs/designs/inproc-msgqueue-afd.md §5d, crates/vmmate-nt src/msgq/).
 *   msgqattach [n]   a receiver thread makes its queue (PeekMessage) and a message-only window, then the main thread
 *                    posts n messages to it (default 200), thread and window messages in turn, and a last one that
 *                    ends the receiver. Every message must arrive in order.
 * Prints PASSED or FAIL lines; exit 0 on PASSED. Run with VMMATE_NT_MSGQ_STATS=1, the process's exit line
 * ("msgq pid N: msgq.post <n> ...") says where the posts went: scripts/engine-probes.py msgqattach requires
 * msgq.post > 0 and no msgq.post_noarea on the engine's defaults, msgqshared msgq.post 0 on a server started with
 * VMMATE_NT_OFF=msgq (diff-fuzz's msgq arms on ref1 r47-r50 had every post on the server: msgq.post_noarea only). */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>

#define WM_PROBE (WM_APP + 1)
#define WM_STOP (WM_APP + 2)

static HANDLE ready;
static HWND win;
static unsigned int count, got, bad;

static DWORD WINAPI receiver(void *arg)
{
    MSG m;

    (void)arg;
    PeekMessageW(&m, NULL, 0, 0, PM_NOREMOVE);
    win = CreateWindowExW(0, L"STATIC", L"", 0, 0, 0, 1, 1, HWND_MESSAGE, NULL, NULL, NULL);
    SetEvent(ready);
    while (GetMessageW(&m, NULL, 0, 0) > 0)
    {
        if (m.message == WM_STOP) break;
        if (m.message != WM_PROBE) continue;
        if (m.wParam != got || m.hwnd != (got & 1 ? win : NULL))
        {
            if (bad++ < 5)
                printf("FAIL message %u: wparam %llu, %s window\n", got, (unsigned long long)m.wParam,
                       m.hwnd ? "a" : "no");
        }
        got++;
    }
    DestroyWindow(win);
    return 0;
}

int main(int argc, char **argv)
{
    DWORD tid;
    HANDLE th;
    unsigned int i, failed = 0;

    count = argc > 1 ? (unsigned int)strtoul(argv[1], NULL, 0) : 200;
    ready = CreateEventW(NULL, TRUE, FALSE, NULL);
    th = CreateThread(NULL, 0, receiver, NULL, 0, &tid);
    if (!th || WaitForSingleObject(ready, 10000) != WAIT_OBJECT_0 || !win)
    {
        printf("FAIL receiver did not start (window %p)\n", (void *)win);
        return 1;
    }
    for (i = 0; i < count; i++)
    {
        BOOL ok = i & 1 ? PostMessageW(win, WM_PROBE, i, 0) : PostThreadMessageW(tid, WM_PROBE, i, 0);
        if (!ok && failed++ < 5) printf("FAIL post %u: error %lu\n", i, GetLastError());
    }
    if (!PostThreadMessageW(tid, WM_STOP, 0, 0)) printf("FAIL stop post: error %lu\n", GetLastError());
    if (WaitForSingleObject(th, 30000) != WAIT_OBJECT_0)
    {
        printf("FAIL receiver did not end (%u of %u)\n", got, count);
        return 1;
    }
    if (got != count) printf("FAIL received %u of %u\n", got, count);
    if (failed || bad || got != count) return 1;
    printf("PASSED %u posts\n", count);
    return 0;
}
