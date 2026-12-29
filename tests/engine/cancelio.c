/*
 * Engine probe `cancelio` (patch 0092). Two answers of ntdll's file layer that Windows gives
 * and Wine on macOS did not:
 *
 *   cancel  NtCancelIoFile (CancelIo) runs no user APC: the cancelled request's completion APC stays queued
 *           until the thread waits alertably, the cancel returns STATUS_SUCCESS and the request's IOSB
 *           already says STATUS_CANCELLED (ntdll:pipe 618/625; CancelIo through another handle with a
 *           completion routine, the Win32 view of 1339-1370). Wine waited for the
 *           cancellation alertably, so the APC ran inside the cancel, which returned STATUS_USER_APC.
 *           NtCancelIoFileEx never waited; its cases are guards.
 *   path    a path through a file ("<file>\x", "<file>\x\y") is STATUS_OBJECT_PATH_NOT_FOUND, for an open,
 *           an attribute query and a create, in any spelling of the file's name (ntdll:file 424/427,
 *           ntdll:path 736). On a case-insensitive volume Wine answered STATUS_OBJECT_NAME_NOT_FOUND.
 *           Guards: a missing name in a real directory stays NAME_NOT_FOUND, a missing directory on the
 *           way stays PATH_NOT_FOUND.
 *
 *   order   (guard) an alertable wait on a signaled object with a user APC queued returns WAIT_IO_COMPLETION, as
 *           on Windows: the order that made Wine's alertable cancel wait wrong.
 *
 *   cancelio.exe     every case; one line per failed check, then "cancelio ok" (exit 0) or "cancelio FAIL n" (exit 1)
 *
 * Build: <mingw>-clang -O1 cancelio.c -lntdll
 */
#include <windows.h>
#include <winternl.h>
#include <stdio.h>

#ifndef STATUS_SUCCESS
#define STATUS_SUCCESS ((NTSTATUS)0)
#endif
#ifndef STATUS_PENDING
#define STATUS_PENDING ((NTSTATUS)0x00000103)
#endif
#define ST_CANCELLED ((NTSTATUS)0xC0000120)
#define ST_NAME_NOT_FOUND ((NTSTATUS)0xC0000034)
#define ST_PATH_NOT_FOUND ((NTSTATUS)0xC000003A)
#define FSCTL_PIPE_LISTEN_ CTL_CODE(FILE_DEVICE_NAMED_PIPE, 2, METHOD_BUFFERED, FILE_ANY_ACCESS)

NTSTATUS WINAPI NtCancelIoFile(HANDLE, IO_STATUS_BLOCK *);
NTSTATUS WINAPI NtCancelIoFileEx(HANDLE, IO_STATUS_BLOCK *, IO_STATUS_BLOCK *);
NTSTATUS WINAPI NtFsControlFile(HANDLE, HANDLE, PIO_APC_ROUTINE, void *, IO_STATUS_BLOCK *, ULONG, void *,
                                ULONG, void *, ULONG);
NTSTATUS WINAPI NtReadFile(HANDLE, HANDLE, PIO_APC_ROUTINE, void *, IO_STATUS_BLOCK *, void *, ULONG,
                           LARGE_INTEGER *, ULONG *);
NTSTATUS WINAPI NtQueryAttributesFile(const OBJECT_ATTRIBUTES *, FILE_BASIC_INFORMATION *);

static int failures;
static LONG apcs;

#define CHECK(cond, ...) do { if (!(cond)) { failures++; printf("FAIL %d: ", __LINE__); printf(__VA_ARGS__); \
                                              printf("\n"); } } while (0)

static void WINAPI apc(void *ctx, IO_STATUS_BLOCK *io, ULONG reserved)
{
    InterlockedIncrement(&apcs);
}

static HANDLE make_pipe(const WCHAR *name)
{
    return CreateNamedPipeW(name, PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED, PIPE_TYPE_BYTE | PIPE_WAIT, 1,
                            4096, 4096, 0, NULL);
}

/* a pending listen with a completion APC, cancelled by NtCancelIoFile (ex = 0), NtCancelIoFileEx on the
 * request (1) or NtCancelIoFileEx on everything of the handle (2) */
static void cancel_listen(int ex, int round)
{
    WCHAR name[64];
    IO_STATUS_BLOCK io, cio;
    NTSTATUS res, st;
    HANDLE pipe, ev = CreateEventW(NULL, TRUE, FALSE, NULL);

    swprintf(name, 64, L"\\\\.\\pipe\\vmm-cancelio-%lu-%d", GetCurrentProcessId(), round);
    pipe = make_pipe(name);
    CHECK(pipe != INVALID_HANDLE_VALUE, "pipe %lu", GetLastError());
    apcs = 0;
    memset(&io, 0x55, sizeof(io));
    res = NtFsControlFile(pipe, ev, apc, NULL, &io, FSCTL_PIPE_LISTEN_, NULL, 0, NULL, 0);
    CHECK(res == STATUS_PENDING, "listen %lx", res);
    if (ex == 0) res = NtCancelIoFile(pipe, &cio);
    else res = NtCancelIoFileEx(pipe, ex == 1 ? &io : NULL, &cio);
    st = io.Status;
    CHECK(res == STATUS_SUCCESS, "cancel %d returned %lx", ex, res);
    CHECK(cio.Status == STATUS_SUCCESS, "cancel %d iosb %lx", ex, cio.Status);
    CHECK(st == ST_CANCELLED, "cancel %d: request iosb %lx after the cancel", ex, st);
    CHECK(WaitForSingleObject(ev, 0) == WAIT_OBJECT_0, "cancel %d: event not set", ex);
    CHECK(apcs == 0, "cancel %d: the completion APC ran inside the cancel", ex);
    SleepEx(0, TRUE);
    CHECK(apcs == 1, "cancel %d: %ld APCs after an alertable wait", ex, apcs);
    CloseHandle(pipe);
    CloseHandle(ev);
}

