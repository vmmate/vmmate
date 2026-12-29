/* Engine probe (patch 0040, vmmate-server's registry mirror): every registry read answered
 * from the mirror must be exactly the server's answer.
 *
 * regread.exe <out.txt> [walk|semantics|bench|child-write <key> <name> <value>|child-read]
 *   walk       every key under \Registry\Machine and \Registry\User (and, in a 32-bit
 *              process, the 32-bit views of Software): NtQueryKey (Basic, Node, Full, Cached,
 *              Name), NtEnumerateKey (every index + one past the end) and NtEnumerateValueKey
 *              (every index + one past) in every class, NtQueryValueKey of every value (exact
 *              name, upper-cased name, a missing name) in every class, each with buffer sizes
 *              0, 1, fixed-1, fixed, fixed+1, exact-1, exact and large; status, result length
 *              and the whole buffer (pre-filled) go into one hash per key; "key <path> <hash>"
 *              lines, then totals.
 *   semantics  reads after writes in the same and another process, deleted keys, closed,
 *              duplicated and access-limited handles, renamed keys, classes, symbolic links,
 *              predefined keys, a value too big for the mirror, inherited handles,
 *              RegNotifyChangeKeyValue.
 *   dump       the tree as text without times (to compare two environments, patch 0046).
 *   bench      "us_per_call" lines (not compared).
 * Run once with the mirror (default) and once with VMMATE_REGFAST=0 (every read on the
 * server); the outputs must be identical. Exit 0 when the run itself worked. */
#include <windows.h>
#include <winternl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifndef STATUS_BUFFER_OVERFLOW
#define STATUS_BUFFER_OVERFLOW ((NTSTATUS)0x80000005)
#endif
#ifndef STATUS_NO_MORE_ENTRIES
#define STATUS_NO_MORE_ENTRIES ((NTSTATUS)0x8000001A)
#endif

typedef enum { KBasic = 0, KNode = 1, KFull = 2, KName = 3, KCached = 4 } KCLASS;
typedef enum { VBasic = 0, VFull = 1, VPartial = 2, VPartial64 = 3 } VCLASS;

/* the NT key information structures (not in mingw's winternl.h) */
typedef struct { LARGE_INTEGER LastWriteTime; ULONG TitleIndex, NameLength; WCHAR Name[1]; } KBASIC_INFO;
typedef struct { LARGE_INTEGER LastWriteTime; ULONG TitleIndex, ClassOffset, ClassLength, NameLength; WCHAR Name[1]; } KNODE_INFO;
typedef struct { LARGE_INTEGER LastWriteTime; ULONG TitleIndex, ClassOffset, ClassLength, SubKeys, MaxNameLen, MaxClassLen,
                 Values, MaxValueNameLen, MaxValueDataLen; WCHAR Class[1]; } KFULL_INFO;
typedef struct { ULONG NameLength; WCHAR Name[1]; } KNAME_INFO;
typedef struct { LARGE_INTEGER LastWriteTime; ULONG TitleIndex, SubKeys, MaxNameLen, Values, MaxValueNameLen, MaxValueDataLen,
                 NameLength; } KCACHED_INFO;
typedef struct { ULONG TitleIndex, Type, NameLength; WCHAR Name[1]; } VBASIC_INFO;
typedef struct { ULONG TitleIndex, Type, DataOffset, DataLength, NameLength; WCHAR Name[1]; } VFULL_INFO;
typedef struct { ULONG TitleIndex, Type, DataLength; UCHAR Data[1]; } VPARTIAL_INFO;
typedef struct { ULONG Type, DataLength; UCHAR Data[1]; } VPARTIAL64_INFO;

NTSTATUS NTAPI NtOpenKeyEx(HANDLE *, ACCESS_MASK, OBJECT_ATTRIBUTES *, ULONG);
NTSTATUS NTAPI NtCreateKey(HANDLE *, ACCESS_MASK, OBJECT_ATTRIBUTES *, ULONG, UNICODE_STRING *, ULONG, ULONG *);
NTSTATUS NTAPI NtQueryKey(HANDLE, int, void *, ULONG, ULONG *);
NTSTATUS NTAPI NtEnumerateKey(HANDLE, ULONG, int, void *, ULONG, ULONG *);
NTSTATUS NTAPI NtEnumerateValueKey(HANDLE, ULONG, int, void *, ULONG, ULONG *);
NTSTATUS NTAPI NtQueryValueKey(HANDLE, UNICODE_STRING *, int, void *, ULONG, ULONG *);
NTSTATUS NTAPI NtSetValueKey(HANDLE, UNICODE_STRING *, ULONG, ULONG, const void *, ULONG);
NTSTATUS NTAPI NtDeleteValueKey(HANDLE, UNICODE_STRING *);
NTSTATUS NTAPI NtDeleteKey(HANDLE);
NTSTATUS NTAPI NtRenameKey(HANDLE, UNICODE_STRING *);

