/*
 * Engine probe `iocpfile` (U4; docs/designs/k4-file-io.md "U4"; cring, a539ffb8c4). Overlapped I/O on
 * regular files bound to an I/O completion port, the path U4 posts in process (io/post.rs, io/bind.rs) and the
 * pool (io/pool, reads of 16 KiB and more) completes on its workers, against Windows' rules:
 *
 *   read1     one thread issues, one removes: every completion arrives exactly once with the port key, the
 *             request's byte count and its OVERLAPPED, and the IOSB (Internal/InternalHigh) already holds
 *             the final status and count when the packet is dequeued; the data read is the file's
 *   readmt    the same with 4 issuing threads and 2 removers, sizes 1 B to 128 KiB (both sides of 16 KiB)
 *   readex    the same through GetQueuedCompletionStatusEx batches (64 entries); an entry's Internal equals the
 *             IOSB's in all 64 bits (the status zero-extended, as Windows writes it; patch 0090 and
 *             vmmate-nt's write_iosb; with Wine's 32-bit store the high half kept the caller's stack bytes)
 *   fifo      3 threads each post marker i, issue read i, ..., post marker K, while one thread removes: the
 *             markers of a thread come in order, read i never before marker i, and a read whose ReadFile
 *             returned TRUE (its packet is queued before the call returns, as on Windows) before marker i+1;
 *             Wine returns pending for every overlapped plain-file read, so "strict-order checks: 0" there is no failure
 *   skip      FILE_SKIP_COMPLETION_PORT_ON_SUCCESS on a handle: a read whose ReadFile returned TRUE queues no
 *             packet, one that returned pending queues exactly one (Wine 11 returns pending for every overlapped
 *             plain-file read and queues a packet, ntdll/unix/file.c NtReadFile + server/fd.c add_fd_completion;
 *             Windows returns TRUE for a cached read and queues none); both counts are printed
 *   event     hEvent set: the event is signaled and the packet still arrives; hEvent|1: no packet
 *   eof       a read across the end of the file completes with the bytes up to the end
 *   dup       a DuplicateHandle'd file handle completes on the original's port with its key, also after the
 *             original handle is closed (and through GetQueuedCompletionStatusEx)
 *   write     overlapped writes (same sizes, 4 issuers, 2 removers), then the file reads back as written
 *   closefile file handle closed with large reads in flight: no crash, no double or wrong packet, every IOSB
 *             reaches a final status; a lost packet is a WARN (Windows delivers it; Wine's request by handle
 *             can fail, plan U4 "Risks"), a FAIL with IOCPFILE_STRICT=1
 *   closeport the port handle closed with large reads in flight: every IOSB final, no crash; a new port and
 *             file (handle values likely reused: stale generations) then get exactly their own packets
 *   readlast  readmt again on the first handle after all of that
 *
 *   iocpfile.exe   one "FAIL <line>: [phase] ..." line per failed check and "iocpfile info ..." lines, then
 *                  "IOCPFILE PASS" (exit 0) or "IOCPFILE FAIL <first reason> (n failures)" (exit 1); a phase
 *                  stuck for 180 s prints "IOCPFILE FAIL timeout in <phase>" (exit 3)
 *
 * Build: <mingw>-clang -O1 iocpfile.c   (aarch64 native, x86_64 emulated, i686 WoW64)
 */
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define FILE_BYTES (8u << 20)
#define ST_PENDING 0x00000103u
#define ST_CANCELLED 0xC0000120u
#define KEY_FILE ((ULONG_PTR)0x1001)
#define KEY_MARK ((ULONG_PTR)0x2002)
#define KEY_DUP ((ULONG_PTR)0x3003)
#define KEY_W ((ULONG_PTR)0x4004)
#define KEY_CLOSE ((ULONG_PTR)0x5005)
#define KEY_P2 ((ULONG_PTR)0x6006)
#define KEY_P3 ((ULONG_PTR)0x7007)
#define KEY_SKIP ((ULONG_PTR)0x8008)
#define FIFO_T 3
#define FIFO_K 96

static const DWORD sizes[] = {4096, 65536, 1, 16384, 12288, 131072, 16383, 5000, 32768, 777};
#define NSIZES (sizeof(sizes) / sizeof(sizes[0]))

