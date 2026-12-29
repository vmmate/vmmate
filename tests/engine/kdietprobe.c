/* kernel-diet (docs/designs/k9-server-trips.md section 10): semantics the in-process paths must keep.
 * Run with VMMATE_NT_ON=cring,ovdone,locklease (thr_self is on by default) and with VMMATE_NT_OFF=thr_self: every line must say ok on both sides, and the
 * "us" lines show the gain. Build: x86_64-w64-mingw32-clang -O1 kdietprobe.c -o kdietprobe.exe
 * Usage: kdietprobe.exe [c:\dir] ; child mode: kdietprobe.exe --child-lock <file> <holdms> <off> <len>
 * Host-checked modes (a shell reads the wineserver's fds or takes Mac fcntl locks while they hold):
 *   --cycle <file> <n> <holdms>       lock+unlock bytes 0-9 on a kept handle (a lease), then n opens+closes of the file
 *   --shared-break <file> <holdms>    shared lock 0-9 on one handle (a lease), exclusive 200-209 on another (the break)
 *   --posix-del <file> <holdms>       lock+unlock on a kept handle, then a POSIX-semantics delete through another
 *   --hold-many <file> <n> <lock> <holdms>  with lock 1 an exclusive lock on bytes 0-9 (a lease), then n more handles kept
 *   --hold-posixdel <file> <holdms>   a handle with a POSIX-semantics delete set, kept open (the shell SIGKILLs these) */
#include <windows.h>
#include <stdio.h>
#include <string.h>
#include <stdlib.h>

static int fails;
#define CHECK(cond, ...)                                                                       \
    do {                                                                                       \
        if (!(cond)) {                                                                         \
            fails++;                                                                           \
            printf("FAIL line %d gle=%lu: ", __LINE__, GetLastError());                        \
            printf(__VA_ARGS__);                                                               \
            printf("\n");                                                                      \
        }                                                                                      \
    } while (0)

static double us_now(void) {
    static double f;
    LARGE_INTEGER c;
    if (f == 0) {
        LARGE_INTEGER q;
        QueryPerformanceFrequency(&q);
        f = 1e6 / (double)q.QuadPart;
    }
    QueryPerformanceCounter(&c);
    return (double)c.QuadPart * f;
}

static HANDLE open_rw(const char *p) {
    return CreateFileA(p, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL,
                       OPEN_ALWAYS, 0, NULL);
}

static BOOL try_lock(HANDLE h, DWORD off, DWORD len, BOOL excl) {
    OVERLAPPED ov;
    memset(&ov, 0, sizeof(ov));
    ov.Offset = off;
    return LockFileEx(h, LOCKFILE_FAIL_IMMEDIATELY | (excl ? LOCKFILE_EXCLUSIVE_LOCK : 0), 0, len, 0, &ov);
}

static int spawn_lock_child(const char *file, DWORD hold, DWORD off, DWORD len, HANDLE *proc) {
    char cmd[600], exe[MAX_PATH];
    STARTUPINFOA si;
    PROCESS_INFORMATION pi;
    memset(&si, 0, sizeof(si));
    si.cb = sizeof(si);
    GetModuleFileNameA(NULL, exe, sizeof(exe));
    snprintf(cmd, sizeof(cmd), "\"%s\" --child-lock \"%s\" %lu %lu %lu", exe, file, hold, off, len);
    if (!CreateProcessA(NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi)) return 0;
    CloseHandle(pi.hThread);
    *proc = pi.hProcess;
    return 1;
}

