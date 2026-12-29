/*
 * Engine probe `npipe` (NPIPE, docs/designs/npipe-ring.md; patches-arm64ec 0069). Pipes whose data moves through the
 * in-process ring (connected byte-mode pipes with synchronous ends) must answer exactly as Wine's server path:
 *
 *   stream    one writer, many sizes (1 byte to 300 KB: the 8 KiB staging bounce, the 64 KiB ring, wraps): every byte
 *             arrives once, in order
 *   records   four writer threads, records up to 20 KB on one pipe: no write is split or interleaved with another
 *   peek      PeekNamedPipe, FSCTL_PIPE_PEEK through DeviceIoControl and FilePipeLocalInformation.ReadDataAvailable
 *             report the unread bytes; peeked bytes are read again
 *   flush     FlushFileBuffers returns only after the reader took everything
 *   close     a write after the reader closed fails ERROR_NO_DATA; unread bytes survive the writer's close, then
 *             ERROR_BROKEN_PIPE; a blocked reader ends ERROR_BROKEN_PIPE when the writer closes
 *   cancel    CancelSynchronousIo ends a read blocked on an empty pipe (ERROR_OPERATION_ABORTED)
 *   overlap   an overlapped named pipe (both ends FILE_FLAG_OVERLAPPED: never a ring; io_done) and a mixed pair
 *             (overlapped server, synchronous client) move 2 MB intact
 *   child     a child process's redirected stdout: every line arrives, the child exits 0
 *   bench     one-byte ping-pong round trip (us) and a 64 MiB stream (MB/s), printed, never checked
 *
 *   npipe.exe [quick]   one line per failed check, "npipe bench ...", then "npipe ok" (exit 0) or "npipe FAIL n" (exit 1)
 *   npipe.exe child N   (internal) writes N lines to stdout
 *   npipe.exe bench     only the full bench line (no checks)
 *   npipe.exe stream N  only the stream bench, N MiB
 *
 * Build: <mingw>-gcc -O1 npipe.c -lntdll
 */
#include <windows.h>
#include <winternl.h>
#include <winioctl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifndef FSCTL_PIPE_PEEK
#define FSCTL_PIPE_PEEK 0x0011400C
#endif

static int fails;
#define CHECK(c, ...) do { if (!(c)) { fails++; printf("FAIL line %d: ", __LINE__); printf(__VA_ARGS__); printf("\n"); fflush(stdout); } } while (0)

static double now_us(void)
{
    LARGE_INTEGER f, c;
    QueryPerformanceFrequency(&f);
    QueryPerformanceCounter(&c);
    return (double)c.QuadPart * 1e6 / (double)f.QuadPart;
}

static BOOL write_all(HANDLE h, const void *p, DWORD n)
{
    DWORD w = 0;
    return WriteFile(h, p, n, &w, NULL) && w == n;
}

static BOOL read_exact(HANDLE h, void *p, DWORD n)
{
    DWORD got = 0, r;
    while (got < n)
    {
        if (!ReadFile(h, (char *)p + got, n - got, &r, NULL) || !r) return FALSE;
        got += r;
    }
    return TRUE;
}

static unsigned char pat(DWORD i) { return (unsigned char)(i * 31 + 7); }

/* a few round trips so the connection is promoted (the client asks every 4 Wine operations) */
static void warm(HANDLE r, HANDLE w)
{
    char b[16];
    int i;
    for (i = 0; i < 12; i++)
        if (!write_all(w, "warmwarm", 8) || !read_exact(r, b, 8)) break;
}

/* ---- stream ---- */
struct stream { HANDLE r; DWORD total, bad, got; };

static DWORD WINAPI stream_reader(void *p)
{
    struct stream *s = p;
    static unsigned char buf[100000];
    DWORD r, k;
    while (s->got < s->total)
    {
        if (!ReadFile(s->r, buf, sizeof(buf), &r, NULL) || !r) break;
        for (k = 0; k < r; k++)
            if (buf[k] != pat(s->got + k)) s->bad++;
        s->got += r;
    }
    return 0;
}