static CRITICAL_SECTION pl;
static LONG failures;
static char first_fail[256];
static const char *volatile phase = "start";

static void fail(int line, const char *fmt, ...)
{
    char m[200];
    va_list a;
    va_start(a, fmt);
    vsnprintf(m, sizeof m, fmt, a);
    va_end(a);
    EnterCriticalSection(&pl);
    if (failures++ == 0) snprintf(first_fail, sizeof first_fail, "%s: %s", phase, m);
    if (failures <= 50) printf("FAIL %d: [%s] %s\n", line, phase, m);
    LeaveCriticalSection(&pl);
}
#define CHECK(c, ...) do { if (!(c)) fail(__LINE__, __VA_ARGS__); } while (0)

static BYTE pat(DWORD o)
{
    return (BYTE)((o * 2654435761u) >> 24);
}

struct req {
    OVERLAPPED ov;
    BYTE *buf;
    DWORD len;
    DWORD off;
    LONG done;
    LONG sync;
    LONG issued;
};

static void issue(struct req *q, HANDLE file, int write, HANDLE ev)
{
    BOOL ok;
    memset(&q->ov, 0, sizeof q->ov);
    q->ov.Offset = q->off;
    q->ov.hEvent = ev;
    ok = write ? WriteFile(file, q->buf, q->len, NULL, &q->ov) : ReadFile(file, q->buf, q->len, NULL, &q->ov);
    if (ok) q->sync = 1;
    q->issued = ok || GetLastError() == ERROR_IO_PENDING;
    CHECK(q->issued, "%s of %lu at %lu failed %lu", write ? "write" : "read", q->len, q->off, GetLastError());
}

/* one dequeued packet of request array r[0..n): exactly once, key, byte count, OVERLAPPED, IOSB final */
static struct req *check_packet(struct req *r, int n, ULONG_PTR want_key, int write, ULONG_PTR key, DWORD bytes,
                                OVERLAPPED *ov)
{
    struct req *q = (struct req *)ov;
    ULONG_PTR st, info;
    LONG d;
    DWORD j;

    CHECK(key == want_key, "packet key %llx, want %llx", (unsigned long long)key, (unsigned long long)want_key);
    if (!ov || q < r || q >= r + n || &q->ov != ov) {
        fail(__LINE__, "packet overlapped %p not one of this phase's (key %llx bytes %lu)", (void *)ov,
             (unsigned long long)key, bytes);
        return NULL;
    }
    st = ((volatile OVERLAPPED *)ov)->Internal;
    info = ((volatile OVERLAPPED *)ov)->InternalHigh;
    d = InterlockedIncrement(&q->done);
    CHECK(d == 1, "request at %lu len %lu completed %ld times", q->off, q->len, d);
    CHECK(st != ST_PENDING, "IOSB still STATUS_PENDING when its packet was dequeued (len %lu)", q->len);
    CHECK(st == 0, "IOSB status %llx (len %lu)", (unsigned long long)st, q->len);
    CHECK(bytes == q->len, "packet bytes %lu, want %lu", bytes, q->len);
    CHECK(info == q->len, "IOSB information %llu, want %lu", (unsigned long long)info, q->len);
    if (!write && d == 1 && bytes == q->len) {
        for (j = 0; j < q->len && q->buf[j] == pat(q->off + j); j++) ;
        CHECK(j == q->len, "read at %lu len %lu: wrong byte at +%lu", q->off, q->len, j);
    }
    return q;
}

struct phase {
    HANDLE file, port;
    ULONG_PTR key;
    struct req *r;
    int n, issuers, write, use_ex;
    LONG expect, got, maxbatch;
    DWORD deadline;
};
struct issuer { struct phase *p; int t; };

static DWORD WINAPI issuer_main(void *arg)
{
    struct issuer *is = arg;
    struct phase *p = is->p;
    int i;
    for (i = is->t; i < p->n; i += p->issuers) {
        issue(&p->r[i], p->file, p->write, NULL);
        if (!p->r[i].issued) InterlockedDecrement(&p->expect);
    }
    return 0;
}

