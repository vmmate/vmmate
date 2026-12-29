/* lz32 differential probe (docs/designs/c2rust-pilot.md): SZDD files (a known text
 * stored as literals, seeded random token streams, damaged headers, truncations, plain files) read
 * through lz32's exports with random read sizes and seeks, copied with LZCopy, named with
 * GetExpandedName, and the 16-handle table exhausted; every answer and a hash of every byte read is
 * printed, so a run on Wine's lz32 (kernel32's lzexpand) and runs on vmmate's C2Rust translation can be
 * compared line for line (scripts/module-harness.py test lz32 --probe tests/engine/c2r_lzprobe.c
 * --libs ''). "bench N" expands a 1 MB file N times and prints ns per byte ("bench ..." lines).
 * The last line names the build that served (vmmate_lz32_{arm64,ec,x86}.dll) or "impl=wine". */
#include <windows.h>
#include <lzexpand.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* every export from the loaded module (resolved at run time: the probe must use lz32's, not kernel32's) */
static INT (WINAPI *pGetExpandedNameA)(LPSTR, LPSTR);
static INT (WINAPI *pGetExpandedNameW)(LPWSTR, LPWSTR);
static void (WINAPI *pLZClose)(HFILE);
static LONG (WINAPI *pLZCopy)(HFILE, HFILE);
static HFILE (WINAPI *pLZInit)(HFILE);
static HFILE (WINAPI *pLZOpenFileA)(LPSTR, LPOFSTRUCT, WORD);
static HFILE (WINAPI *pLZOpenFileW)(LPWSTR, LPOFSTRUCT, WORD);
static INT (WINAPI *pLZRead)(HFILE, LPSTR, INT);
static LONG (WINAPI *pLZSeek)(HFILE, LONG, INT);
static INT (WINAPI *pLZStart)(void);
static void (WINAPI *pLZDone)(void);

static unsigned seed = 777;
static unsigned rnd(void) { seed = seed * 1103515245u + 12345u; return seed >> 8; }

static unsigned fnv(const void *p, size_t n, unsigned h)
{
    const unsigned char *b = p;
    while (n--) h = (h ^ *b++) * 16777619u;
    return h;
}

static BYTE fbuf[1 << 21];

static void write_file(const char *name, const BYTE *data, unsigned n)
{
    HANDLE h = CreateFileA(name, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL);
    DWORD w;
    WriteFile(h, data, n, &w, NULL);
    CloseHandle(h);
}

static unsigned header(BYTE *p, char type, char last, DWORD len)
{
    memcpy(p, "SZDD\x88\xf0\x27\x33", 8);
    p[8] = type;
    p[9] = last;
    memcpy(p + 10, &len, 4);
    return 14;
}

/* literals only: the text itself */
static unsigned make_literal(BYTE *p, const char *text, char last)
{
    unsigned n = strlen(text), i, o = header(p, 'A', last, n);
    for (i = 0; i < n; i++)
    {
        if (i % 8 == 0) p[o++] = 0xff;
        p[o++] = text[i];
    }
    return o;
}

/* a random token stream: literals and back-references into the 4 KB table */
static unsigned make_random(BYTE *p, unsigned tokens, DWORD claimed)
{
    unsigned o = header(p, 'A', 'x', claimed), i;
    for (i = 0; i < tokens; i++)
    {
        unsigned flags = rnd() & 0xff, bit;
        p[o++] = flags;
        for (bit = 0; bit < 8; bit++)
        {
            if (flags & (1 << bit)) p[o++] = (rnd() % 3) ? 'a' + rnd() % 6 : rnd();
            else { p[o++] = rnd(); p[o++] = rnd(); }
        }
    }
    return o;
}

static void read_all(const char *tag, HFILE h, unsigned maxchunk)
{
    static char buf[70000];
    unsigned total = 0, hsh = 2166136261u, calls = 0;
    INT r;
    for (;;)
    {
        INT want = 1 + rnd() % maxchunk;
        r = pLZRead(h, buf, want);
        calls++;
        if (r <= 0) break;
        total += r;
        hsh = fnv(buf, r, hsh);
        if (r < want) break;
    }
    printf("%s read total %u calls %u last %d hash %08x\n", tag, total, calls, r, hsh);
}

