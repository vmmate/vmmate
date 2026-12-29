/* snmpapi differential probe (docs/designs/c2rust-pilot.md): every implemented
 * SnmpUtil* export on fixed cases and on seeded random OIDs, octet strings and varbind lists, printed
 * as text so a run on Wine's snmpapi.dll and runs on vmmate's C2Rust translation can be compared line
 * for line (scripts/module-harness.py test snmpapi --probe tests/engine/c2r_snmpprobe.c --libs '').
 * "bench N" times N rounds of the random cases instead (printed as "bench ..." lines).
 * The last line names the build that served (vmmate_snmpapi_{arm64,ec,x86}.dll) or "impl=wine". */
#include <windows.h>
#include <snmp.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* every export from the loaded module (the i386 mingw import library lacks some) */
static LPSTR (WINAPI *pSnmpUtilOidToA)(AsnObjectIdentifier *);
#define SnmpUtilOidToA pSnmpUtilOidToA
static LPSTR (WINAPI *pSnmpUtilIdsToA)(UINT *, UINT);
#define SnmpUtilIdsToA pSnmpUtilIdsToA
static INT (WINAPI *pSnmpUtilOidCmp)(AsnObjectIdentifier *, AsnObjectIdentifier *);
#define SnmpUtilOidCmp pSnmpUtilOidCmp
static INT (WINAPI *pSnmpUtilOidNCmp)(AsnObjectIdentifier *, AsnObjectIdentifier *, UINT);
#define SnmpUtilOidNCmp pSnmpUtilOidNCmp
static INT (WINAPI *pSnmpUtilOidCpy)(AsnObjectIdentifier *, AsnObjectIdentifier *);
#define SnmpUtilOidCpy pSnmpUtilOidCpy
static INT (WINAPI *pSnmpUtilOidAppend)(AsnObjectIdentifier *, AsnObjectIdentifier *);
#define SnmpUtilOidAppend pSnmpUtilOidAppend
static VOID (WINAPI *pSnmpUtilOidFree)(AsnObjectIdentifier *);
#define SnmpUtilOidFree pSnmpUtilOidFree
static INT (WINAPI *pSnmpUtilOctetsCmp)(AsnOctetString *, AsnOctetString *);
#define SnmpUtilOctetsCmp pSnmpUtilOctetsCmp
static INT (WINAPI *pSnmpUtilOctetsNCmp)(AsnOctetString *, AsnOctetString *, UINT);
#define SnmpUtilOctetsNCmp pSnmpUtilOctetsNCmp
static INT (WINAPI *pSnmpUtilOctetsCpy)(AsnOctetString *, AsnOctetString *);
#define SnmpUtilOctetsCpy pSnmpUtilOctetsCpy
static VOID (WINAPI *pSnmpUtilOctetsFree)(AsnOctetString *);
#define SnmpUtilOctetsFree pSnmpUtilOctetsFree
static LPVOID (WINAPI *pSnmpUtilMemAlloc)(UINT);
#define SnmpUtilMemAlloc pSnmpUtilMemAlloc
static LPVOID (WINAPI *pSnmpUtilMemReAlloc)(LPVOID, UINT);
#define SnmpUtilMemReAlloc pSnmpUtilMemReAlloc
static VOID (WINAPI *pSnmpUtilMemFree)(LPVOID);
#define SnmpUtilMemFree pSnmpUtilMemFree
static INT (WINAPI *pSnmpUtilVarBindCpy)(SnmpVarBind *, SnmpVarBind *);
#define SnmpUtilVarBindCpy pSnmpUtilVarBindCpy
static VOID (WINAPI *pSnmpUtilVarBindFree)(SnmpVarBind *);
#define SnmpUtilVarBindFree pSnmpUtilVarBindFree
static INT (WINAPI *pSnmpUtilVarBindListCpy)(SnmpVarBindList *, SnmpVarBindList *);
#define SnmpUtilVarBindListCpy pSnmpUtilVarBindListCpy
static VOID (WINAPI *pSnmpUtilVarBindListFree)(SnmpVarBindList *);
#define SnmpUtilVarBindListFree pSnmpUtilVarBindListFree
static INT (WINAPI *pSnmpUtilAsnAnyCpy)(AsnAny *, AsnAny *);
#define SnmpUtilAsnAnyCpy pSnmpUtilAsnAnyCpy
static VOID (WINAPI *pSnmpUtilAsnAnyFree)(AsnAny *);
#define SnmpUtilAsnAnyFree pSnmpUtilAsnAnyFree
static void resolve(void)
{
    HMODULE m = LoadLibraryA("snmpapi.dll");
    pSnmpUtilOidToA = (void *)GetProcAddress(m, "SnmpUtilOidToA");
    pSnmpUtilIdsToA = (void *)GetProcAddress(m, "SnmpUtilIdsToA");
    pSnmpUtilOidCmp = (void *)GetProcAddress(m, "SnmpUtilOidCmp");
    pSnmpUtilOidNCmp = (void *)GetProcAddress(m, "SnmpUtilOidNCmp");
    pSnmpUtilOidCpy = (void *)GetProcAddress(m, "SnmpUtilOidCpy");
    pSnmpUtilOidAppend = (void *)GetProcAddress(m, "SnmpUtilOidAppend");
    pSnmpUtilOidFree = (void *)GetProcAddress(m, "SnmpUtilOidFree");
    pSnmpUtilOctetsCmp = (void *)GetProcAddress(m, "SnmpUtilOctetsCmp");
    pSnmpUtilOctetsNCmp = (void *)GetProcAddress(m, "SnmpUtilOctetsNCmp");
    pSnmpUtilOctetsCpy = (void *)GetProcAddress(m, "SnmpUtilOctetsCpy");
    pSnmpUtilOctetsFree = (void *)GetProcAddress(m, "SnmpUtilOctetsFree");
    pSnmpUtilMemAlloc = (void *)GetProcAddress(m, "SnmpUtilMemAlloc");
    pSnmpUtilMemReAlloc = (void *)GetProcAddress(m, "SnmpUtilMemReAlloc");
    pSnmpUtilMemFree = (void *)GetProcAddress(m, "SnmpUtilMemFree");
    pSnmpUtilVarBindCpy = (void *)GetProcAddress(m, "SnmpUtilVarBindCpy");
    pSnmpUtilVarBindFree = (void *)GetProcAddress(m, "SnmpUtilVarBindFree");
    pSnmpUtilVarBindListCpy = (void *)GetProcAddress(m, "SnmpUtilVarBindListCpy");
    pSnmpUtilVarBindListFree = (void *)GetProcAddress(m, "SnmpUtilVarBindListFree");
    pSnmpUtilAsnAnyCpy = (void *)GetProcAddress(m, "SnmpUtilAsnAnyCpy");
    pSnmpUtilAsnAnyFree = (void *)GetProcAddress(m, "SnmpUtilAsnAnyFree");
}