static DWORD WINAPI remover_main(void *arg)
{
    struct phase *p = arg;
    while (p->got < p->expect && GetTickCount() < p->deadline) {
        if (p->use_ex) {
            OVERLAPPED_ENTRY e[64];
            ULONG k = 0, j;
            LONG m;
            if (!GetQueuedCompletionStatusEx(p->port, e, 64, &k, 100, FALSE)) {
                CHECK(GetLastError() == WAIT_TIMEOUT, "GetQueuedCompletionStatusEx error %lu", GetLastError());
                continue;
            }
            CHECK(k >= 1 && k <= 64, "GetQueuedCompletionStatusEx removed %lu", k);
            while ((m = p->maxbatch) < (LONG)k && InterlockedCompareExchange(&p->maxbatch, k, m) != m) ;
            for (j = 0; j < k && j < 64; j++) {
                CHECK(e[j].lpOverlapped == NULL || e[j].Internal == e[j].lpOverlapped->Internal,
                      "entry Internal %llx, IOSB %llx", (unsigned long long)e[j].Internal,
                      (unsigned long long)e[j].lpOverlapped->Internal);
                check_packet(p->r, p->n, p->key, p->write, e[j].lpCompletionKey, e[j].dwNumberOfBytesTransferred,
                             e[j].lpOverlapped);
                InterlockedIncrement(&p->got);
            }
        } else {
            DWORD bytes = 0;
            ULONG_PTR key = 0;
            OVERLAPPED *ov = NULL;
            BOOL ok = GetQueuedCompletionStatus(p->port, &bytes, &key, &ov, 100);
            if (!ok && !ov) {
                CHECK(GetLastError() == WAIT_TIMEOUT, "GetQueuedCompletionStatus error %lu", GetLastError());
                continue;
            }
            CHECK(ok, "GetQueuedCompletionStatus FALSE with a packet, error %lu", GetLastError());
            check_packet(p->r, p->n, p->key, p->write, key, bytes, ov);
            InterlockedIncrement(&p->got);
        }
    }
    return 0;
}

static void no_stray(HANDLE port, DWORD ms)
{
    DWORD bytes = 0;
    ULONG_PTR key = 0;
    OVERLAPPED *ov = NULL;
    BOOL ok = GetQueuedCompletionStatus(port, &bytes, &key, &ov, ms);
    CHECK(!ok && !ov && GetLastError() == WAIT_TIMEOUT, "stray packet: ok %d key %llx bytes %lu ov %p", ok,
          (unsigned long long)key, bytes, (void *)ov);
}

static struct req *make_reqs(int n, int write)
{
    struct req *r = calloc(n, sizeof *r);
    DWORD next = 0, j;
    int i;
    for (i = 0; i < n; i++) {
        r[i].len = sizes[i % NSIZES];
        if (write) {
            r[i].off = next;
            next += r[i].len;
        } else {
            r[i].off = (DWORD)((i * 104729ull * 4099ull + i * 13ull) % (FILE_BYTES - 131072));
        }
        r[i].buf = malloc(r[i].len);
        for (j = 0; j < r[i].len; j++) r[i].buf[j] = write ? pat(r[i].off + j) ^ 0x5A : 0xEE;
    }
    return r;
}

static void free_reqs(struct req *r, int n)
{
    int i;
    for (i = 0; i < n; i++) free(r[i].buf);
    free(r);
}

static struct req *run_phase(const char *name, HANDLE file, HANDLE port, ULONG_PTR key, int n, int issuers,
                             int removers, int write, int use_ex, int keep)
{
    struct phase p = {file, port, key, make_reqs(n, write), n, issuers, write, use_ex, n, 0, 0,
                      GetTickCount() + 60000};
    struct issuer is[8];
    HANDLE th[16];
    DWORD t0 = GetTickCount();
    LONG nsync = 0;
    int i, nt = 0;

    phase = name;
    for (i = 0; i < removers; i++) th[nt++] = CreateThread(NULL, 0, remover_main, &p, 0, NULL);
    for (i = 0; i < issuers; i++) {
        is[i].p = &p;
        is[i].t = i;
        th[nt++] = CreateThread(NULL, 0, issuer_main, &is[i], 0, NULL);
    }
    CHECK(WaitForMultipleObjects(nt, th, TRUE, 90000) == WAIT_OBJECT_0, "threads did not finish");
    for (i = 0; i < nt; i++) CloseHandle(th[i]);
    CHECK(p.got == p.expect, "%ld of %ld completions arrived", p.got, p.expect);
    for (i = 0; i < n; i++) {
        nsync += p.r[i].sync;
        CHECK(!p.r[i].issued || p.r[i].done == 1, "request %d (len %lu) completed %ld times", i, p.r[i].len,
              p.r[i].done);
    }
    no_stray(port, 200);
    printf("iocpfile info %s: %d requests, %ld returned TRUE, max batch %ld, %lu ms\n", name, n, nsync, p.maxbatch,
           GetTickCount() - t0);
    if (keep) return p.r;
    free_reqs(p.r, n);
    return NULL;
}

