/*
 * Engine probe `hostpipe` (patch 0086, host pipes). scripts/engine-probes.py
 * starts it with stdin a Unix pipe whose writer stays open (a Mac shell's or an agent's `... |`):
 *
 * 1. libuv's uv_read_stop (node's stdin.pause(), readline.close()): a thread waits in a zero-length
 *    ReadFile on stdin; the main thread calls CancelSynchronousIo on it until it returns. It must
 *    return promptly with ERROR_OPERATION_ABORTED (the wait used to be an uncancellable poll, and
 *    node spun at 100 % CPU forever).
 *    The same through a handle opened with THREAD_TERMINATE only (all CancelSynchronousIo asks for).
 * 2. CancelSynchronousIo with nothing pending: FALSE, ERROR_NOT_FOUND.
 * 3. After "ready", the probe's runner writes "ab\n": a new zero-length read returns, and a read
 *    gets the bytes (PeekNamedPipe first sees them).
 * 4. A Winsock socket handle is a socket, never a pipe end: PeekNamedPipe and
 *    NtQueryInformationFile(FilePipeLocalInformation) on it must not succeed.
 *
 *   hostpipe.exe        (prints one line per check, "hostpipe done" at the end; exit 0 = all passed)
 */
#include <winsock2.h>
#include <windows.h>
#include <winternl.h>
#include <stdio.h>

static int failures;

static void check(int ok, const char *what)
{
    printf("%s %s\n", ok ? "ok" : "FAIL", what);
    fflush(stdout);
    if (!ok) failures++;
}

static DWORD WINAPI zero_reader(void *arg)
{
    DWORD n = 0;
    char b;
    if (ReadFile(GetStdHandle(STD_INPUT_HANDLE), &b, 0, &n, NULL)) return 0;
    return GetLastError();
}

typedef NTSTATUS (WINAPI *query_fn)(HANDLE, IO_STATUS_BLOCK *, void *, ULONG, int);

int main(void)
{
    HANDLE in = GetStdHandle(STD_INPUT_HANDLE), t;
    DWORD t0, code = 0, avail = 0, n = 0;
    int tries = 0, returned;
    char buf[8] = {0};
    WSADATA wsa;
    SOCKET s;
    IO_STATUS_BLOCK io;
    ULONG local[10];
    query_fn query = (query_fn)GetProcAddress(GetModuleHandleA("ntdll.dll"), "NtQueryInformationFile");

    printf("stdin type %lu\n", GetFileType(in));

    /* 1: a zero-length read is cancelled while the writer stays open */
    t = CreateThread(NULL, 0, zero_reader, NULL, 0, NULL);
    Sleep(300);
    returned = WaitForSingleObject(t, 0) == WAIT_OBJECT_0;
    check(!returned, "zero-length read waits while the pipe is empty");
    t0 = GetTickCount();
    while (WaitForSingleObject(t, 0) == WAIT_TIMEOUT && GetTickCount() - t0 < 10000)
    {
        CancelSynchronousIo(t);
        tries++;
        Sleep(1);
    }
    returned = WaitForSingleObject(t, 0) == WAIT_OBJECT_0;
    GetExitCodeThread(t, &code);
    printf("cancel: %s after %lu ms, %d calls, error %lu\n", returned ? "returned" : "HUNG",
           GetTickCount() - t0, tries, code);
    check(returned && GetTickCount() - t0 < 5000, "CancelSynchronousIo ends the zero-length read");
    check(code == ERROR_OPERATION_ABORTED, "the cancelled read fails with ERROR_OPERATION_ABORTED");
    if (!returned)
    {
        printf("hostpipe done (reader hung)\n");
        fflush(stdout);
        ExitProcess(2);
    }
    CloseHandle(t);

    /* 1b: through a handle that has THREAD_TERMINATE only (all CancelSynchronousIo needs) */
    t = CreateThread(NULL, 0, zero_reader, NULL, 0, NULL);
    Sleep(200);
    {
        HANDLE term = OpenThread(THREAD_TERMINATE, FALSE, GetThreadId(t));
        t0 = GetTickCount();
        while (term && WaitForSingleObject(t, 0) == WAIT_TIMEOUT && GetTickCount() - t0 < 5000)
        {
            CancelSynchronousIo(term);
            Sleep(1);
        }
        if (term) CloseHandle(term);
    }
    returned = WaitForSingleObject(t, 0) == WAIT_OBJECT_0;
    GetExitCodeThread(t, &code);
    check(returned && code == ERROR_OPERATION_ABORTED, "CancelSynchronousIo through a THREAD_TERMINATE-only handle");
    if (!returned)
    {
        printf("hostpipe done (reader hung)\n");
        fflush(stdout);
        ExitProcess(2);
    }
    CloseHandle(t);

    /* 2: nothing pending */
    t = CreateThread(NULL, 0, (LPTHREAD_START_ROUTINE)Sleep, (void *)2000, 0, NULL);
    Sleep(100);
    SetLastError(0);
    check(!CancelSynchronousIo(t) && GetLastError() == ERROR_NOT_FOUND,
          "CancelSynchronousIo with nothing pending: ERROR_NOT_FOUND");
    CloseHandle(t);

    /* 3: data ends a zero-length read */
    t = CreateThread(NULL, 0, zero_reader, NULL, 0, NULL);
    Sleep(200);
    printf("ready\n");
    fflush(stdout);
    returned = WaitForSingleObject(t, 10000) == WAIT_OBJECT_0;
    GetExitCodeThread(t, &code);
    check(returned && code == 0, "zero-length read returns once data arrives");
    CloseHandle(t);
    check(PeekNamedPipe(in, NULL, 0, NULL, &avail, NULL) && avail == 3, "PeekNamedPipe sees the 3 bytes");
    check(ReadFile(in, buf, sizeof(buf), &n, NULL) && n == 3 && !memcmp(buf, "ab\n", 3), "ReadFile gets them");

    /* 4: a Winsock socket is not a pipe end */
    WSAStartup(MAKEWORD(2, 2), &wsa);
    s = socket(AF_INET, SOCK_STREAM, 0);
    check(s != INVALID_SOCKET, "socket");
    check(!PeekNamedPipe((HANDLE)s, NULL, 0, NULL, &avail, NULL), "PeekNamedPipe on a socket fails");
    check(query && query((HANDLE)s, &io, local, sizeof(local), 24 /* FilePipeLocalInformation */) != 0,
          "FilePipeLocalInformation on a socket fails");
    closesocket(s);

    printf("hostpipe done, %d failures\n", failures);
    fflush(stdout);
    return failures ? 1 : 0;
}