static FILE *out;
static int failures;
static unsigned long long nkeys, nreads, nvalues;
static int is_wow64_process;
/* VMMATE_REGREAD_MASK_TIMES=1: zero every LastWriteTime before hashing, to compare two
 * environments (the native vmmate-server against Wine's registry, patch 0046) whose boots
 * wrote some keys at different times */
static int mask_times;
static int trace_reads;  /* VMMATE_REGREAD_TRACE=1 with a single-key walk: every read printed */

/* FNV-1a 64 */
static unsigned long long h_add(unsigned long long h, const void *p, size_t n)
{
    const unsigned char *b = p;
    while (n--) { h ^= *b++; h *= 0x100000001b3ULL; }
    return h;
}

#define BIG 0x20000
static unsigned char *buf;

/* one read with a given size: status, result length, the whole (pre-filled) buffer region */
static unsigned long long rd_key(unsigned long long h, HANDLE k, int idx, int cls, ULONG size)
{
    ULONG len = 0xdeadbeef;
    NTSTATUS st;
    memset(buf, 0xcc, size + 16);
    st = idx < 0 ? NtQueryKey(k, cls, buf, size, &len) : NtEnumerateKey(k, idx, cls, buf, size, &len);
    /* (ntdll copies the start of the fixed part even when the buffer is too small) */
    if (mask_times && cls != KName) memset(buf, 0, size < 8 ? size : 8);
    if (trace_reads)
    {
        ULONG j;
        fprintf(out, "  read idx=%d cls=%d size=%lu st=%08lx len=%lu ", idx, cls, size, st, len);
        for (j = 0; j < size + 16 && j < 96; j++) fprintf(out, "%02x", buf[j]);
        fprintf(out, "\n");
    }
    h = h_add(h, &st, sizeof(st));
    h = h_add(h, &len, sizeof(len));
    h = h_add(h, buf, size + 16);
    nreads++;
    return h;
}

static ULONG fixed_key(int cls)
{
    switch (cls)
    {
    case KBasic: return FIELD_OFFSET(KBASIC_INFO, Name);
    case KNode: return FIELD_OFFSET(KNODE_INFO, Name);
    case KFull: return FIELD_OFFSET(KFULL_INFO, Class);
    case KName: return FIELD_OFFSET(KNAME_INFO, Name);
    default: return sizeof(KCACHED_INFO);
    }
}

static ULONG fixed_val(int cls)
{
    switch (cls)
    {
    case VBasic: return FIELD_OFFSET(VBASIC_INFO, Name);
    case VFull: return FIELD_OFFSET(VFULL_INFO, Name);
    default: return FIELD_OFFSET(VPARTIAL_INFO, Data);
    }
}

/* every size worth checking for a structure with `fixed` bytes and `exact` bytes in all */
static int sizes(ULONG fixed, ULONG exact, ULONG *s)
{
    int n = 0;
    s[n++] = 0; s[n++] = 1;
    if (fixed) s[n++] = fixed - 1;
    s[n++] = fixed; s[n++] = fixed + 1;
    if (exact > 0) s[n++] = exact - 1;
    s[n++] = exact; s[n++] = 4096;
    if (exact > 4096 && exact < BIG) s[n++] = BIG;
    return n;
}

static unsigned long long key_reads(unsigned long long h, HANDLE k, int idx)
{
    static const int classes[] = { KBasic, KNode, KFull, KName, KCached };
    int c, i, n;
    ULONG s[16], exact;

    for (c = 0; c < 5; c++)
    {
        NTSTATUS st;
        exact = 0;
        st = idx < 0 ? NtQueryKey(k, classes[c], buf, BIG, &exact) : NtEnumerateKey(k, idx, classes[c], buf, BIG, &exact);
        if (st) exact = fixed_key(classes[c]);
        n = sizes(fixed_key(classes[c]), exact, s);
        for (i = 0; i < n; i++) h = rd_key(h, k, idx, classes[c], s[i]);
    }
    return h;
}