static void test_locks(const char *dir) {
    char path[MAX_PATH];
    snprintf(path, sizeof(path), "%s\\kdiet-lock.bin", dir);
    DeleteFileA(path);
    HANDLE a = open_rw(path), b = open_rw(path), d;
    CHECK(a != INVALID_HANDLE_VALUE && b != INVALID_HANDLE_VALUE, "open");

    /* one handle: the first lock may be leased, the next ones local */
    CHECK(try_lock(a, 100, 10, TRUE), "first exclusive");
    CHECK(!try_lock(a, 105, 1, TRUE), "exclusive over own exclusive fails");
    CHECK(GetLastError() == ERROR_LOCK_VIOLATION, "the error");
    CHECK(try_lock(a, 105, 1, FALSE), "shared over own exclusive passes (Wine's rule)");
    CHECK(UnlockFile(a, 105, 0, 1, 0), "unlock the shared");
    CHECK(!UnlockFile(a, 100, 0, 5, 0), "inexact unlock fails");
    CHECK(!UnlockFile(a, 5000, 0, 1, 0), "unlock of nothing fails");

    /* a second handle sees the first one's local lock (the break) */
    CHECK(!try_lock(b, 105, 1, FALSE), "other handle, shared over exclusive");
    CHECK(GetLastError() == ERROR_LOCK_VIOLATION, "the error");
    CHECK(try_lock(b, 200, 1, TRUE), "other handle, elsewhere");
    CHECK(UnlockFile(a, 100, 0, 10, 0), "unlock after the break");
    CHECK(try_lock(b, 105, 1, TRUE), "free now");
    CHECK(UnlockFile(b, 105, 0, 1, 0) && UnlockFile(b, 200, 0, 1, 0), "b's unlocks");

    /* a duplicated handle is the same file object: its unlock reaches the server, the lock is in the record */
    d = open_rw(path);
    HANDLE dup;
    CHECK(try_lock(d, 400, 1, TRUE), "lock before the duplicate");
    CHECK(DuplicateHandle(GetCurrentProcess(), d, GetCurrentProcess(), &dup, 0, FALSE, DUPLICATE_SAME_ACCESS), "dup");
    CHECK(UnlockFile(dup, 400, 0, 1, 0), "the duplicate unlocks it");
    CHECK(try_lock(b, 400, 1, TRUE) && UnlockFile(b, 400, 0, 1, 0), "really free");
    CloseHandle(dup);
    CloseHandle(d);

    /* more handles than the holder's cache: an evicted handle must still unlock (a different file per handle) */
    enum { MANY = 200 };
    static HANDLE many[MANY];
    for (int i = 0; i < MANY; i++) {
        char mp[MAX_PATH];
        snprintf(mp, sizeof(mp), "%s\\kdiet-many%d.bin", dir, i);
        many[i] = open_rw(mp);
        CHECK(try_lock(many[i], 7, 1, TRUE), "many lock %d", i);
    }
    for (int i = 0; i < MANY; i++) {
        char mp[MAX_PATH];
        snprintf(mp, sizeof(mp), "%s\\kdiet-many%d.bin", dir, i);
        CHECK(UnlockFile(many[i], 7, 0, 1, 0), "many unlock %d", i);
        CloseHandle(many[i]);
        DeleteFileA(mp);
    }

    /* closing a handle ends its local locks */
    d = open_rw(path);
    CHECK(try_lock(d, 300, 1, TRUE), "d's lock");
    CloseHandle(d);
    CHECK(try_lock(b, 300, 1, TRUE), "the close released d's lock");
    CHECK(UnlockFile(b, 300, 0, 1, 0), "unlock");
    CloseHandle(a);
    CloseHandle(b);

    /* a lock in another process and a child that dies with its lock */
    HANDLE child;
    snprintf(path, sizeof(path), "%s\\kdiet-lock2.bin", dir);
    DeleteFileA(path);
    a = open_rw(path);
    CHECK(try_lock(a, 10, 1, TRUE), "parent's local lock");
    CHECK(spawn_lock_child(path, 0, 10, 1, &child), "child");
    WaitForSingleObject(child, 10000);
    DWORD code = 0;
    GetExitCodeProcess(child, &code);
    CHECK(code == 2, "the child must not get the parent's lock: exit %lu", code);
    CloseHandle(child);
    CHECK(UnlockFile(a, 10, 0, 1, 0), "the parent's lock moved to the server and unlocks there");
    CHECK(spawn_lock_child(path, 800, 20, 1, &child), "child holding");
    Sleep(300);
    CHECK(!try_lock(a, 20, 1, TRUE), "the child's local lock is seen from here");
    WaitForSingleObject(child, 10000);
    CloseHandle(child);
    CHECK(try_lock(a, 20, 1, TRUE), "the child's exit released it");
    CloseHandle(a);

    /* a blocking lock wakes when the holder unlocks locally taken, broken lock */
    snprintf(path, sizeof(path), "%s\\kdiet-lock3.bin", dir);
    DeleteFileA(path);
    a = open_rw(path);
    b = open_rw(path);
    CHECK(try_lock(a, 1, 1, TRUE), "holder");
    CHECK(spawn_lock_child(path, 0, 1, 1, &child), "child try");
    WaitForSingleObject(child, 10000);
    CloseHandle(child);
    CloseHandle(a);
    OVERLAPPED ov;
    memset(&ov, 0, sizeof(ov));
    ov.Offset = 1;
    CHECK(LockFileEx(b, LOCKFILE_EXCLUSIVE_LOCK, 0, 1, 0, &ov), "after the holder's close");
    CloseHandle(b);

    /* SQLite's cycle: the cost per step */
    snprintf(path, sizeof(path), "%s\\kdiet-lock4.bin", dir);
    DeleteFileA(path);
    a = open_rw(path);
    double t = us_now();
    int n = 20000;
    for (int i = 0; i < n; i++) {
        if (!try_lock(a, 0x40000000, 1, TRUE) || !try_lock(a, 0x40000002, 510, FALSE) ||
            !UnlockFile(a, 0x40000000, 0, 1, 0) || !UnlockFile(a, 0x40000002, 0, 510, 0)) {
            CHECK(0, "cycle %d", i);
            break;
        }
    }
    printf("us lock or unlock step %.3f\n", (us_now() - t) / (n * 4));
    CloseHandle(a);
    printf("locks done\n");
}