static DWORD read_err, read_calls;

static void WINAPI read_done(DWORD err, DWORD bytes, OVERLAPPED *ov)
{
    read_err = err;
    read_calls++;
}

/* Win32 view: ReadFileEx with a completion routine, issued on a second handle to the pipe's
 * client end and cancelled with CancelIo on the first. CancelIo must succeed, and the routine must
 * run only once the thread waits alertably, with ERROR_OPERATION_ABORTED. */
static void cancel_read_ex(int round)
{
    WCHAR name[64];
    OVERLAPPED ov;
    char buf[4];
    BOOL ok_;
    DWORD w;
    HANDLE srv, cli, other;

    swprintf(name, 64, L"\\\\.\\pipe\\vmm-cancelio-r%lu-%d", GetCurrentProcessId(), round);
    srv = make_pipe(name);
    cli = CreateFileW(name, GENERIC_READ | GENERIC_WRITE, 0, NULL, OPEN_EXISTING, FILE_FLAG_OVERLAPPED, NULL);
    CHECK(cli != INVALID_HANDLE_VALUE, "client %lu", GetLastError());
    ok_ = DuplicateHandle(GetCurrentProcess(), cli, GetCurrentProcess(), &other, 0, FALSE, DUPLICATE_SAME_ACCESS);
    CHECK(ok_, "duplicate %lu", GetLastError());
    read_calls = 0;
    read_err = 0;
    memset(&ov, 0, sizeof(ov));
    ok_ = ReadFileEx(other, buf, sizeof(buf), &ov, read_done);
    CHECK(ok_, "ReadFileEx %lu", GetLastError());
    ok_ = CancelIo(cli);
    CHECK(ok_, "CancelIo on the first handle failed: %lu", GetLastError());
    CHECK(read_calls == 0, "the routine ran inside CancelIo");
    w = SleepEx(1000, TRUE);
    CHECK(w == WAIT_IO_COMPLETION, "alertable wait returned %lu", w);
    CHECK(read_calls == 1 && read_err == ERROR_OPERATION_ABORTED, "routine calls %lu, error %lu", read_calls,
          read_err);
    CloseHandle(other);
    CloseHandle(cli);
    CloseHandle(srv);
}

static LONG user_apcs;
static void WINAPI count_apc(ULONG_PTR p)
{
    user_apcs++;
}

/* Guard for the wait order 0092 relies on: an alertable wait on an object that is
 * already signaled, with a user APC queued, runs the APC and returns WAIT_IO_COMPLETION, the object
 * staying signaled (Windows; Wine's kernel32:file test_overlapped encodes it as todo_wine, msync and
 * K3's waits do it, Wine's server wait does not). */
static void apc_before_signaled_object(void)
{
    /* auto-reset: a wait that took the object would leave it unsignaled */
    HANDLE ev = CreateEventW(NULL, FALSE, FALSE, NULL);
    DWORD timeouts[] = { INFINITE, 2, 0 }, w;
    unsigned int i;

    for (i = 0; i < ARRAYSIZE(timeouts); i++)
    {
        user_apcs = 0;
        SetEvent(ev);
        QueueUserAPC(count_apc, GetCurrentThread(), 0);
        w = WaitForSingleObjectEx(ev, timeouts[i], TRUE);
        CHECK(w == WAIT_IO_COMPLETION && user_apcs == 1, "signaled event + APC, timeout %lu: wait %lu, %ld APCs",
              timeouts[i], w, user_apcs);
        CHECK(WaitForSingleObject(ev, 0) == WAIT_OBJECT_0, "the event did not stay signaled");
        SleepEx(0, TRUE);
    }
    /* not asserted: a wait-all on objects all signaled on entry. No test pins Windows' answer
     * (K3's waits run the APC first, msync alone takes the objects). */
    CloseHandle(ev);
}