/* fifo: per-thread markers interleaved with reads on one port, one remover observing the queue order */
static struct req fifo_r[FIFO_T][FIFO_K];
static LONG fifo_pos_m[FIFO_T][FIFO_K + 1], fifo_pos_r[FIFO_T][FIFO_K];
static HANDLE fifo_file, fifo_port;

static DWORD WINAPI fifo_issuer(void *arg)
{
    int t = (int)(ULONG_PTR)arg, i;
    for (i = 0; i <= FIFO_K; i++) {
        CHECK(PostQueuedCompletionStatus(fifo_port, (t << 16) | i, KEY_MARK, NULL), "post %lu", GetLastError());
        if (i == FIFO_K) break;
        issue(&fifo_r[t][i], fifo_file, 0, NULL);
    }
    return 0;
}

static void fifo_phase(HANDLE file, HANDLE port)
{
    HANDLE th[FIFO_T];
    int next_m[FIFO_T] = {0}, t, i, seq = 0, total = FIFO_T * (FIFO_K + 1) + FIFO_T * FIFO_K, strict = 0;
    DWORD deadline = GetTickCount() + 60000;

    phase = "fifo";
    fifo_file = file;
    fifo_port = port;
    for (t = 0; t < FIFO_T; t++)
        for (i = 0; i < FIFO_K; i++) {
            struct req *q = &fifo_r[t][i];
            q->len = i % 3 == 2 ? 65536 : 4096;
            q->off = (DWORD)(((t * FIFO_K + i) * 7919ull * 4096ull) % (FILE_BYTES - 65536));
            q->buf = malloc(q->len);
            fifo_pos_r[t][i] = -1;
        }
    for (t = 0; t < FIFO_T; t++) th[t] = CreateThread(NULL, 0, fifo_issuer, (void *)(ULONG_PTR)t, 0, NULL);
    while (seq < total && GetTickCount() < deadline) {
        DWORD bytes = 0;
        ULONG_PTR key = 0;
        OVERLAPPED *ov = NULL;
        BOOL ok = GetQueuedCompletionStatus(port, &bytes, &key, &ov, 100);
        if (!ok && !ov) continue;
        if (key == KEY_MARK && !ov) {
            t = bytes >> 16;
            i = bytes & 0xffff;
            if (t < FIFO_T && i <= FIFO_K) {
                CHECK(i == next_m[t], "thread %d marker %d arrived, want marker %d", t, i, next_m[t]);
                next_m[t] = i + 1;
                fifo_pos_m[t][i] = seq;
            } else fail(__LINE__, "bad marker %lx", bytes);
        } else {
            struct req *q = check_packet(&fifo_r[0][0], FIFO_T * FIFO_K, KEY_FILE, 0, key, bytes, ov);
            if (q) fifo_pos_r[(q - &fifo_r[0][0]) / FIFO_K][(q - &fifo_r[0][0]) % FIFO_K] = seq;
        }
        seq++;
    }
    CHECK(seq == total, "%d of %d packets arrived", seq, total);
    WaitForMultipleObjects(FIFO_T, th, TRUE, 10000);
    for (t = 0; t < FIFO_T; t++) {
        CloseHandle(th[t]);
        for (i = 0; i < FIFO_K; i++) {
            if (fifo_pos_r[t][i] >= 0) {
                CHECK(fifo_pos_r[t][i] > fifo_pos_m[t][i], "thread %d read %d dequeued before marker %d", t, i, i);
                if (fifo_r[t][i].sync) {
                    strict++;
                    CHECK(fifo_pos_r[t][i] < fifo_pos_m[t][i + 1],
                          "thread %d read %d returned TRUE but its packet came after marker %d", t, i, i + 1);
                }
            }
            free(fifo_r[t][i].buf);
        }
    }
    no_stray(port, 200);
    printf("iocpfile info fifo: %d packets; strict-order checks: %d\n", seq, strict);
}