static volatile LONG pri_done;
static HANDLE pri_target;
static DWORD WINAPI pri_setter(void *arg) {
    (void)arg;
    CHECK(SetThreadPriority(pri_target, THREAD_PRIORITY_BELOW_NORMAL), "set from another thread");
    InterlockedExchange(&pri_done, 1);
    return 0;
}

static void test_thread_self(void) {
    HANDLE self = GetCurrentThread();
    CHECK(GetThreadPriority(self) == THREAD_PRIORITY_NORMAL, "start");
    CHECK(SetThreadPriority(self, THREAD_PRIORITY_NORMAL), "same value");
    CHECK(SetThreadPriority(self, THREAD_PRIORITY_ABOVE_NORMAL), "new value");
    CHECK(GetThreadPriority(self) == THREAD_PRIORITY_ABOVE_NORMAL, "reads back");
    CHECK(GetThreadPriority(self) == THREAD_PRIORITY_ABOVE_NORMAL, "reads back from the cache");
    /* another thread changes this one: the cache must notice */
    DuplicateHandle(GetCurrentProcess(), self, GetCurrentProcess(), &pri_target, 0, FALSE, DUPLICATE_SAME_ACCESS);
    HANDLE t = CreateThread(NULL, 0, pri_setter, NULL, 0, NULL);
    WaitForSingleObject(t, 10000);
    CloseHandle(t);
    CHECK(pri_done && GetThreadPriority(self) == THREAD_PRIORITY_BELOW_NORMAL, "sees the other thread's change");
    CHECK(SetThreadPriority(self, THREAD_PRIORITY_NORMAL), "back");
    CHECK(GetThreadPriority(self) == THREAD_PRIORITY_NORMAL, "back reads back");
    CHECK(!SetThreadPriority(self, 5000), "an invalid value still fails");
    DWORD_PTR old = SetThreadAffinityMask(self, 1);
    CHECK(old != 0, "affinity");
    CHECK(SetThreadAffinityMask(self, old) == 1, "affinity reads back");
    CloseHandle(pri_target);
    double t0 = us_now();
    for (int i = 0; i < 100000; i++) GetThreadPriority(self);
    printf("us GetThreadPriority %.3f\n", (us_now() - t0) / 100000);
    printf("thread self done\n");
}

/* The order that aborted VSCodium with overlapped handles in io_done: when a remover has the packet, the
 * OVERLAPPED must already hold the result, and the bytes must be there. */
#define MSG 64
#define ROUNDS 20000
struct pipe_ctx {
    HANDLE port;
    volatile LONG got;
    volatile LONG bad;
};

static DWORD WINAPI remover(void *arg) {
    struct pipe_ctx *c = arg;
    for (;;) {
        DWORD n;
        ULONG_PTR key;
        OVERLAPPED *ov;
        if (!GetQueuedCompletionStatus(c->port, &n, &key, &ov, 5000)) {
            if (!ov) return 0;
            InterlockedIncrement(&c->bad);
            continue;
        }
        if (key == 99) return 0;
        if (ov->Internal != 0 || ov->InternalHigh != n || n != MSG) InterlockedIncrement(&c->bad);
        InterlockedIncrement(&c->got);
    }
}