static NTSTATUS nt_open(const WCHAR *dos, ULONG options, ULONG disposition, int query)
{
    UNICODE_STRING nt;
    OBJECT_ATTRIBUTES attr;
    IO_STATUS_BLOCK io;
    FILE_BASIC_INFORMATION info;
    HANDLE h;
    NTSTATUS st;

    if (!RtlDosPathNameToNtPathName_U(dos, &nt, NULL, NULL)) return -1;
    InitializeObjectAttributes(&attr, &nt, OBJ_CASE_INSENSITIVE, NULL, NULL);
    if (query) st = NtQueryAttributesFile(&attr, &info);
    else
    {
        st = NtCreateFile(&h, GENERIC_READ | SYNCHRONIZE, &attr, &io, NULL, FILE_ATTRIBUTE_NORMAL,
                          FILE_SHARE_READ | FILE_SHARE_WRITE, disposition, options | FILE_SYNCHRONOUS_IO_NONALERT,
                          NULL, 0);
        if (!st) NtClose(h);
    }
    RtlFreeUnicodeString(&nt);
    return st;
}

static void paths(void)
{
    WCHAR dir[MAX_PATH], p[MAX_PATH];
    static const struct { const WCHAR *rel; ULONG options; ULONG disp; int query; NTSTATUS want; } cases[] = {
        { L"file.txt\\x", FILE_NON_DIRECTORY_FILE, FILE_OPEN, 0, ST_PATH_NOT_FOUND },
        { L"file.txt\\x", FILE_DIRECTORY_FILE, FILE_OPEN, 0, ST_PATH_NOT_FOUND },
        { L"FILE.TXT\\x", 0, FILE_OPEN, 0, ST_PATH_NOT_FOUND },
        { L"File.Txt\\file.txt", 0, FILE_OPEN, 0, ST_PATH_NOT_FOUND },
        { L"file.txt\\x\\y", 0, FILE_OPEN, 0, ST_PATH_NOT_FOUND },
        { L"file.txt\\x", 0, FILE_OPEN, 1, ST_PATH_NOT_FOUND },
        { L"FILE.TXT\\x", 0, FILE_OPEN, 1, ST_PATH_NOT_FOUND },
        { L"file.txt\\x", FILE_NON_DIRECTORY_FILE, FILE_CREATE, 0, ST_PATH_NOT_FOUND },
        { L"file.txt\\x", FILE_NON_DIRECTORY_FILE, FILE_OPEN_IF, 0, ST_PATH_NOT_FOUND },
        { L"sub\\missing", 0, FILE_OPEN, 0, ST_NAME_NOT_FOUND },
        { L"SUB\\missing", 0, FILE_OPEN, 1, ST_NAME_NOT_FOUND },
        { L"nodir\\x", 0, FILE_OPEN, 0, ST_PATH_NOT_FOUND },
        { L"sub\\nodir\\x", 0, FILE_OPEN, 1, ST_PATH_NOT_FOUND },
        { L"file.txt", FILE_NON_DIRECTORY_FILE, FILE_OPEN, 0, 0 },
    };
    unsigned int i;
    HANDLE h;

    GetTempPathW(MAX_PATH, dir);
    swprintf(p, MAX_PATH, L"%svmm-cancelio-%lu", dir, GetCurrentProcessId());
    lstrcpyW(dir, p);
    CreateDirectoryW(dir, NULL);
    swprintf(p, MAX_PATH, L"%s\\sub", dir);
    CreateDirectoryW(p, NULL);
    swprintf(p, MAX_PATH, L"%s\\file.txt", dir);
    h = CreateFileW(p, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL);
    CHECK(h != INVALID_HANDLE_VALUE, "create %lu", GetLastError());
    CloseHandle(h);

    for (i = 0; i < ARRAYSIZE(cases); i++)
    {
        NTSTATUS st;
        swprintf(p, MAX_PATH, L"%s\\%s", dir, cases[i].rel);
        st = nt_open(p, cases[i].options, cases[i].disp, cases[i].query);
        CHECK(st == cases[i].want, "%ls (%s, disposition %lu): %lx, want %lx", cases[i].rel,
              cases[i].query ? "query" : "open", cases[i].disp, st, cases[i].want);
    }
    /* the Win32 errors programs see */
    swprintf(p, MAX_PATH, L"%s\\file.txt\\x", dir);
    CHECK(GetFileAttributesW(p) == INVALID_FILE_ATTRIBUTES && GetLastError() == ERROR_PATH_NOT_FOUND,
          "GetFileAttributes: %lu", GetLastError());
    h = CreateFileW(p, GENERIC_WRITE, 0, NULL, CREATE_NEW, 0, NULL);
    CHECK(h == INVALID_HANDLE_VALUE && GetLastError() == ERROR_PATH_NOT_FOUND, "CreateFile CREATE_NEW: %lu",
          GetLastError());
    if (h != INVALID_HANDLE_VALUE) CloseHandle(h);

    swprintf(p, MAX_PATH, L"%s\\file.txt", dir);
    DeleteFileW(p);
    swprintf(p, MAX_PATH, L"%s\\sub", dir);
    RemoveDirectoryW(p);
    RemoveDirectoryW(dir);
}

int main(void)
{
    int i;

    for (i = 0; i < 50; i++)
    {
        cancel_listen(i % 3, i);
        cancel_read_ex(i);
        if (failures > 20) break;
    }
    paths();
    apc_before_signaled_object();
    if (failures)
    {
        printf("cancelio FAIL %d\n", failures);
        return 1;
    }
    printf("cancelio ok\n");
    return 0;
}