static void case_stream(void)
{
    static const DWORD sizes[] = {1, 7, 4096, 8191, 8192, 8193, 65535, 65536, 65537, 131072, 300000, 3, 1};
    static unsigned char buf[300000];
    struct stream s = {0};
    HANDLE r, w, t;
    DWORD i, k, at = 0;
    CHECK(CreatePipe(&r, &w, NULL, 0), "CreatePipe %lu", GetLastError());
    for (i = 0; i < sizeof(sizes) / sizeof(sizes[0]); i++) s.total += sizes[i];
    s.r = r;
    t = CreateThread(NULL, 0, stream_reader, &s, 0, NULL);
    for (i = 0; i < sizeof(sizes) / sizeof(sizes[0]); i++)
    {
        for (k = 0; k < sizes[i]; k++) buf[k] = pat(at + k);
        CHECK(write_all(w, buf, sizes[i]), "stream write %lu: %lu", sizes[i], GetLastError());
        at += sizes[i];
    }
    CHECK(WaitForSingleObject(t, 30000) == WAIT_OBJECT_0, "stream reader hangs");
    CHECK(s.got == s.total && !s.bad, "stream: %lu of %lu bytes, %lu wrong", s.got, s.total, s.bad);
    CloseHandle(t); CloseHandle(r); CloseHandle(w);
}

/* ---- records ---- */
struct rec { DWORD tid, seq, len; };
struct writer { HANDLE w; DWORD tid; };
#define RECORDS 150

static DWORD WINAPI rec_writer(void *p)
{
    struct writer *wr = p;
    static unsigned char bufs[4][sizeof(struct rec) + 20000];
    unsigned char *b = bufs[wr->tid];
    DWORD s;
    for (s = 0; s < RECORDS; s++)
    {
        struct rec h = {wr->tid, s, (s * 7919 + wr->tid * 131) % 20000 + 1};
        memcpy(b, &h, sizeof(h));
        memset(b + sizeof(h), 'A' + wr->tid, h.len);
        if (!write_all(wr->w, b, sizeof(h) + h.len)) return 1;
    }
    return 0;
}

static void case_records(void)
{
    static unsigned char pay[20000];
    struct writer wr[4];
    HANDLE r, w, t[4];
    DWORD next[4] = {0}, n = 0, i, k, bad = 0;
    CHECK(CreatePipe(&r, &w, NULL, 0), "CreatePipe %lu", GetLastError());
    warm(r, w);
    for (i = 0; i < 4; i++)
    {
        wr[i].w = w; wr[i].tid = i;
        t[i] = CreateThread(NULL, 0, rec_writer, &wr[i], 0, NULL);
    }
    while (n < 4 * RECORDS)
    {
        struct rec h;
        if (!read_exact(r, &h, sizeof(h))) { CHECK(0, "records: read header %lu", GetLastError()); break; }
        if (h.tid >= 4 || h.len == 0 || h.len > 20000 || h.seq != next[h.tid])
        {
            CHECK(0, "records: record %lu: tid %lu seq %lu len %lu (a write was split or interleaved)", n, h.tid, h.seq, h.len);
            break;
        }
        if (!read_exact(r, pay, h.len)) { CHECK(0, "records: read payload"); break; }
        for (k = 0; k < h.len; k++)
            if (pay[k] != 'A' + h.tid) bad++;
        next[h.tid]++;
        n++;
    }
    CHECK(!bad, "records: %lu payload bytes from another write", bad);
    CHECK(WaitForMultipleObjects(4, t, TRUE, 30000) == WAIT_OBJECT_0, "records: writers hang");
    for (i = 0; i < 4; i++) CloseHandle(t[i]);
    CloseHandle(r); CloseHandle(w);
}

/* ---- peek ---- */
typedef struct { ULONG NamedPipeType, NamedPipeConfiguration, MaximumInstances, CurrentInstances, InboundQuota,
                 ReadDataAvailable, OutboundQuota, WriteQuotaAvailable, NamedPipeState, NamedPipeEnd; } PIPE_LOCAL;