static unsigned seed = 12345;
static unsigned rnd(void) { seed = seed * 1103515245u + 12345u; return seed >> 8; }

static unsigned fnv(const void *p, size_t n)
{
    const unsigned char *b = p;
    unsigned h = 2166136261u;
    while (n--) h = (h ^ *b++) * 16777619u;
    return h;
}

static void rand_oid(AsnObjectIdentifier *o, UINT *buf, UINT max)
{
    UINT i, n = rnd() % (max + 1);
    for (i = 0; i < n; i++) buf[i] = (rnd() % 4) ? rnd() % 8 : rnd();
    o->idLength = n;
    o->ids = n ? buf : NULL;
}

static void rand_any(AsnAny *a, BYTE *sbuf, UINT *obuf)
{
    static const BYTE types[] = { ASN_INTEGER32, ASN_UNSIGNED32, ASN_COUNTER64, ASN_COUNTER32, ASN_GAUGE32,
        ASN_TIMETICKS, ASN_OCTETSTRING, ASN_BITS, ASN_SEQUENCE, ASN_IPADDRESS, ASN_OPAQUE, ASN_OBJECTIDENTIFIER,
        ASN_NULL, 0x7f };
    UINT i, n;
    memset(a, 0, sizeof(*a));
    a->asnType = types[rnd() % ARRAYSIZE(types)];
    switch (a->asnType)
    {
    case ASN_OCTETSTRING: case ASN_BITS: case ASN_SEQUENCE: case ASN_IPADDRESS: case ASN_OPAQUE:
        n = rnd() % 40;
        for (i = 0; i < n; i++) sbuf[i] = rnd();
        a->asnValue.string.stream = sbuf;
        a->asnValue.string.length = n;
        a->asnValue.string.dynamic = FALSE;
        break;
    case ASN_OBJECTIDENTIFIER:
        rand_oid(&a->asnValue.object, obuf, 20);
        break;
    case ASN_COUNTER64:
        a->asnValue.counter64.QuadPart = ((ULONGLONG)rnd() << 32) | rnd();
        break;
    default:
        a->asnValue.number = rnd();
    }
}