static void test_overlapped_order(void) {
    struct pipe_ctx c;
    char name[64], buf[MSG], rbuf[MSG];
    OVERLAPPED *ovs = calloc(ROUNDS, sizeof(OVERLAPPED));
    memset(&c, 0, sizeof(c));
    memset(buf, 'x', sizeof(buf));
    snprintf(name, sizeof(name), "\\\\.\\pipe\\kdiet%lu", GetCurrentProcessId());
    HANDLE srv = CreateNamedPipeA(name, PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED, PIPE_TYPE_BYTE, 1, 1 << 20, 1 << 20, 0, NULL);
    HANDLE cli = CreateFileA(name, GENERIC_READ | GENERIC_WRITE, 0, NULL, OPEN_EXISTING, FILE_FLAG_OVERLAPPED, NULL);
    CHECK(srv != INVALID_HANDLE_VALUE && cli != INVALID_HANDLE_VALUE, "pipe");
    c.port = CreateIoCompletionPort(cli, NULL, 1, 0);
    CHECK(c.port != NULL, "port");
    HANDLE ts[2];
    ts[0] = CreateThread(NULL, 0, remover, &c, 0, NULL);
    ts[1] = CreateThread(NULL, 0, remover, &c, 0, NULL);
    double t0 = us_now();
    for (int i = 0; i < ROUNDS; i++) {
        DWORD n;
        OVERLAPPED rov;
        BOOL ok = WriteFile(cli, buf, MSG, NULL, &ovs[i]);
        if (!ok) CHECK(GetLastError() == ERROR_IO_PENDING, "write %d", i);
        memset(&rov, 0, sizeof(rov));
        rov.hEvent = CreateEventA(NULL, TRUE, FALSE, NULL);
        /* an event, so this read is not on the path under test; it drains the pipe */
        if (!ReadFile(srv, rbuf, MSG, NULL, &rov)) CHECK(GetLastError() == ERROR_IO_PENDING, "read %d", i);
        GetOverlappedResult(srv, &rov, &n, TRUE);
        CloseHandle(rov.hEvent);
    }
    double t1 = us_now();
    for (int i = 0; i < 1000 && c.got < ROUNDS; i++) Sleep(5);
    CHECK(c.got == ROUNDS, "got %ld of %d packets", c.got, ROUNDS);
    CHECK(c.bad == 0, "%ld packets before their OVERLAPPED", c.bad);
    PostQueuedCompletionStatus(c.port, 0, 99, NULL);
    PostQueuedCompletionStatus(c.port, 0, 99, NULL);
    WaitForMultipleObjects(2, ts, TRUE, 10000);
    printf("us overlapped write+read round %.2f\n", (t1 - t0) / ROUNDS);

    /* FILE_SKIP_COMPLETION_PORT_ON_SUCCESS: no packet at all */
    HANDLE port2 = c.port;
    SetFileCompletionNotificationModes(cli, FILE_SKIP_COMPLETION_PORT_ON_SUCCESS);
    OVERLAPPED ov;
    memset(&ov, 0, sizeof(ov));
    if (WriteFile(cli, buf, MSG, NULL, &ov)) {
        DWORD n;
        ULONG_PTR key;
        OVERLAPPED *o;
        CHECK(!GetQueuedCompletionStatus(port2, &n, &key, &o, 50), "no packet with skip on success");
    }
    CloseHandle(cli);
    CloseHandle(srv);
    CloseHandle(port2);
    free(ovs);
    printf("overlapped order done\n");
}