static unsigned long long value_reads(unsigned long long h, HANDLE k, ULONG idx, VBASIC_INFO *bi)
{
    static const int eclasses[] = { VBasic, VFull, VPartial };
    static const int qclasses[] = { VBasic, VFull, VPartial, VPartial64 };
    WCHAR name[16384], upper[16384];
    UNICODE_STRING us;
    ULONG s[16], exact, len;
    NTSTATUS st;
    int c, i, n, v;

    for (c = 0; c < 3; c++)
    {
        exact = 0;
        st = NtEnumerateValueKey(k, idx, eclasses[c], buf, BIG, &exact);
        if (st) exact = fixed_val(eclasses[c]);
        n = sizes(fixed_val(eclasses[c]), exact, s);
        for (i = 0; i < n; i++)
        {
            len = 0xdeadbeef;
            memset(buf, 0xcc, s[i] + 16);
            st = NtEnumerateValueKey(k, idx, eclasses[c], buf, s[i], &len);
            h = h_add(h, &st, 4); h = h_add(h, &len, 4); h = h_add(h, buf, s[i] + 16);
            nreads++;
        }
    }
    if (!bi) return h;
    /* by name: exact, upper-cased, missing */
    memcpy(name, bi->Name, bi->NameLength);
    for (i = 0; i < (int)(bi->NameLength / 2); i++) upper[i] = (name[i] >= 'a' && name[i] <= 'z') ? name[i] - 32 : name[i];
    for (v = 0; v < 3; v++)
    {
        WCHAR missing[] = L"vmmate-no-such-value";
        us.Buffer = v == 0 ? name : v == 1 ? upper : missing;
        us.Length = us.MaximumLength = v == 2 ? sizeof(missing) - 2 : bi->NameLength;
        for (c = 0; c < 4; c++)
        {
            ULONG fixed = qclasses[c] == VPartial64 ? FIELD_OFFSET(VPARTIAL64_INFO, Data) : fixed_val(qclasses[c]);
            exact = 0;
            st = NtQueryValueKey(k, &us, qclasses[c], buf, BIG, &exact);
            if (st) exact = fixed;
            n = sizes(fixed, exact, s);
            for (i = 0; i < n; i++)
            {
                len = 0xdeadbeef;
                memset(buf, 0xcc, s[i] + 16);
                st = NtQueryValueKey(k, &us, qclasses[c], buf, s[i], &len);
                h = h_add(h, &st, 4); h = h_add(h, &len, 4); h = h_add(h, buf, s[i] + 16);
                nreads++;
            }
        }
    }
    return h;
}

static HANDLE open_rel(HANDLE root, const WCHAR *name, ULONG nlen, ACCESS_MASK access, NTSTATUS *pst)
{
    OBJECT_ATTRIBUTES attr;
    UNICODE_STRING us;
    HANDLE k = 0;
    us.Buffer = (WCHAR *)name; us.Length = us.MaximumLength = (USHORT)nlen;
    InitializeObjectAttributes(&attr, &us, OBJ_CASE_INSENSITIVE, root, NULL);
    *pst = NtOpenKeyEx(&k, access, &attr, 0);
    return *pst ? 0 : k;
}

static void walk(HANDLE k, WCHAR *path, size_t plen, ACCESS_MASK view, int depth)
{
    unsigned long long h = 0xcbf29ce484222325ULL;
    KFULL_INFO fi;
    ULONG len, i, nsub, nval;
    WCHAR (*names)[256];
    ULONG *namelens;

    nkeys++;
    h = key_reads(h, k, -1);
    if (NtQueryKey(k, KFull, buf, BIG, &len))
    {
        fprintf(out, "key %ls query-failed\n", path);
        return;
    }
    memcpy(&fi, buf, sizeof(fi));
    nsub = fi.SubKeys; nval = fi.Values;
    for (i = 0; i <= nval; i++)
    {
        VBASIC_INFO *bi = (VBASIC_INFO *)(buf + BIG / 2);
        NTSTATUS st = NtEnumerateValueKey(k, i, VBasic, bi, BIG / 2, &len);
        VBASIC_INFO *copy = NULL;
        if (!st)
        {
            copy = malloc(len);
            memcpy(copy, bi, len);
            nvalues++;
        }
        h = value_reads(h, k, i, copy);
        free(copy);
    }
    names = malloc((nsub + 1) * sizeof(*names));
    namelens = malloc((nsub + 1) * sizeof(*namelens));
    for (i = 0; i <= nsub; i++)
    {
        KBASIC_INFO *bi = (KBASIC_INFO *)buf;
        h = key_reads(h, k, i);
        namelens[i] = 0;
        if (i < nsub && !NtEnumerateKey(k, i, KBasic, bi, BIG, &len) && bi->NameLength <= 255 * 2)
        {
            memcpy(names[i], bi->Name, bi->NameLength);
            namelens[i] = bi->NameLength;
        }
    }
    fprintf(out, "key %ls %016llx sub=%lu val=%lu\n", path, h, nsub, nval);
    for (i = 0; i < nsub && depth < 40; i++)
    {
        NTSTATUS st;
        HANDLE sub;
        if (!namelens[i]) continue;
        sub = open_rel(k, names[i], namelens[i], KEY_READ | view, &st);
        path[plen] = '\\';
        memcpy(path + plen + 1, names[i], namelens[i]);
        path[plen + 1 + namelens[i] / 2] = 0;
        if (sub)
        {
            walk(sub, path, plen + 1 + namelens[i] / 2, view, depth + 1);
            CloseHandle(sub);
        }
        else fprintf(out, "key %ls open=%08lx\n", path, st);
        path[plen] = 0;
    }
    free(names);
    free(namelens);
}

