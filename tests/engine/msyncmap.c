/* msync shm page probe (engine patch 0069): the wineserver keeps its msync objects in pages of 1024
 * records; a page it cannot map (KERN_NO_SPACE under heavy load, or VMMATE_MSYNC_FAIL_MAP=N injected
 * for this probe) used to crash the server. Now the one object fails (ERROR_NOT_ENOUGH_MEMORY) and the
 * server goes on.
 * The engine probe also runs it with VMMATE_MSYNC_POISON_STACK=1 (hangs lane): get_shm used to pass an
 * uninitialised hint to mach_vm_map(VM_FLAGS_ANYWHERE), which searches upward from it and never wraps, so stack
 * garbage above the last free hole failed every object from the next page on (a fresh unfixed ref1 server: 877 of
 * 40,000 created). With the stack poisoned an unfixed server fails at once (page 0, the server stops); now every
 * object must be created.
 *
 *   msyncmap.exe [count]   creates count named events (server objects) at once, then checks the server
 *                          still serves: prints "msyncmap created N failed F alive A"; exit 0 when alive
 */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>

int main(int argc, char **argv)
{
    int n = argc > 1 ? atoi(argv[1]) : 40000, i, failed = 0, created = 0, alive = 1;
    HANDLE *hs = calloc(n, sizeof(*hs)), a, b, w[2];
    char name[64];
    DWORD pid = GetCurrentProcessId();
    for (i = 0; i < n; i++)
    {
        snprintf(name, sizeof(name), "vmm-msyncmap-%lu-%d", pid, i);
        hs[i] = CreateEventA(NULL, i & 1, FALSE, name);
        if (hs[i]) created++;
        else
        {
            if (GetLastError() != ERROR_NOT_ENOUGH_MEMORY && GetLastError() != ERROR_OUTOFMEMORY && failed < 3)
                fprintf(stderr, "event %d: error %lu\n", i, GetLastError());
            failed++;
        }
    }
    /* the server still serves: signal and wait on objects in the pages that exist */
    for (i = 0; i < n; i += 997)
        if (hs[i] && (!SetEvent(hs[i]) || WaitForSingleObject(hs[i], 1000) != WAIT_OBJECT_0)) alive = 0;
    for (i = 0; i < n; i++) if (hs[i]) CloseHandle(hs[i]);
    a = CreateEventA(NULL, FALSE, FALSE, "vmm-msyncmap-after-a");
    b = CreateEventA(NULL, FALSE, TRUE, "vmm-msyncmap-after-b");
    w[0] = a;
    w[1] = b;
    if (!a || !b || WaitForMultipleObjects(2, w, FALSE, 1000) != WAIT_OBJECT_0 + 1) alive = 0;
    printf("msyncmap created %d failed %d alive %d\n", created, failed, alive);
    return alive ? 0 : 1;
}