static void case_peek(void)
{
    char buf[1024], out[16 + 1024];
    HANDLE r, w;
    DWORD got = 0, avail = 0, left = 0, i;
    IO_STATUS_BLOCK io;
    PIPE_LOCAL pl;
    NTSTATUS st;
    CHECK(CreatePipe(&r, &w, NULL, 0), "CreatePipe %lu", GetLastError());
    warm(r, w);
    for (i = 0; i < 8; i++)
    {
        memset(buf, '0' + i, 100);
        CHECK(write_all(w, buf, 100), "peek write");
    }
    CHECK(PeekNamedPipe(r, buf, 50, &got, &avail, &left), "PeekNamedPipe %lu", GetLastError());
    CHECK(got == 50 && avail == 800 && buf[0] == '0' && buf[49] == '0', "PeekNamedPipe: %lu bytes, %lu available", got, avail);
    CHECK(PeekNamedPipe(r, NULL, 0, NULL, &avail, NULL) && avail == 800, "PeekNamedPipe count: %lu", avail);
    memset(out, 0, sizeof(out));
    CHECK(DeviceIoControl(r, FSCTL_PIPE_PEEK, NULL, 0, out, sizeof(out), &got, NULL),
          "DeviceIoControl(FSCTL_PIPE_PEEK) %lu", GetLastError());
    CHECK(got == 16 + 800 && *(ULONG *)(out + 4) == 800 && out[16] == '0' && out[16 + 799] == '7',
          "DeviceIoControl peek: %lu bytes, %lu available", got, *(ULONG *)(out + 4));
    st = NtQueryInformationFile(r, &io, &pl, sizeof(pl), (FILE_INFORMATION_CLASS)24);
    CHECK(st == 0 && pl.ReadDataAvailable == 800, "FilePipeLocalInformation: %#lx, %lu available", st, pl.ReadDataAvailable);
    CHECK(read_exact(r, buf, 800) && buf[0] == '0' && buf[799] == '7', "peeked bytes read again");
    CHECK(PeekNamedPipe(r, NULL, 0, NULL, &avail, NULL) && avail == 0, "empty after the read: %lu", avail);
    CloseHandle(r); CloseHandle(w);
}

/* ---- flush ---- */
static DWORD WINAPI slow_reader(void *p)
{
    char b[1000];
    Sleep(250);
    return read_exact(p, b, 1000) ? 0 : 1;
}

static void case_flush(void)
{
    HANDLE r, w, t;
    char b[1000] = {0};
    double t0, dt;
    CHECK(CreatePipe(&r, &w, NULL, 0), "CreatePipe %lu", GetLastError());
    warm(r, w);
    CHECK(write_all(w, b, 1000), "flush write");
    t = CreateThread(NULL, 0, slow_reader, r, 0, NULL);
    t0 = now_us();
    CHECK(FlushFileBuffers(w), "FlushFileBuffers %lu", GetLastError());
    dt = now_us() - t0;
    CHECK(dt > 150000, "FlushFileBuffers returned after %.0f us, before the reader took the data", dt);
    WaitForSingleObject(t, 10000);
    CloseHandle(t); CloseHandle(r); CloseHandle(w);
}

/* ---- close ---- */
static DWORD WINAPI blocked_reader(void *p)
{
    char b[8];
    DWORD n;
    return ReadFile(p, b, 8, &n, NULL) ? 0 : GetLastError();
}