static HANDLE open_ov(const char *path, DWORD access);
static void bind_port(HANDLE file, HANDLE port, ULONG_PTR key);

/* skip: FILE_SKIP_COMPLETION_PORT_ON_SUCCESS, a TRUE return queues no packet, a pending one exactly one */
static void skip_phase(const char *path, HANDLE port)
{
    enum { N = 32 };
    struct req *r = make_reqs(N, 0);
    HANDLE h = open_ov(path, GENERIC_READ);
    int i, nsync = 0, npend = 0, got = 0;
    DWORD j;

    phase = "skip";
    bind_port(h, port, KEY_SKIP);
    CHECK(SetFileCompletionNotificationModes(h, FILE_SKIP_COMPLETION_PORT_ON_SUCCESS),
          "SetFileCompletionNotificationModes %lu", GetLastError());
    for (i = 0; i < N; i++) {
        issue(&r[i], h, 0, NULL);
        nsync += r[i].sync;
        npend += r[i].issued && !r[i].sync;
    }
    while (got < npend) {
        DWORD bytes = 0;
        ULONG_PTR key = 0;
        OVERLAPPED *ov = NULL;
        if (!GetQueuedCompletionStatus(port, &bytes, &key, &ov, 5000) && !ov) break;
        check_packet(r, N, KEY_SKIP, 0, key, bytes, ov);
        got++;
    }
    CHECK(got == npend, "%d of %d packets for pending reads", got, npend);
    no_stray(port, 300);
    for (i = 0; i < N; i++) {
        if (!r[i].sync) continue;
        CHECK(r[i].done == 0, "read %d returned TRUE but queued a packet", i);
        CHECK(r[i].ov.Internal == 0 && r[i].ov.InternalHigh == r[i].len, "read %d returned TRUE, IOSB %llx/%llu", i,
              (unsigned long long)r[i].ov.Internal, (unsigned long long)r[i].ov.InternalHigh);
        for (j = 0; j < r[i].len && r[i].buf[j] == pat(r[i].off + j); j++) ;
        CHECK(j == r[i].len, "read %d returned TRUE: wrong byte at +%lu", i, j);
    }
    printf("iocpfile info skip: %d returned TRUE (no packet), %d pending (one packet each)\n", nsync, npend);
    CloseHandle(h);
    free_reqs(r, N);
}

/* hEvent set: event and packet; hEvent|1: event only */
static void event_phase(HANDLE file, HANDLE port)
{
    struct req *r = make_reqs(8, 0);
    HANDLE ev[8];
    int i, got;

    phase = "event";
    for (i = 0; i < 8; i++) {
        ev[i] = CreateEventW(NULL, TRUE, FALSE, NULL);
        issue(&r[i], file, 0, ev[i]);
    }
    CHECK(WaitForMultipleObjects(8, ev, TRUE, 10000) == WAIT_OBJECT_0, "events not all signaled");
    for (got = 0; got < 8; got++) {
        DWORD bytes = 0;
        ULONG_PTR key = 0;
        OVERLAPPED *ov = NULL;
        if (!GetQueuedCompletionStatus(port, &bytes, &key, &ov, 5000) && !ov) break;
        check_packet(r, 8, KEY_FILE, 0, key, bytes, ov);
    }
    CHECK(got == 8, "hEvent set: %d of 8 packets", got);
    free_reqs(r, 8);

    phase = "event|1";
    r = make_reqs(8, 0);
    for (i = 0; i < 8; i++) {
        ResetEvent(ev[i]);
        issue(&r[i], file, 0, (HANDLE)((ULONG_PTR)ev[i] | 1));
    }
    CHECK(WaitForMultipleObjects(8, ev, TRUE, 10000) == WAIT_OBJECT_0, "events not all signaled");
    for (i = 0; i < 8; i++) {
        CHECK(r[i].ov.Internal == 0 && r[i].ov.InternalHigh == r[i].len, "IOSB %llx/%llu, want 0/%lu",
              (unsigned long long)r[i].ov.Internal, (unsigned long long)r[i].ov.InternalHigh, r[i].len);
        CloseHandle(ev[i]);
    }
    {
        DWORD bytes = 0;
        ULONG_PTR key = 0;
        OVERLAPPED *ov = NULL;
        BOOL ok;
        CHECK(PostQueuedCompletionStatus(port, 77, KEY_MARK, NULL), "post %lu", GetLastError());
        ok = GetQueuedCompletionStatus(port, &bytes, &key, &ov, 5000);
        CHECK(ok && key == KEY_MARK && bytes == 77 && !ov, "hEvent|1 read queued a packet (key %llx ov %p)",
              (unsigned long long)key, (void *)ov);
    }
    no_stray(port, 200);
    free_reqs(r, 8);
}