/* dump: the tree as text without times (names, class, counts and maxima, values), to compare
 * two environments' registries line by line */
static void dump_tree(HANDLE k, WCHAR *path, size_t plen, ACCESS_MASK view, int depth)
{
    KFULL_INFO *fi = (KFULL_INFO *)buf;
    ULONG len, i, nsub, nval;
    WCHAR (*names)[256];
    ULONG *namelens;

    if (NtQueryKey(k, KFull, buf, BIG, &len)) { fprintf(out, "key %ls query-failed\n", path); return; }
    nsub = fi->SubKeys; nval = fi->Values;
    fprintf(out, "key %ls class=%.*ls sub=%lu maxname=%lu maxclass=%lu val=%lu maxvname=%lu maxdata=%lu\n", path,
            (int)(fi->ClassLength / 2), (WCHAR *)(buf + fi->ClassOffset), nsub, fi->MaxNameLen, fi->MaxClassLen,
            nval, fi->MaxValueNameLen, fi->MaxValueDataLen);
    for (i = 0; i < nval; i++)
    {
        VFULL_INFO *vi = (VFULL_INFO *)buf;
        ULONG j;
        if (NtEnumerateValueKey(k, i, VFull, vi, BIG, &len)) { fprintf(out, "  value %lu failed\n", i); continue; }
        fprintf(out, "  %.*ls type=%lu len=%lu ", (int)(vi->NameLength / 2), vi->Name, vi->Type, vi->DataLength);
        for (j = 0; j < vi->DataLength && j < 256; j++) fprintf(out, "%02x", ((unsigned char *)vi + vi->DataOffset)[j]);
        fprintf(out, "\n");
    }
    names = malloc((nsub + 1) * sizeof(*names));
    namelens = malloc((nsub + 1) * sizeof(*namelens));
    for (i = 0; i < nsub; i++)
    {
        KBASIC_INFO *bi = (KBASIC_INFO *)buf;
        namelens[i] = 0;
        if (!NtEnumerateKey(k, i, KBasic, bi, BIG, &len) && bi->NameLength <= 255 * 2)
        {
            memcpy(names[i], bi->Name, bi->NameLength);
            namelens[i] = bi->NameLength;
        }
    }
    for (i = 0; i < nsub && depth < 40; i++)
    {
        NTSTATUS st;
        HANDLE sub;
        if (!namelens[i]) continue;
        sub = open_rel(k, names[i], namelens[i], KEY_READ | view, &st);
        path[plen] = '\\';
        memcpy(path + plen + 1, names[i], namelens[i]);
        path[plen + 1 + namelens[i] / 2] = 0;
        if (sub)
        {
            dump_tree(sub, path, plen + 1 + namelens[i] / 2, view, depth + 1);
            CloseHandle(sub);
        }
        else fprintf(out, "key %ls open=%08lx\n", path, st);
        path[plen] = 0;
    }
    free(names);
    free(namelens);
}

static void dump_root(const WCHAR *root, ACCESS_MASK view)
{
    static WCHAR path[32768];
    NTSTATUS st;
    HANDLE k = open_rel(NULL, root, wcslen(root) * 2, KEY_READ | view, &st);
    fprintf(out, "root %ls view=%lx open=%08lx\n", root, view, st);
    if (!k) { failures++; return; }
    wcscpy(path, root);
    dump_tree(k, path, wcslen(path), view, 0);
    CloseHandle(k);
}

static void walk_root(const WCHAR *root, ACCESS_MASK view)
{
    static WCHAR path[32768];
    NTSTATUS st;
    HANDLE k = open_rel(NULL, root, wcslen(root) * 2, KEY_READ | view, &st);
    fprintf(out, "root %ls view=%lx open=%08lx\n", root, view, st);
    if (!k) { failures++; return; }
    wcscpy(path, root);
    walk(k, path, wcslen(path), view, 0);
    CloseHandle(k);
}

/* ---- semantics ---- */