static void case_close(void)
{
    HANDLE r, w, t;
    char b[16];
    DWORD n, code;
    CHECK(CreatePipe(&r, &w, NULL, 0), "CreatePipe");
    warm(r, w);
    CloseHandle(r);
    SetLastError(0);
    CHECK(!WriteFile(w, "x", 1, &n, NULL) && GetLastError() == ERROR_NO_DATA, "write after the reader closed: %lu", GetLastError());
    CloseHandle(w);

    CHECK(CreatePipe(&r, &w, NULL, 0), "CreatePipe");
    warm(r, w);
    CHECK(write_all(w, "0123456789", 10), "close write");
    CloseHandle(w);
    CHECK(read_exact(r, b, 10) && !memcmp(b, "0123456789", 10), "unread bytes after the writer closed");
    SetLastError(0);
    CHECK(!ReadFile(r, b, 10, &n, NULL) && GetLastError() == ERROR_BROKEN_PIPE, "read after the data: %lu", GetLastError());
    CloseHandle(r);

    CHECK(CreatePipe(&r, &w, NULL, 0), "CreatePipe");
    warm(r, w);
    t = CreateThread(NULL, 0, blocked_reader, r, 0, NULL);
    Sleep(100);
    CloseHandle(w);
    CHECK(WaitForSingleObject(t, 10000) == WAIT_OBJECT_0, "blocked reader hangs after the writer closed");
    GetExitCodeThread(t, &code);
    CHECK(code == ERROR_BROKEN_PIPE, "blocked reader after the writer closed: %lu", code);
    CloseHandle(t); CloseHandle(r);
}

/* ---- cancel ---- */
static void case_cancel(void)
{
    HANDLE r, w, t;
    DWORD code = 0;
    CHECK(CreatePipe(&r, &w, NULL, 0), "CreatePipe");
    warm(r, w);
    t = CreateThread(NULL, 0, blocked_reader, r, 0, NULL);
    Sleep(150);
    CHECK(CancelSynchronousIo(t), "CancelSynchronousIo %lu", GetLastError());
    CHECK(WaitForSingleObject(t, 10000) == WAIT_OBJECT_0, "cancelled reader hangs");
    GetExitCodeThread(t, &code);
    CHECK(code == ERROR_OPERATION_ABORTED, "cancelled read: %lu", code);
    CHECK(write_all(w, "after", 5), "write after the cancel");
    {
        char b[5];
        CHECK(read_exact(r, b, 5) && !memcmp(b, "after", 5), "the pipe works after a cancel");
    }
    CloseHandle(t); CloseHandle(r); CloseHandle(w);
}

/* ---- overlapped ---- */
static BOOL ov_io(HANDLE h, BOOL wr, void *p, DWORD n, HANDLE ev)
{
    OVERLAPPED ov = {0};
    DWORD done = 0;
    BOOL ok;
    ov.hEvent = ev;
    ok = wr ? WriteFile(h, p, n, NULL, &ov) : ReadFile(h, p, n, NULL, &ov);
    if (!ok && GetLastError() != ERROR_IO_PENDING) return FALSE;
    return GetOverlappedResult(h, &ov, &done, TRUE) && done == n;
}

struct ovpump { HANDLE h; BOOL ov; DWORD bad; BOOL ok; };
#define OVTOTAL (2u << 20)

static DWORD WINAPI ov_writer(void *p)
{
    struct ovpump *o = p;
    static unsigned char b[2][16384];
    unsigned char *buf = b[o->ov ? 0 : 1];
    HANDLE ev = CreateEventA(NULL, TRUE, FALSE, NULL);
    DWORD at, k;
    o->ok = TRUE;
    for (at = 0; at < OVTOTAL && o->ok; at += sizeof(b[0]))
    {
        for (k = 0; k < sizeof(b[0]); k++) buf[k] = pat(at + k);
        o->ok = o->ov ? ov_io(o->h, TRUE, buf, sizeof(b[0]), ev) : write_all(o->h, buf, sizeof(b[0]));
    }
    CloseHandle(ev);
    return 0;
}