static void seeks(const char *tag, HFILE h)
{
    static const INT modes[] = { 0, 1, 2 };
    char buf[300];
    unsigned i, hsh = 2166136261u;
    for (i = 0; i < 60; i++)
    {
        LONG off = (LONG)(rnd() % 9000) - 500, r;
        INT mode = modes[rnd() % 3], n;
        r = pLZSeek(h, off, mode);
        n = pLZRead(h, buf, 1 + rnd() % 300);
        hsh = fnv(&r, 4, hsh);
        hsh = fnv(&n, 4, hsh);
        if (n > 0) hsh = fnv(buf, n, hsh);
    }
    printf("%s seeks hash %08x\n", tag, hsh);
}

static void probe(void)
{
    static const char text[] = "The quick brown fox jumps over the lazy dog. 0123456789 lz32 expand test text.";
    char name[MAX_PATH], buf[256];
    WCHAR wname[MAX_PATH];
    OFSTRUCT ofs;
    HFILE h, h2, hs[20];
    unsigned n, i;
    LONG l;

    printf("start %d\n", pLZStart());
    pLZDone();
    n = make_literal(fbuf, text, 'T');
    write_file("lzlit.tx_", fbuf, n);
    write_file("lzlit2.txt", fbuf, n);
    write_file("plain.txt", (const BYTE *)text, strlen(text));
    n = header(fbuf, 'B', 'x', 100);
    write_file("badalg.tx_", fbuf, n + 10);
    write_file("short.tx_", (const BYTE *)"SZDD", 4);
    n = make_literal(fbuf, text, 'T');
    write_file("trunc.tx_", fbuf, n - 20);

    /* names */
    {
        static const char *names[] = { "lzlit.tx_", "LZLIT.TX_", "plain.txt", "missing.tx_", "C:\\lzlit.tx_",
                                       "lzlit2.txt", "badalg.tx_", "short.tx_" };
        for (i = 0; i < ARRAYSIZE(names); i++)
        {
            INT r;
            strcpy(name, names[i]);
            memset(buf, 0, sizeof(buf));
            r = pGetExpandedNameA(name, buf);
            printf("expname %s -> %d \"%s\"\n", names[i], r, r > 0 ? buf : "");
        }
        memset(wname, 0, sizeof(wname));
        printf("expnameW %d \"%ls\"\n", pGetExpandedNameW((WCHAR *)L"lzlit.tx_", wname), wname);
    }

    /* the literal file: contents equal to the text */
    memset(&ofs, 0, sizeof(ofs));
    ofs.cBytes = sizeof(ofs);
    h = pLZOpenFileA((char *)"lzlit.tx_", &ofs, OF_READ);
    printf("open lit %s err %u path %s\n", h >= 0x400 ? "lz" : h == HFILE_ERROR ? "error" : "file", ofs.nErrCode,
           strrchr(ofs.szPathName, '\\') ? strrchr(ofs.szPathName, '\\') + 1 : ofs.szPathName);
    memset(buf, 0, sizeof(buf));
    n = pLZRead(h, buf, sizeof(buf));
    printf("lit read %u equal %d\n", n, n == strlen(text) && !memcmp(buf, text, n));
    printf("lit seek end %ld set %ld cur %ld bad %ld neg %ld\n", pLZSeek(h, 0, 2), pLZSeek(h, 4, 0), pLZSeek(h, 5, 1),
           pLZSeek(h, 1000, 0), pLZSeek(h, -1, 0));
    n = pLZRead(h, buf, 5);
    printf("lit after seek %u \"%.5s\"\n", n, buf);
    pLZClose(h);
    printf("closed read %d\n", pLZRead(h, buf, 5));
    /* the mangled name: "lzlit.txt" finds lzlit.tx_ */
    h = pLZOpenFileA((char *)"lzlit.txt", &ofs, OF_READ);
    printf("open mangled %s\n", h >= 0x400 ? "lz" : h == HFILE_ERROR ? "error" : "file");
    pLZClose(h);
    h = pLZOpenFileW((WCHAR *)L"lzlit.tx_", &ofs, OF_READ);
    printf("openW %s\n", h >= 0x400 ? "lz" : h == HFILE_ERROR ? "error" : "file");
    pLZClose(h);
    h = pLZOpenFileA((char *)"plain.txt", &ofs, OF_READ);
    n = pLZRead(h, buf, sizeof(buf));
    printf("plain %s read %u equal %d\n", h >= 0x400 ? "lz" : h == HFILE_ERROR ? "error" : "file", n,
           !memcmp(buf, text, strlen(text)));
    pLZClose(h);
    h = pLZOpenFileA((char *)"badalg.tx_", &ofs, OF_READ);
    printf("badalg %s %d\n", h >= 0x400 ? "lz" : h == HFILE_ERROR ? "error" : "file", h < 0 ? h : 0);
    if (h > 0) pLZClose(h);
    h = pLZOpenFileA((char *)"short.tx_", &ofs, OF_READ);
    printf("short %s\n", h >= 0x400 ? "lz" : h == HFILE_ERROR ? "error" : "file");
    if (h > 0) pLZClose(h);
    h = pLZOpenFileA((char *)"trunc.tx_", &ofs, OF_READ);
    n = pLZRead(h, buf, sizeof(buf));
    printf("trunc read %u\n", n);
    pLZClose(h);
    h = pLZOpenFileA((char *)"missing.tx_", &ofs, OF_READ);
    printf("missing %d err %u\n", h, ofs.nErrCode);
    h = pLZOpenFileA((char *)"newfile.tx_", &ofs, OF_CREATE);
    printf("create %s\n", h >= 0x400 ? "lz" : h == HFILE_ERROR ? "error" : "file");
    if (h != HFILE_ERROR) pLZClose(h);

    /* random streams: sizes, reads of random length, seeks */
    for (i = 0; i < 12; i++)
    {
        unsigned tokens = 1 + rnd() % 6000;
        DWORD claimed = rnd() % 4 ? tokens * 8 + rnd() % 64 : rnd() % 100000;
        char tag[32];
        n = make_random(fbuf, tokens, claimed);
        write_file("rnd.bi_", fbuf, n);
        sprintf(tag, "rnd%u(%u,%lu)", i, tokens, claimed);
        h = pLZOpenFileA((char *)"rnd.bi_", &ofs, OF_READ);
        read_all(tag, h, 1 + rnd() % 70000);
        seeks(tag, h);
        pLZClose(h);
        /* LZCopy through LZInit of a plain handle */
        h = _lopen("rnd.bi_", OF_READ);
        h2 = _lcreat("rnd.out", 0);
        l = pLZCopy(h, h2);
        _lclose(h2);
        {
            HANDLE f = CreateFileA("rnd.out", GENERIC_READ, 0, NULL, OPEN_EXISTING, 0, NULL);
            DWORD got = 0;
            ReadFile(f, fbuf, sizeof(fbuf), &got, NULL);
            CloseHandle(f);
            printf("%s copy %ld size %lu hash %08x\n", tag, l, got, fnv(fbuf, got, 2166136261u));
        }
        _lclose(h);
    }
    /* LZInit / LZCopy on a plain file */
    h = _lopen("plain.txt", OF_READ);
    h2 = pLZInit(h);
    printf("init plain same %d\n", h2 == h);
    h2 = _lcreat("plain.out", 0);
    printf("copy plain %ld\n", pLZCopy(h, h2));
    _lclose(h2);
    _lclose(h);
    /* the handle table: 16 states, then LZERROR_GLOBALLOC */
    for (i = 0; i < 18; i++)
    {
        hs[i] = pLZOpenFileA((char *)"lzlit.tx_", &ofs, OF_READ);
        printf("table %u %s %d\n", i, (hs[i] >= 0x400 && hs[i] < 0x410) ? "lz" : hs[i] > 0 ? "file" : "error", (hs[i] >= 0x400 && hs[i] < 0x410) ? hs[i] - 0x400 : hs[i] < 0 ? hs[i] : 0);
    }
    for (i = 0; i < 18; i++) if (hs[i] > 0) pLZClose(hs[i]);
    printf("bad handle read %d seek %ld\n", pLZRead(0x40f, buf, 4), pLZSeek(0x40f, 0, 0));
}