static void dump_q(const char *what, HANDLE k, const WCHAR *name)
{
    UNICODE_STRING us;
    ULONG len = 0xdeadbeef;
    NTSTATUS st;
    unsigned char b[64];
    int i;
    us.Buffer = (WCHAR *)name; us.Length = us.MaximumLength = (USHORT)(wcslen(name) * 2);
    memset(b, 0xcc, sizeof(b));
    st = NtQueryValueKey(k, &us, VPartial, b, sizeof(b), &len);
    fprintf(out, "%s: query %ls st=%08lx len=%lu data=", what, name, st, len);
    for (i = 0; i < (int)(len < sizeof(b) ? len : sizeof(b)); i++) fprintf(out, "%02x", b[i]);
    fprintf(out, "\n");
}

static void dump_k(const char *what, HANDLE k)
{
    unsigned char b[512];
    ULONG len = 0xdeadbeef, i;
    NTSTATUS st;
    KFULL_INFO *fi = (void *)b;
    memset(b, 0xcc, sizeof(b));
    st = NtQueryKey(k, KFull, b, sizeof(b), &len);
    fprintf(out, "%s: full st=%08lx len=%lu sub=%lu val=%lu maxn=%lu maxc=%lu maxv=%lu maxd=%lu class=%lu\n", what, st, len,
            st ? 0 : fi->SubKeys, st ? 0 : fi->Values, st ? 0 : fi->MaxNameLen, st ? 0 : fi->MaxClassLen,
            st ? 0 : fi->MaxValueNameLen, st ? 0 : fi->MaxValueDataLen, st ? 0 : fi->ClassLength);
    for (i = 0; i < 64; i++)
    {
        KNODE_INFO *ni = (void *)b;
        memset(b, 0xcc, sizeof(b));
        st = NtEnumerateKey(k, i, KNode, b, sizeof(b), &len);
        if (st) { fprintf(out, "%s: enum %lu st=%08lx\n", what, i, st); break; }
        fprintf(out, "%s: sub %lu [%.*ls] class=%lu\n", what, i, (int)(ni->NameLength / 2), ni->Name, ni->ClassLength);

    }
    for (i = 0; i < 64; i++)
    {
        VFULL_INFO *vi = (void *)b;
        memset(b, 0xcc, sizeof(b));
        st = NtEnumerateValueKey(k, i, VFull, b, sizeof(b), &len);
        if (st) { fprintf(out, "%s: enumv %lu st=%08lx\n", what, i, st); break; }
        fprintf(out, "%s: val %lu [%.*ls] type=%lu len=%lu\n", what, i, (int)(vi->NameLength / 2), vi->Name, vi->Type, vi->DataLength);
    }
}

static HANDLE create(HANDLE root, const WCHAR *name, ACCESS_MASK access, const WCHAR *class, ULONG opts)
{
    OBJECT_ATTRIBUTES attr;
    UNICODE_STRING us, cs;
    HANDLE k = 0;
    ULONG disp = 0;
    NTSTATUS st;
    us.Buffer = (WCHAR *)name; us.Length = us.MaximumLength = (USHORT)(wcslen(name) * 2);
    InitializeObjectAttributes(&attr, &us, OBJ_CASE_INSENSITIVE, root, NULL);
    if (class) { cs.Buffer = (WCHAR *)class; cs.Length = cs.MaximumLength = (USHORT)(wcslen(class) * 2); }
    st = NtCreateKey(&k, access, &attr, 0, class ? &cs : NULL, opts, &disp);
    fprintf(out, "create %ls st=%08lx disp=%lu\n", name, st, disp);
    return st ? 0 : k;
}

static void set_str(HANDLE k, const WCHAR *name, const WCHAR *val)
{
    UNICODE_STRING us;
    NTSTATUS st;
    us.Buffer = (WCHAR *)name; us.Length = us.MaximumLength = (USHORT)(wcslen(name) * 2);
    st = NtSetValueKey(k, &us, 0, REG_SZ, val, (wcslen(val) + 1) * 2);
    fprintf(out, "set %ls=%ls st=%08lx\n", name, val, st);
}

static const WCHAR *exe_path;

static DWORD run_child(const WCHAR *args, BOOL inherit)
{
    WCHAR cmd[1024];
    STARTUPINFOW si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    DWORD code = 99;
    swprintf(cmd, 1024, L"\"%ls\" %ls", exe_path, args);
    if (!CreateProcessW(NULL, cmd, NULL, NULL, inherit, 0, NULL, NULL, &si, &pi)) return 98;
    WaitForSingleObject(pi.hProcess, 60000);
    GetExitCodeProcess(pi.hProcess, &code);
    CloseHandle(pi.hThread);
    CloseHandle(pi.hProcess);
    return code;
}