int main(int argc, char **argv) {
    if (argc >= 6 && !strcmp(argv[1], "--child-lock")) {
        HANDLE h = open_rw(argv[2]);
        DWORD hold = strtoul(argv[3], 0, 10), off = strtoul(argv[4], 0, 10), len = strtoul(argv[5], 0, 10);
        if (h == INVALID_HANDLE_VALUE) return 3;
        if (!try_lock(h, off, len, TRUE)) return 2;
        if (hold) {
            Sleep(hold);
            ExitProcess(0);  /* with the lock */
        }
        return 0;
    }
    if (argc >= 5 && !strcmp(argv[1], "--cycle")) {
        HANDLE h = open_rw(argv[2]);
        DWORD n = strtoul(argv[3], 0, 10), hold = strtoul(argv[4], 0, 10), i;
        OVERLAPPED ov;
        if (h == INVALID_HANDLE_VALUE) return 3;
        if (!try_lock(h, 0, 10, TRUE)) return 2;
        memset(&ov, 0, sizeof(ov));
        if (!UnlockFileEx(h, 0, 10, 0, &ov)) return 2;
        for (i = 0; i < n; i++) {
            HANDLE o = open_rw(argv[2]);
            if (o == INVALID_HANDLE_VALUE) return 4;
            CloseHandle(o);
        }
        printf("cycled %lu\n", n);
        fflush(stdout);
        Sleep(hold);
        ExitProcess(0);  /* with the kept handle */
    }
    if (argc >= 4 && !strcmp(argv[1], "--shared-break")) {
        HANDLE a = open_rw(argv[2]), b = open_rw(argv[2]);
        if (a == INVALID_HANDLE_VALUE || b == INVALID_HANDLE_VALUE) return 3;
        if (!try_lock(a, 0, 10, FALSE)) return 2;
        if (!try_lock(b, 200, 10, TRUE)) return 2;
        printf("shared 0-9, exclusive 200-209\n");
        fflush(stdout);
        Sleep(strtoul(argv[3], 0, 10));
        ExitProcess(0);
    }
    if (argc >= 4 && !strcmp(argv[1], "--posix-del")) {
        typedef LONG (WINAPI *setinfo_fn)(HANDLE, void *, void *, ULONG, int);
        setinfo_fn set = (setinfo_fn)GetProcAddress(GetModuleHandleA("ntdll.dll"), "NtSetInformationFile");
        HANDLE h = open_rw(argv[2]), d;
        ULONG flags = 0x3;  /* FILE_DISPOSITION_DELETE | FILE_DISPOSITION_POSIX_SEMANTICS */
        ULONG_PTR iosb[2];
        OVERLAPPED ov;
        LONG st;
        if (h == INVALID_HANDLE_VALUE || !set) return 3;
        if (!try_lock(h, 0, 10, TRUE)) return 2;
        memset(&ov, 0, sizeof(ov));
        if (!UnlockFileEx(h, 0, 10, 0, &ov)) return 2;
        d = CreateFileA(argv[2], DELETE, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL, OPEN_EXISTING, 0, NULL);
        if (d == INVALID_HANDLE_VALUE) return 4;
        st = set(d, iosb, &flags, sizeof(flags), 64 /* FileDispositionInformationEx */);
        CloseHandle(d);
        printf("posix delete status %08lx, file %s\n", (unsigned long)st,
               GetFileAttributesA(argv[2]) == INVALID_FILE_ATTRIBUTES ? "gone" : "still there");
        fflush(stdout);
        Sleep(strtoul(argv[3], 0, 10));
        ExitProcess(0);
    }
    if (argc >= 6 && !strcmp(argv[1], "--hold-many")) {
        HANDLE h = open_rw(argv[2]);
        DWORD n = strtoul(argv[3], 0, 10), i;
        if (h == INVALID_HANDLE_VALUE) return 3;
        if (strtoul(argv[4], 0, 10) && !try_lock(h, 0, 10, TRUE)) return 2;
        for (i = 0; i < n; i++)
            if (open_rw(argv[2]) == INVALID_HANDLE_VALUE) return 4;
        printf("held %lu\n", n);
        fflush(stdout);
        Sleep(strtoul(argv[5], 0, 10));
        ExitProcess(0);
    }
    if (argc >= 4 && !strcmp(argv[1], "--hold-posixdel")) {
        typedef LONG (WINAPI *setinfo_fn)(HANDLE, void *, void *, ULONG, int);
        setinfo_fn set = (setinfo_fn)GetProcAddress(GetModuleHandleA("ntdll.dll"), "NtSetInformationFile");
        ULONG flags = 0x3;
        ULONG_PTR iosb[2];
        HANDLE d = CreateFileA(argv[2], DELETE, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL, OPEN_EXISTING, 0, NULL);
        if (d == INVALID_HANDLE_VALUE || !set) return 3;
        printf("held posixdel %08lx\n", (unsigned long)set(d, iosb, &flags, sizeof(flags), 64));
        fflush(stdout);
        Sleep(strtoul(argv[3], 0, 10));
        ExitProcess(0);
    }
    const char *dir = argc > 1 ? argv[1] : "C:\\";
    test_locks(dir);
    test_thread_self();
    test_overlapped_order();
    printf(fails ? "RESULT FAIL %d\n" : "RESULT OK %d\n", fails);
    fflush(stdout);
    return fails != 0;
}