static void eof_phase(HANDLE file, HANDLE port)
{
    struct req r[2] = {{.len = 65536, .off = FILE_BYTES - 1000}, {.len = 4096, .off = FILE_BYTES - 10}};
    DWORD want[2] = {1000, 10};
    int i, k;

    phase = "eof";
    for (i = 0; i < 2; i++) {
        r[i].buf = malloc(r[i].len);
        issue(&r[i], file, 0, NULL);
    }
    for (k = 0; k < 2; k++) {
        DWORD bytes = 0;
        ULONG_PTR key = 0;
        OVERLAPPED *ov = NULL;
        BOOL ok = GetQueuedCompletionStatus(port, &bytes, &key, &ov, 5000);
        struct req *q = (struct req *)ov;
        if (!ov) {
            fail(__LINE__, "%d of 2 packets", k);
            break;
        }
        i = q == &r[0] ? 0 : q == &r[1] ? 1 : -1;
        CHECK(ok && key == KEY_FILE && i >= 0, "ok %d key %llx ov %p", ok, (unsigned long long)key, (void *)ov);
        if (i < 0) continue;
        CHECK(bytes == want[i] && q->ov.Internal == 0 && q->ov.InternalHigh == want[i],
              "read of %lu at %lu: %lu bytes, IOSB %llx/%llu, want %lu", q->len, q->off, bytes,
              (unsigned long long)q->ov.Internal, (unsigned long long)q->ov.InternalHigh, want[i]);
    }
    no_stray(port, 200);
    for (i = 0; i < 2; i++) free(r[i].buf);
}

static HANDLE open_ov(const char *path, DWORD access)
{
    HANDLE h = CreateFileA(path, access, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL, OPEN_EXISTING,
                           FILE_FLAG_OVERLAPPED, NULL);
    CHECK(h != INVALID_HANDLE_VALUE, "open %s: %lu", path, GetLastError());
    return h;
}

static void bind_port(HANDLE file, HANDLE port, ULONG_PTR key)
{
    CHECK(CreateIoCompletionPort(file, port, key, 0) == port, "bind: %lu", GetLastError());
}

static int wait_final(struct req *r, int n, DWORD ms)
{
    DWORD deadline = GetTickCount() + ms;
    int i, left;
    do {
        for (i = 0, left = 0; i < n; i++)
            left += r[i].issued && ((volatile OVERLAPPED *)&r[i].ov)->Internal == ST_PENDING;
        if (!left) return 0;
        Sleep(10);
    } while (GetTickCount() < deadline);
    return left;
}

static void final_ok(struct req *r, int n)
{
    int i;
    for (i = 0; i < n; i++) {
        ULONG_PTR st = r[i].ov.Internal;
        if (!r[i].issued) continue;
        CHECK((st == 0 && r[i].ov.InternalHigh == r[i].len) || (st == ST_CANCELLED && r[i].ov.InternalHigh == 0),
              "request %d final IOSB %llx/%llu (len %lu)", i, (unsigned long long)st,
              (unsigned long long)r[i].ov.InternalHigh, r[i].len);
    }
}