static unsigned any_hash(const AsnAny *a)
{
    unsigned h = a->asnType;
    switch (a->asnType)
    {
    case ASN_OCTETSTRING: case ASN_BITS: case ASN_SEQUENCE: case ASN_IPADDRESS: case ASN_OPAQUE:
        h ^= fnv(a->asnValue.string.stream, a->asnValue.string.length) + a->asnValue.string.length * 31
             + a->asnValue.string.dynamic * 7;
        break;
    case ASN_OBJECTIDENTIFIER:
        h ^= fnv(a->asnValue.object.ids, a->asnValue.object.idLength * sizeof(UINT)) + a->asnValue.object.idLength;
        break;
    case ASN_COUNTER64:
        h ^= fnv(&a->asnValue.counter64, 8);
        break;
    case ASN_NULL:
        break;
    default:
        h ^= fnv(&a->asnValue.number, 4);
    }
    return h;
}

static void fixed(void)
{
    UINT ids1[] = { 1, 3, 6, 1, 4, 1 }, ids2[] = { 1, 3, 6, 2 }, ids3[] = { 1, 3, 6, 1, 4, 1, 311 };
    AsnObjectIdentifier o1 = { 6, ids1 }, o2 = { 4, ids2 }, o3 = { 7, ids3 }, d, e = { 0, NULL };
    BYTE s1[] = "abcdef", s2[] = "abcxyz";
    AsnOctetString a = { s1, 6, FALSE }, b = { s2, 6, FALSE }, c = { s2, 3, FALSE }, od;
    UINT big[200];
    INT r, i;

    printf("oidtoa %s | %s | %s\n", SnmpUtilOidToA(&o1), SnmpUtilOidToA(&e), SnmpUtilOidToA(NULL));
    for (i = 0; i < 200; i++) big[i] = 999999999u - i;  /* 10+ digit ids overflow Wine's one[10] (sprintf "%d") */
    printf("idstoa long %s\n", SnmpUtilIdsToA(big, 200));
    printf("idstoa null %s %s\n", SnmpUtilIdsToA(NULL, 3), SnmpUtilIdsToA(ids1, 0));
    printf("oidcmp %d %d %d %d\n", SnmpUtilOidCmp(&o1, &o2), SnmpUtilOidCmp(&o2, &o1), SnmpUtilOidCmp(&o1, &o1),
           SnmpUtilOidCmp(&o1, &o3));
    printf("oidncmp %d %d %d %d %d\n", SnmpUtilOidNCmp(&o1, &o3, 6), SnmpUtilOidNCmp(&o1, &o3, 7),
           SnmpUtilOidNCmp(&o1, &o2, 3), SnmpUtilOidNCmp(&o1, &o2, 4), SnmpUtilOidNCmp(NULL, &o2, 4));
    SetLastError(0xdeadbeef);
    r = SnmpUtilOidCpy(&d, &o1);
    printf("oidcpy %d %u %s le=%lx\n", r, d.idLength, SnmpUtilOidToA(&d), GetLastError());
    r = SnmpUtilOidAppend(&d, &o3);
    printf("oidappend %d %u %s\n", r, d.idLength, SnmpUtilOidToA(&d));
    printf("oidappend null %d %d\n", SnmpUtilOidAppend(NULL, &o1), SnmpUtilOidAppend(&d, NULL));
    SnmpUtilOidFree(&d);
    printf("oidfree %u %p\n", d.idLength, d.ids);
    printf("oidcpy null %d", SnmpUtilOidCpy(NULL, &o1));
    r = SnmpUtilOidCpy(&d, NULL);
    printf(" %d %u %p\n", r, d.idLength, d.ids);
    SnmpUtilOidFree(NULL);

    printf("octcmp %d %d %d %d\n", SnmpUtilOctetsCmp(&a, &b), SnmpUtilOctetsCmp(&b, &a), SnmpUtilOctetsCmp(&a, &c),
           SnmpUtilOctetsCmp(&c, &a));
    printf("octncmp %d %d %d\n", SnmpUtilOctetsNCmp(&a, &b, 3), SnmpUtilOctetsNCmp(&a, &b, 4),
           SnmpUtilOctetsNCmp(NULL, &b, 4));
    r = SnmpUtilOctetsCpy(&od, &a);
    printf("octcpy %d %u %d %.6s\n", r, od.length, od.dynamic, od.stream);
    SnmpUtilOctetsFree(&od);
    printf("octfree %u %d %p\n", od.length, od.dynamic, od.stream);
    printf("octcpy null %d", SnmpUtilOctetsCpy(NULL, &a));
    r = SnmpUtilOctetsCpy(&od, NULL);
    printf(" %d %u %d %p\n", r, od.length, od.dynamic, od.stream);
    SnmpUtilOctetsFree(NULL);
    {
        void *m = SnmpUtilMemAlloc(16);
        memset(m, 0x5a, 16);
        m = SnmpUtilMemReAlloc(m, 4096);
        printf("mem %d %x\n", m != NULL, ((BYTE *)m)[15]);
        SnmpUtilMemFree(m);
        SnmpUtilMemFree(NULL);
    }
    {
        SnmpVarBind vb = { { 6, ids1 } }, vd;
        SnmpVarBindList l = { &vb, 1 }, ld;
        vb.value.asnType = ASN_OCTETSTRING;
        vb.value.asnValue.string = a;
        r = SnmpUtilVarBindCpy(&vd, &vb);
        printf("vbcpy %d %s %x\n", r, SnmpUtilOidToA(&vd.name), any_hash(&vd.value));
        SnmpUtilVarBindFree(&vd);
        printf("vbfree %u %p %d\n", vd.name.idLength, vd.name.ids, vd.value.asnType);
        r = SnmpUtilVarBindCpy(&vd, NULL);
        printf("vbcpy null %d %d %d\n", r, vd.value.asnType, SnmpUtilVarBindCpy(NULL, &vb));
        vb.value.asnType = 0x7f;
        memset(&vd, 0, sizeof(vd));
        printf("vbcpy badtype %d\n", SnmpUtilVarBindCpy(&vd, &vb));
        vb.value.asnType = ASN_OCTETSTRING;
        r = SnmpUtilVarBindListCpy(&ld, &l);
        printf("vblcpy %d %u %s %x\n", r, ld.len, SnmpUtilOidToA(&ld.list[0].name), any_hash(&ld.list[0].value));
        SnmpUtilVarBindListFree(&ld);
        printf("vblfree %u %p\n", ld.len, ld.list);
        r = SnmpUtilVarBindListCpy(&ld, NULL);
        printf("vblcpy null %d %u %p\n", r, ld.len, ld.list);
    }
}