static void resolve(void)
{
    HMODULE m = LoadLibraryA("lz32.dll");
#define R(f) p##f = (void *)GetProcAddress(m, #f)
    R(GetExpandedNameA); R(GetExpandedNameW); R(LZClose); R(LZCopy); R(LZInit); R(LZOpenFileA); R(LZOpenFileW);
    R(LZRead); R(LZSeek); R(LZStart); R(LZDone);
#undef R
}

int main(int argc, char **argv)
{
    fprintf(stderr, "pid=%lu\n", (unsigned long)GetCurrentProcessId()); /* module-harness: this process's counters */
    setvbuf(stdout, NULL, _IONBF, 0);
    resolve();
    if (argc > 2 && !strcmp(argv[1], "bench"))
    {
        unsigned n = atoi(argv[2]), i, sz = make_random(fbuf, 120000, 120000 * 8), total = 0;
        static char buf[65536];
        LARGE_INTEGER f, t0, t1;
        OFSTRUCT ofs;
        write_file("bench.bi_", fbuf, sz);
        QueryPerformanceFrequency(&f);
        /* interleaved in one process: this lz32.dll, then Wine's copy (lz32_wine.dll, beside it once
         * the set is installed; on Wine alone both sides are Wine's), 5 alternating rounds each */
        {
            HMODULE w = LoadLibraryA("lz32_wine.dll");
            HFILE (WINAPI *open[2])(LPSTR, LPOFSTRUCT, WORD) = { pLZOpenFileA, pLZOpenFileA };
            INT (WINAPI *rd[2])(HFILE, LPSTR, INT) = { pLZRead, pLZRead };
            void (WINAPI *cl[2])(HFILE) = { pLZClose, pLZClose };
            double ns[2][5];
            unsigned side, round;
            if (w)
            {
                open[1] = (void *)GetProcAddress(w, "LZOpenFileA");
                rd[1] = (void *)GetProcAddress(w, "LZRead");
                cl[1] = (void *)GetProcAddress(w, "LZClose");
            }
            for (round = 0; round < 5; round++)
                for (side = 0; side < 2; side++)
                {
                    total = 0;
                    QueryPerformanceCounter(&t0);
                    for (i = 0; i < n; i++)
                    {
                        HFILE h = open[side]((char *)"bench.bi_", &ofs, OF_READ);
                        INT r;
                        while ((r = rd[side](h, buf, sizeof(buf))) > 0) total += r;
                        cl[side](h);
                    }
                    QueryPerformanceCounter(&t1);
                    ns[side][round] = (double)(t1.QuadPart - t0.QuadPart) * 1e9 / f.QuadPart / (total ? total : 1);
                }
            for (side = 0; side < 2; side++)
            {
                double best = ns[side][0];
                for (round = 1; round < 5; round++) if (ns[side][round] < best) best = ns[side][round];
                printf("bench %s runs %u bytes %u ns/byte best of 5 %.2f (%.2f %.2f %.2f %.2f %.2f)\n",
                       side ? "wine-copy" : "this-dll", n, total, best, ns[side][0], ns[side][1], ns[side][2],
                       ns[side][3], ns[side][4]);
            }
        }
    }
    else probe();
    printf("impl=%s\n", GetModuleHandleW(L"vmmate_lz32_arm64.dll") ? "arm64"
                      : GetModuleHandleW(L"vmmate_lz32_ec.dll") ? "ec"
                      : GetModuleHandleW(L"vmmate_lz32_x86.dll") ? "x86" : "wine");
    fflush(stdout);
    return 0;
}