static void closefile_phase(const char *path, HANDLE port)
{
    enum { N = 32 };
    struct req *r = calloc(N, sizeof *r);
    HANDLE h = open_ov(path, GENERIC_READ);
    int i, issued = 0, got = 0, quiet = 0, left;
    DWORD deadline = GetTickCount() + 15000;

    phase = "closefile";
    bind_port(h, port, KEY_CLOSE);
    for (i = 0; i < N; i++) {
        r[i].len = i & 1 ? 131072 : 65536;
        r[i].off = (DWORD)((i * 65536ull * 3) % (FILE_BYTES - 131072));
        r[i].buf = malloc(r[i].len);
        issue(&r[i], h, 0, NULL);
        issued += r[i].issued;
    }
    CHECK(CloseHandle(h), "close %lu", GetLastError());
    while (GetTickCount() < deadline) {
        DWORD bytes = 0;
        ULONG_PTR key = 0;
        OVERLAPPED *ov = NULL;
        struct req *q;
        BOOL ok = GetQueuedCompletionStatus(port, &bytes, &key, &ov, 200);
        if (!ok && !ov) {
            if (wait_final(r, N, 0) == 0 && ++quiet >= 3) break;
            continue;
        }
        quiet = 0;
        got++;
        q = (struct req *)ov;
        CHECK(key == KEY_CLOSE, "packet key %llx", (unsigned long long)key);
        if (q < r || q >= r + N) {
            fail(__LINE__, "packet overlapped %p not one of this phase's", (void *)ov);
            continue;
        }
        CHECK(InterlockedIncrement(&q->done) == 1, "request %d completed %ld times", (int)(q - r), q->done);
        CHECK((ok && q->ov.Internal == 0 && bytes == q->len) ||
                  (!ok && q->ov.Internal == ST_CANCELLED && bytes == 0),
              "packet ok %d bytes %lu, IOSB %llx (len %lu)", ok, bytes, (unsigned long long)q->ov.Internal, q->len);
    }
    left = wait_final(r, N, 10000);
    CHECK(left == 0, "%d IOSBs still STATUS_PENDING 10 s after the close", left);
    final_ok(r, N);
    if (got != issued) {
        char *strict = getenv("IOCPFILE_STRICT");
        printf("WARN iocpfile closefile: %d of %d packets lost after the handle closed (Windows delivers them)\n",
               issued - got, issued);
        CHECK(!(strict && strict[0] == '1'), "%d of %d packets lost (IOCPFILE_STRICT=1)", issued - got, issued);
    }
    printf("iocpfile info closefile: %d issued, %d packets\n", issued, got);
    if (!left) free_reqs(r, N);
}

static void closeport_phase(const char *path)
{
    enum { N = 16 };
    struct req *r = calloc(N, sizeof *r);
    HANDLE port2 = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 0), port3, h3, h4;
    int i, left;

    phase = "closeport";
    h3 = open_ov(path, GENERIC_READ);
    bind_port(h3, port2, KEY_P2);
    for (i = 0; i < N; i++) {
        r[i].len = i & 1 ? 131072 : 65536;
        r[i].off = (DWORD)((i * 65536ull * 5) % (FILE_BYTES - 131072));
        r[i].buf = malloc(r[i].len);
        issue(&r[i], h3, 0, NULL);
    }
    CHECK(CloseHandle(port2), "close port %lu", GetLastError());
    left = wait_final(r, N, 10000);
    CHECK(left == 0, "%d IOSBs still STATUS_PENDING 10 s after the port closed", left);
    final_ok(r, N);
    CloseHandle(h3);
    if (!left) free_reqs(r, N);

    port3 = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 0);
    h4 = open_ov(path, GENERIC_READ);
    bind_port(h4, port3, KEY_P3);
    printf("iocpfile info closeport: port handle %s, file handle %s\n", port3 == port2 ? "reused" : "new",
           h4 == h3 ? "reused" : "new");
    run_phase("reuse", h4, port3, KEY_P3, 64, 2, 1, 0, 0, 0);
    CloseHandle(h4);
    CloseHandle(port3);
}

static DWORD WINAPI watchdog(void *arg)
{
    Sleep(180000);
    printf("IOCPFILE FAIL timeout in %s\n", phase);
    fflush(stdout);
    TerminateProcess(GetCurrentProcess(), 3);
    return 0;
}