static void ov_pair(BOOL client_ov, const char *what)
{
    char name[96];
    static unsigned char buf[16384];
    HANDLE srv, cli, ev, t;
    OVERLAPPED ov = {0};
    struct ovpump o = {0};
    DWORD got = 0, k, bad = 0;
    snprintf(name, sizeof(name), "\\\\.\\pipe\\npipe-probe-%lu-%s", GetCurrentProcessId(), what);
    srv = CreateNamedPipeA(name, PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED, PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                           1, 65536, 65536, 0, NULL);
    CHECK(srv != INVALID_HANDLE_VALUE, "%s: CreateNamedPipe %lu", what, GetLastError());
    ev = CreateEventA(NULL, TRUE, FALSE, NULL);
    ov.hEvent = ev;
    if (!ConnectNamedPipe(srv, &ov))
        CHECK(GetLastError() == ERROR_IO_PENDING || GetLastError() == ERROR_PIPE_CONNECTED, "%s: ConnectNamedPipe %lu", what, GetLastError());
    cli = CreateFileA(name, GENERIC_READ | GENERIC_WRITE, 0, NULL, OPEN_EXISTING, client_ov ? FILE_FLAG_OVERLAPPED : 0, NULL);
    CHECK(cli != INVALID_HANDLE_VALUE, "%s: CreateFile %lu", what, GetLastError());
    CHECK(GetOverlappedResult(srv, &ov, &k, TRUE) || GetLastError() == ERROR_PIPE_CONNECTED, "%s: connect", what);
    o.h = cli; o.ov = client_ov;
    t = CreateThread(NULL, 0, ov_writer, &o, 0, NULL);
    while (got < OVTOTAL)
    {
        OVERLAPPED rov = {0};
        DWORD n = 0;
        ResetEvent(ev);
        rov.hEvent = ev;
        if (!ReadFile(srv, buf, sizeof(buf), NULL, &rov) && GetLastError() != ERROR_IO_PENDING) break;
        if (!GetOverlappedResult(srv, &rov, &n, TRUE) || !n) break;
        for (k = 0; k < n; k++)
            if (buf[k] != pat(got + k)) bad++;
        got += n;
    }
    CHECK(WaitForSingleObject(t, 30000) == WAIT_OBJECT_0 && o.ok, "%s: writer failed %lu", what, GetLastError());
    CHECK(got == OVTOTAL && !bad, "%s: %lu of %u bytes, %lu wrong", what, got, OVTOTAL, bad);
    CloseHandle(t); CloseHandle(cli); CloseHandle(srv); CloseHandle(ev);
}

/* ---- child stdout ---- */
static void case_child(const char *self)
{
    SECURITY_ATTRIBUTES sa = {sizeof(sa), NULL, TRUE};
    STARTUPINFOA si = {sizeof(si)};
    PROCESS_INFORMATION pi;
    HANDLE r, w;
    char cmd[MAX_PATH + 32], *all = malloc(1 << 20), want[32];
    DWORD n = 0, got, code = 1, lines = 0, i;
    CHECK(CreatePipe(&r, &w, &sa, 0), "CreatePipe");
    SetHandleInformation(r, HANDLE_FLAG_INHERIT, 0);
    si.dwFlags = STARTF_USESTDHANDLES;
    si.hStdOutput = w; si.hStdError = w; si.hStdInput = GetStdHandle(STD_INPUT_HANDLE);
    snprintf(cmd, sizeof(cmd), "\"%s\" child 2000", self);
    CHECK(CreateProcessA(NULL, cmd, NULL, NULL, TRUE, 0, NULL, NULL, &si, &pi), "CreateProcess %lu", GetLastError());
    CloseHandle(w);
    while (n < (1 << 20) - 1 && ReadFile(r, all + n, (1 << 20) - 1 - n, &got, NULL) && got) n += got;
    all[n] = 0;
    WaitForSingleObject(pi.hProcess, 30000);
    GetExitCodeProcess(pi.hProcess, &code);
    for (i = 0; i < n; i++) lines += all[i] == '\n';
    snprintf(want, sizeof(want), "line 1999 of the child\n");
    CHECK(code == 0 && lines == 2000 && n >= strlen(want) && !strcmp(all + n - strlen(want), want),
          "child stdout: exit %lu, %lu lines, %lu bytes", code, lines, n);
    CloseHandle(pi.hProcess); CloseHandle(pi.hThread); CloseHandle(r);
    free(all);
}