/* returns a hash of every answer of one round */
static unsigned round_once(void)
{
    UINT b1[64], b2[64], ob[20];
    BYTE sb[40];
    AsnObjectIdentifier o1, o2, d;
    AsnOctetString s1, s2, sd;
    AsnAny any, ad;
    SnmpVarBind vbs[8], vd;
    SnmpVarBindList l, ld;
    BYTE sbufs[8][40];
    UINT obufs[8][20];
    unsigned h = 0, i, n;
    BYTE x1[48], x2[48];

    rand_oid(&o1, b1, 30);
    rand_oid(&o2, b2, 30);
    if (rnd() % 3 == 0 && o1.idLength) { memcpy(b2, b1, o1.idLength * sizeof(UINT)); o2.idLength = o1.idLength;
                                         o2.ids = b2; if (rnd() & 1) b2[rnd() % o2.idLength]++; }
    h = h * 31 + SnmpUtilOidCmp(&o1, &o2) + 2;
    h = h * 31 + SnmpUtilOidNCmp(&o1, &o2, rnd() % 34) + 2;
    h = h * 31 + fnv(SnmpUtilOidToA(&o1), strlen(SnmpUtilOidToA(&o1)));
    if (SnmpUtilOidCpy(&d, &o1))
    {
        h = h * 31 + d.idLength + fnv(d.ids, d.idLength * sizeof(UINT));
        h = h * 31 + SnmpUtilOidAppend(&d, &o2);
        h = h * 31 + d.idLength + fnv(d.ids, d.idLength * sizeof(UINT));
        SnmpUtilOidFree(&d);
    }
    n = rnd() % 48;
    for (i = 0; i < n; i++) x1[i] = x2[i] = rnd();
    if (n && rnd() & 1) x2[rnd() % n] ^= 1 << (rnd() % 8);
    s1.stream = x1; s1.length = n; s1.dynamic = FALSE;
    s2.stream = x2; s2.length = (rnd() & 3) ? n : rnd() % 48; s2.dynamic = FALSE;
    if (s2.length > n) for (i = n; i < s2.length; i++) x2[i] = rnd();
    h = h * 31 + SnmpUtilOctetsCmp(&s1, &s2) + 512;
    h = h * 31 + SnmpUtilOctetsNCmp(&s1, &s2, min(s1.length, s2.length)) + 512;
    if (SnmpUtilOctetsCpy(&sd, &s1))
    {
        h = h * 31 + sd.length + sd.dynamic + fnv(sd.stream, sd.length);
        SnmpUtilOctetsFree(&sd);
    }
    rand_any(&any, sb, ob);
    memset(&ad, 0xcc, sizeof(ad));
    i = SnmpUtilAsnAnyCpy(&ad, &any);
    h = h * 31 + i + (i ? any_hash(&ad) : 0);
    if (i) SnmpUtilAsnAnyFree(&ad);
    n = rnd() % 8;
    for (i = 0; i < n; i++)
    {
        rand_oid(&vbs[i].name, obufs[i], 20);
        rand_any(&vbs[i].value, sbufs[i], obufs[i]);
        /* a type asn_any_copy refuses (ASN_NULL, unknown) in a list: Wine's cleanup after a failed first
         * entry runs "for (--i; i > 0; i--)" from UINT_MAX and frees garbage, so lists hold valid types */
        if (vbs[i].value.asnType == 0x7f || vbs[i].value.asnType == ASN_NULL) vbs[i].value.asnType = ASN_INTEGER32;
    }
    l.list = vbs; l.len = n;
    if (n && SnmpUtilVarBindCpy(&vd, &vbs[0]))
    {
        h = h * 31 + vd.name.idLength + any_hash(&vd.value);
        SnmpUtilVarBindFree(&vd);
    }
    if (SnmpUtilVarBindListCpy(&ld, &l))
    {
        h = h * 31 + ld.len;
        for (i = 0; i < ld.len; i++) h = h * 31 + fnv(ld.list[i].name.ids, ld.list[i].name.idLength * 4)
                                         + any_hash(&ld.list[i].value);
        SnmpUtilVarBindListFree(&ld);
    }
    return h;
}