int main(void)
{
    char dir[MAX_PATH], path[MAX_PATH], wpath[MAX_PATH];
    BYTE *chunk = malloc(1 << 20);
    HANDLE h, rd, port, dup = NULL, rd2, wr;
    DWORD i, n;
    struct req *wreqs;
    int k;

    setvbuf(stdout, NULL, _IONBF, 0);
    InitializeCriticalSection(&pl);
    CloseHandle(CreateThread(NULL, 0, watchdog, NULL, 0, NULL));
    GetTempPathA(sizeof dir, dir);
    snprintf(path, sizeof path, "%siocpfile-%lu.dat", dir, GetCurrentProcessId());
    snprintf(wpath, sizeof wpath, "%siocpfile-%lu.out", dir, GetCurrentProcessId());

    phase = "setup";
    h = CreateFileA(path, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL);
    if (h == INVALID_HANDLE_VALUE) {
        printf("IOCPFILE FAIL setup: create %s: %lu\n", path, GetLastError());
        return 1;
    }
    for (k = 0; k < (int)(FILE_BYTES >> 20); k++) {
        for (i = 0; i < (1u << 20); i++) chunk[i] = pat(((DWORD)k << 20) + i);
        CHECK(WriteFile(h, chunk, 1 << 20, &n, NULL) && n == 1u << 20, "fill %lu", GetLastError());
    }
    CloseHandle(h);
    port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 0);
    CHECK(port != NULL, "port %lu", GetLastError());
    rd = open_ov(path, GENERIC_READ);
    bind_port(rd, port, KEY_FILE);
    if (failures) goto out;

    run_phase("read1", rd, port, KEY_FILE, 64, 1, 1, 0, 0, 0);
    run_phase("readmt", rd, port, KEY_FILE, 512, 4, 2, 0, 0, 0);
    run_phase("readex", rd, port, KEY_FILE, 512, 4, 2, 0, 1, 0);
    fifo_phase(rd, port);
    event_phase(rd, port);
    eof_phase(rd, port);
    skip_phase(path, port);

    phase = "dup";
    rd2 = open_ov(path, GENERIC_READ);
    bind_port(rd2, port, KEY_DUP);
    CHECK(DuplicateHandle(GetCurrentProcess(), rd2, GetCurrentProcess(), &dup, 0, FALSE, DUPLICATE_SAME_ACCESS),
          "DuplicateHandle %lu", GetLastError());
    run_phase("dup", dup, port, KEY_DUP, 128, 2, 2, 0, 0, 0);
    CloseHandle(rd2);
    run_phase("dup-after-close", dup, port, KEY_DUP, 128, 2, 2, 0, 1, 0);
    CloseHandle(dup);

    phase = "write";
    h = CreateFileA(wpath, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL);
    CHECK(h != INVALID_HANDLE_VALUE, "create %s: %lu", wpath, GetLastError());
    SetFilePointer(h, FILE_BYTES, NULL, FILE_BEGIN);
    CHECK(SetEndOfFile(h), "size %lu", GetLastError());
    CloseHandle(h);
    wr = open_ov(wpath, GENERIC_READ | GENERIC_WRITE);
    bind_port(wr, port, KEY_W);
    wreqs = run_phase("write", wr, port, KEY_W, 192, 4, 2, 1, 0, 1);
    CloseHandle(wr);
    phase = "write readback";
    h = CreateFileA(wpath, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL);
    for (k = 0; k < 192; k++) {
        DWORD j;
        SetFilePointer(h, wreqs[k].off, NULL, FILE_BEGIN);
        CHECK(ReadFile(h, chunk, wreqs[k].len, &n, NULL) && n == wreqs[k].len, "read back %lu", GetLastError());
        for (j = 0; j < wreqs[k].len && chunk[j] == wreqs[k].buf[j]; j++) ;
        CHECK(j == wreqs[k].len, "write at %lu len %lu reads back wrong at +%lu", wreqs[k].off, wreqs[k].len, j);
    }
    CloseHandle(h);
    free_reqs(wreqs, 192);

    closefile_phase(path, port);
    closeport_phase(path);
    run_phase("readlast", rd, port, KEY_FILE, 256, 4, 2, 0, 0, 0);

out:
    CloseHandle(rd);
    CloseHandle(port);
    DeleteFileA(path);
    DeleteFileA(wpath);
    if (failures) {
        printf("IOCPFILE FAIL %s (%ld failures)\n", first_fail, failures);
        return 1;
    }
    printf("IOCPFILE PASS\n");
    return 0;
}