static int child(int n)
{
    HANDLE out = GetStdHandle(STD_OUTPUT_HANDLE);
    char b[64];
    int i;
    for (i = 0; i < n; i++)
    {
        int k = snprintf(b, sizeof(b), "line %d of the child\n", i);
        if (!write_all(out, b, k)) return 2;
    }
    return 0;
}

/* ---- bench ---- */
struct echo { HANDLE r, w; int n; };

static DWORD WINAPI echo_thread(void *p)
{
    struct echo *e = p;
    char c;
    int i;
    for (i = 0; i < e->n; i++)
        if (!read_exact(e->r, &c, 1) || !write_all(e->w, &c, 1)) return 1;
    return 0;
}

static int sink_heap;

static DWORD WINAPI sink_thread(void *p)
{
    static char sb[65536];
    char *b = sink_heap ? VirtualAlloc(NULL, 65536, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) : sb;
    DWORD n;
    while (ReadFile(p, b, 65536, &n, NULL) && n) ;
    return 0;
}

static double stream_mbs(int mib)
{
    static char blk[65536];
    HANDLE t, sr, sw;
    double t0, mbs;
    int i;
    CreatePipe(&sr, &sw, NULL, 0);
    warm(sr, sw);
    t = CreateThread(NULL, 0, sink_thread, sr, 0, NULL);
    t0 = now_us();
    for (i = 0; i < mib * 16; i++) write_all(sw, blk, sizeof(blk));
    FlushFileBuffers(sw);
    mbs = mib / ((now_us() - t0) / 1e6);
    CloseHandle(sw);
    WaitForSingleObject(t, 10000);
    CloseHandle(t); CloseHandle(sr);
    return mbs;
}

static void bench(int quick)
{
    HANDLE r1, w1, r2, w2, t;
    struct echo e;
    int n = quick ? 2000 : 20000, i, mib = quick ? 8 : 64;
    double t0, rtt, mbs;
    char c = 'p';
    CreatePipe(&r1, &w1, NULL, 0);
    CreatePipe(&r2, &w2, NULL, 0);
    e.r = r1; e.w = w2; e.n = n + 100;
    t = CreateThread(NULL, 0, echo_thread, &e, 0, NULL);
    for (i = 0; i < 100; i++) { write_all(w1, &c, 1); read_exact(r2, &c, 1); }
    t0 = now_us();
    for (i = 0; i < n; i++) { write_all(w1, &c, 1); read_exact(r2, &c, 1); }
    rtt = (now_us() - t0) / n;
    WaitForSingleObject(t, 10000);
    CloseHandle(t); CloseHandle(r1); CloseHandle(w1); CloseHandle(r2); CloseHandle(w2);

    mbs = stream_mbs(mib);
    printf("npipe bench rtt_us=%.2f stream_mbs=%.0f (ping-pong %d, stream %d MiB)\n", rtt, mbs, n, mib);
}

int main(int argc, char **argv)
{
    char self[MAX_PATH];
    if (argc == 3 && !strcmp(argv[1], "child")) return child(atoi(argv[2]));
    if (argc == 2 && !strcmp(argv[1], "bench")) { bench(0); return 0; }
    if (argc >= 3 && !strcmp(argv[1], "stream")) { sink_heap = argc > 3; printf("stream_mbs=%.0f\n", stream_mbs(atoi(argv[2]))); return 0; }
    setvbuf(stdout, NULL, _IONBF, 0);
    GetModuleFileNameA(NULL, self, sizeof(self));
#define RUN(name, call) do { printf("case %s\n", name); call; } while (0)
    RUN("stream", case_stream());
    RUN("records", case_records());
    RUN("peek", case_peek());
    RUN("flush", case_flush());
    RUN("close", case_close());
    RUN("cancel", case_cancel());
    RUN("overlapped", ov_pair(TRUE, "overlapped"));
    RUN("mixed", ov_pair(FALSE, "mixed"));
    RUN("child", case_child(self));
    RUN("bench", bench(argc > 1 && !strcmp(argv[1], "quick")));
    if (fails) { printf("npipe FAIL %d\n", fails); return 1; }
    printf("npipe ok\n");
    return 0;
}