int main(int argc, char **argv)
{
    fprintf(stderr, "pid=%lu\n", (unsigned long)GetCurrentProcessId()); /* module-harness: this process's counters */
    unsigned i, h = 0;
    setvbuf(stdout, NULL, _IONBF, 0);
    resolve();
    if (argc > 2 && !strcmp(argv[1], "bench"))
    {
        unsigned n = atoi(argv[2]);
        LARGE_INTEGER f, t0, t1;
        QueryPerformanceFrequency(&f);
        QueryPerformanceCounter(&t0);
        for (i = 0; i < n; i++) h += round_once();
        QueryPerformanceCounter(&t1);
        printf("bench rounds %u ns/round %.1f hash %x\n", n,
               (double)(t1.QuadPart - t0.QuadPart) * 1e9 / f.QuadPart / n, h);
    }
    else
    {
        fixed();
        for (i = 0; i < 20000; i++)
        {
            h = h * 33 + round_once();
            if (i % 2000 == 1999) printf("random %u %08x\n", i + 1, h);
        }
    }
    printf("impl=%s\n", GetModuleHandleW(L"vmmate_snmpapi_arm64.dll") ? "arm64"
                      : GetModuleHandleW(L"vmmate_snmpapi_ec.dll") ? "ec"
                      : GetModuleHandleW(L"vmmate_snmpapi_x86.dll") ? "x86" : "wine");
    fflush(stdout);
    return 0;
}