static void semantics(void)
{
    static const WCHAR base[] = L"\\Registry\\User\\S-1-5-21-0-0-0-1000\\Software";
    HANDLE sw, t, a, b, c, ro, wo, enumonly, dup, dup2, link, perf;
    NTSTATUS st;
    UNICODE_STRING us;
    unsigned char *big;
    WCHAR args[256];
    HANDLE ev;
    LONG r;
    DWORD w;

    sw = open_rel(NULL, base, wcslen(base) * 2, KEY_ALL_ACCESS, &st);
    fprintf(out, "open Software st=%08lx\n", st);
    if (!sw) { failures++; return; }
    t = create(sw, L"vmmate-regread", KEY_ALL_ACCESS, L"TestClass", REG_OPTION_VOLATILE);
    if (!t) { failures++; return; }
    dump_k("t0", t);
    /* read-your-writes */
    set_str(t, L"alpha", L"one");
    dump_q("t1", t, L"alpha");
    dump_q("t1", t, L"ALPHA");
    set_str(t, L"alpha", L"two-two");
    dump_q("t2", t, L"alpha");
    set_str(t, L"Beta", L"b");
    set_str(t, L"", L"default");
    dump_k("t2", t);
    us.Buffer = L"alpha"; us.Length = us.MaximumLength = 10;
    fprintf(out, "delete alpha st=%08lx\n", NtDeleteValueKey(t, &us));
    dump_q("t3", t, L"alpha");
    dump_k("t3", t);
    /* subkeys, classes */
    a = create(t, L"sub-a", KEY_ALL_ACCESS, L"ClassA", REG_OPTION_VOLATILE);
    b = create(t, L"Sub-B", KEY_ALL_ACCESS, NULL, REG_OPTION_VOLATILE);
    dump_k("t4", t);
    c = create(t, L"sub-a", KEY_ALL_ACCESS, L"LongerClassName", REG_OPTION_VOLATILE);  /* exists: class replaced */
    dump_k("t5", t);
    dump_k("a5", a);
    set_str(a, L"in-a", L"x");
    dump_k("t6", t);  /* parent unchanged, child's counts changed */
    /* rename */
    us.Buffer = L"aaa-renamed"; us.Length = us.MaximumLength = 22;
    fprintf(out, "rename st=%08lx\n", NtRenameKey(b, &us));
    dump_k("t7", t);
    /* access-limited handles */
    ro = open_rel(t, L"sub-a", 10, KEY_QUERY_VALUE, &st);
    wo = open_rel(t, L"sub-a", 10, KEY_SET_VALUE, &st);
    enumonly = open_rel(NULL, base, wcslen(base) * 2, KEY_ENUMERATE_SUB_KEYS, &st);
    dump_q("ro", ro, L"in-a");
    dump_q("wo", wo, L"in-a");
    dump_k("wo", wo);
    dump_k("ro", ro);
    dump_q("enumonly", enumonly, L"x");
    /* duplicates */
    DuplicateHandle(GetCurrentProcess(), a, GetCurrentProcess(), &dup, KEY_SET_VALUE, FALSE, 0);
    dump_q("dup-set", dup, L"in-a");
    DuplicateHandle(GetCurrentProcess(), a, GetCurrentProcess(), &dup2, 0, FALSE, DUPLICATE_SAME_ACCESS);
    dump_q("dup-same", dup2, L"in-a");
    DuplicateHandle(GetCurrentProcess(), dup2, GetCurrentProcess(), &dup2, KEY_SET_VALUE, FALSE, DUPLICATE_CLOSE_SOURCE);
    dump_q("dup-close-source", dup2, L"in-a");
    /* closed handle */
    CloseHandle(dup);
    dump_q("closed", dup, L"in-a");
    /* deleted key, open handle */
    fprintf(out, "delete sub-a st=%08lx\n", NtDeleteKey(c));
    dump_q("deleted", a, L"in-a");
    dump_k("deleted", a);
    dump_k("t8", t);
    /* another process writes, this one reads through an existing handle */
    dump_q("x0", t, L"Beta");
    swprintf(args, 256, L"out child-write \"%ls\\vmmate-regread\" Beta from-child", base);
    fprintf(out, "child-write exit=%lu\n", run_child(args, FALSE));
    dump_q("x1", t, L"Beta");
    /* notification: this process waits, a child writes */
    ev = CreateEventW(NULL, TRUE, FALSE, NULL);
    r = RegNotifyChangeKeyValue((HKEY)t, TRUE, REG_NOTIFY_CHANGE_LAST_SET | REG_NOTIFY_CHANGE_NAME, ev, TRUE);
    swprintf(args, 256, L"out child-write \"%ls\\vmmate-regread\" Gamma g", base);
    fprintf(out, "notify r=%ld child-write exit=%lu\n", r, run_child(args, FALSE));
    w = WaitForSingleObject(ev, 5000);
    fprintf(out, "notify wait=%lu\n", w);
    dump_q("x2", t, L"Gamma");
    ResetEvent(ev);
    r = RegNotifyChangeKeyValue((HKEY)t, FALSE, REG_NOTIFY_CHANGE_LAST_SET, ev, TRUE);
    set_str(t, L"Delta", L"d");
    fprintf(out, "notify-self r=%ld wait=%lu\n", r, WaitForSingleObject(ev, 5000));
    /* an inherited handle in a child */
    SetHandleInformation(t, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
    swprintf(args, 256, L"out child-read %Iu", (ULONG_PTR)t);
    fprintf(out, "child-read exit=%lu\n", run_child(args, TRUE));
    /* a value too big for the mirror (1 MiB + 1) */
    big = malloc((1 << 20) + 1);
    memset(big, 0x5a, (1 << 20) + 1);
    us.Buffer = L"big"; us.Length = us.MaximumLength = 6;
    fprintf(out, "set big st=%08lx\n", NtSetValueKey(t, &us, 0, REG_BINARY, big, (1 << 20) + 1));
    dump_q("big", t, L"big");
    dump_q("big-other", t, L"Beta");
    dump_k("big", t);
    free(big);
    /* a symbolic link key, opened as a link */
    {
        static const WCHAR ccs[] = L"\\Registry\\Machine\\System\\CurrentControlSet";
        OBJECT_ATTRIBUTES attr;
        UNICODE_STRING ls;
        ls.Buffer = (WCHAR *)ccs; ls.Length = ls.MaximumLength = sizeof(ccs) - 2;
        InitializeObjectAttributes(&attr, &ls, OBJ_CASE_INSENSITIVE | OBJ_OPENLINK, NULL, NULL);
        st = NtOpenKeyEx(&link, KEY_READ, &attr, 0);
        fprintf(out, "openlink st=%08lx\n", st);
        if (!st) { dump_q("link", link, L"SymbolicLinkValue"); dump_k("link", link); CloseHandle(link); }
        link = open_rel(NULL, ccs, sizeof(ccs) - 2, KEY_READ, &st);
        fprintf(out, "open-through-link st=%08lx\n", st);
        if (link) { dump_k("through-link", link); CloseHandle(link); }
    }
    /* the predefined Perflib key */
    {
        static const WCHAR pl[] = L"\\Registry\\Machine\\Software\\Microsoft\\Windows NT\\CurrentVersion\\Perflib\\009";
        perf = open_rel(NULL, pl, sizeof(pl) - 2, KEY_READ, &st);
        fprintf(out, "perflib open st=%08lx\n", st);
        if (perf) { dump_q("perflib", perf, L"Counter"); dump_k("perflib", perf); CloseHandle(perf); }
    }
    /* clean up */
    fprintf(out, "delete b st=%08lx\n", NtDeleteKey(b));
    fprintf(out, "delete t st=%08lx\n", NtDeleteKey(t));
    dump_k("gone", t);
    CloseHandle(a); CloseHandle(b); CloseHandle(c); CloseHandle(ro); CloseHandle(wo); CloseHandle(enumonly);
    CloseHandle(dup2); CloseHandle(t); CloseHandle(sw); CloseHandle(ev);
}

static double now_us(void)
{
    LARGE_INTEGER f, c;
    QueryPerformanceFrequency(&f);
    QueryPerformanceCounter(&c);
    return (double)c.QuadPart * 1e6 / (double)f.QuadPart;
}

static void bench(void)
{
    static const WCHAR cv[] = L"\\Registry\\Machine\\Software\\Microsoft\\Windows NT\\CurrentVersion";
    UNICODE_STRING us;
    NTSTATUS st;
    HANDLE k = open_rel(NULL, cv, sizeof(cv) - 2, KEY_READ, &st);
    ULONG len;
    double t0;
    int i, n = 20000;
    unsigned char b[512];
    HKEY hk;
    DWORD sz, type;

    if (!k) { failures++; return; }
    us.Buffer = L"CurrentBuildNumber"; us.Length = us.MaximumLength = 36;
    NtQueryValueKey(k, &us, VPartial, b, sizeof(b), &len);
    t0 = now_us();
    for (i = 0; i < n; i++) NtQueryValueKey(k, &us, VPartial, b, sizeof(b), &len);
    fprintf(out, "us_per_call NtQueryValueKey %.3f\n", (now_us() - t0) / n);
    t0 = now_us();
    for (i = 0; i < n; i++) NtEnumerateValueKey(k, i % 4, VFull, b, sizeof(b), &len);
    fprintf(out, "us_per_call NtEnumerateValueKey %.3f\n", (now_us() - t0) / n);
    t0 = now_us();
    for (i = 0; i < n; i++) NtQueryKey(k, KFull, b, sizeof(b), &len);
    fprintf(out, "us_per_call NtQueryKey %.3f\n", (now_us() - t0) / n);
    t0 = now_us();
    for (i = 0; i < n; i++) { sz = sizeof(b); RegQueryValueExW((HKEY)k, L"ProductName", NULL, &type, b, &sz); }
    fprintf(out, "us_per_call RegQueryValueExW %.3f\n", (now_us() - t0) / n);
    n = 5000;
    t0 = now_us();
    for (i = 0; i < n; i++)
    {
        if (!RegOpenKeyExW(HKEY_LOCAL_MACHINE, L"Software\\Microsoft\\Windows NT\\CurrentVersion", 0, KEY_READ, &hk))
        {
            sz = sizeof(b);
            RegQueryValueExW(hk, L"ProductName", NULL, &type, b, &sz);
            RegCloseKey(hk);
        }
    }
    fprintf(out, "us_per_call RegOpen+Query+Close %.3f\n", (now_us() - t0) / n);
    CloseHandle(k);
}

int wmain(int argc, WCHAR **argv)
{
    const WCHAR *mode = argc > 2 ? argv[2] : L"walk";
    BOOL wow = FALSE;

    exe_path = argv[0];
    buf = malloc(BIG + 64);
    IsWow64Process(GetCurrentProcess(), &wow);
    is_wow64_process = wow;
    {
        WCHAR v[8];
        mask_times = GetEnvironmentVariableW(L"VMMATE_REGREAD_MASK_TIMES", v, 8) == 1 && v[0] == '1';
        trace_reads = GetEnvironmentVariableW(L"VMMATE_REGREAD_TRACE", v, 8) == 1 && v[0] == '1';
    }
    if (!wcscmp(mode, L"child-write") && argc > 5)
    {
        NTSTATUS st;
        HANDLE k = open_rel(NULL, argv[3], wcslen(argv[3]) * 2, KEY_SET_VALUE, &st);
        UNICODE_STRING us;
        if (!k) return 2;
        us.Buffer = argv[4]; us.Length = us.MaximumLength = (USHORT)(wcslen(argv[4]) * 2);
        return NtSetValueKey(k, &us, 0, REG_SZ, argv[5], (wcslen(argv[5]) + 1) * 2) ? 3 : 0;
    }
    if (!wcscmp(mode, L"child-read") && argc > 3)
    {
        HANDLE k = (HANDLE)(ULONG_PTR)_wcstoui64(argv[3], NULL, 10);
        UNICODE_STRING us;
        ULONG len;
        unsigned char b[64];
        us.Buffer = L"Beta"; us.Length = us.MaximumLength = 8;
        /* exit code: 0 when the inherited handle reads the value the parent's child wrote */
        if (NtQueryValueKey(k, &us, VPartial, b, sizeof(b), &len)) return 4;
        return memcmp(((VPARTIAL_INFO *)b)->Data, L"from-child", 22) ? 5 : 0;
    }
    out = _wfopen(argv[1], L"w");
    if (!out) return 1;
    if (!wcscmp(mode, L"walk"))
    {
        walk_root(L"\\Registry\\Machine", 0);
        walk_root(L"\\Registry\\User", 0);
        if (is_wow64_process)
        {
            /* the 32-bit views (default for this process) and the 64-bit view of Software */
            walk_root(L"\\Registry\\Machine\\Software", KEY_WOW64_32KEY);
            walk_root(L"\\Registry\\Machine\\Software", KEY_WOW64_64KEY);
        }
        fprintf(out, "totals keys=%llu values=%llu reads=%llu\n", nkeys, nvalues, nreads);
    }
    else if (!wcscmp(mode, L"walk1") && argc > 3)  /* walk1 <key path>: one key, no recursion */
    {
        static WCHAR path[32768];
        NTSTATUS st;
        HANDLE k = open_rel(NULL, argv[3], wcslen(argv[3]) * 2, KEY_READ, &st);
        wcscpy(path, argv[3]);
        if (k) walk(k, path, wcslen(path), 0, 40);
    }
    else if (!wcscmp(mode, L"dump"))
    {
        dump_root(L"\\Registry\\Machine", 0);
        dump_root(L"\\Registry\\User", 0);
        if (is_wow64_process)
        {
            dump_root(L"\\Registry\\Machine\\Software", KEY_WOW64_32KEY);
            dump_root(L"\\Registry\\Machine\\Software", KEY_WOW64_64KEY);
        }
    }
    else if (!wcscmp(mode, L"semantics")) semantics();
    else if (!wcscmp(mode, L"bench")) bench();
    fclose(out);
    return failures ? 1 : 0;
}
