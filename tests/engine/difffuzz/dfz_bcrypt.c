/* bcrypt differential fuzz target (scripts/diff-fuzz.py; protocol: dfz.h).
 * A case opens algorithm providers (ours: MD5, SHA*, HMAC, AES ECB/CBC/CFB8/GCM, RSA/ECDSA public; Wine's: the
 * rest, so mixed handles cross the two implementations), then runs a random sequence of hash, key, cipher,
 * property, derivation and export/import calls on them, with edge lengths, NULL buffers, wrong handle kinds
 * and short object buffers. Every call records its NTSTATUS, the out lengths and the bytes it wrote. Random
 * outputs (generated key pairs, signatures) record status and length only. Everything is freed at the end. */
#define DFZ_CASE_LEN 192
#include "dfz.h"
#include <bcrypt.h>

/* not in every llvm-mingw bcrypt.h */
NTSTATUS WINAPI BCryptHash(BCRYPT_ALG_HANDLE, UCHAR *, ULONG, UCHAR *, ULONG, UCHAR *, ULONG);

#define NS 4
static BCRYPT_ALG_HANDLE algs[NS];
static ULONG algfl[NS];                    /* the flags algs[i] was opened with */
static BCRYPT_HASH_HANDLE hashes[NS];
static BCRYPT_KEY_HANDLE keys[NS];
static int keyrand[NS];                    /* a generated key pair: its outputs are random */
static UCHAR hobj[NS][1024], kobj[NS][1024];
static UCHAR blob[1024];
static ULONG bloblen;

static const WCHAR *ALG[] = { L"MD5", L"SHA1", L"SHA256", L"SHA384", L"SHA512", L"AES", L"AES", L"AES", L"RSA",
                              L"ECDSA_P256", L"RC4", L"3DES", L"MD4", L"ECDH_P256", L"PBKDF2", L"NoSuchAlg" };
static const ULONG PSEUDO[] = { 0x21, 0x31, 0x41, 0x51, 0x61, 0x91, 0xa1, 0xb1, 0xc1, 0xd1, 0x1e1, 0x7 };
static const WCHAR *PROP[] = { L"ObjectLength", L"HashDigestLength", L"BlockLength", L"HashBlockLength",
                               L"ChainingMode", L"KeyLength", L"KeyLengths", L"AuthTagLength", L"AlgorithmName",
                               L"KeyObjectLength", L"MessageBlockLength", L"PaddingSchemes", L"ProviderHandle",
                               L"KeyStrength", L"NoSuchProp" };
static const WCHAR *MODE[] = { L"ChainingModeECB", L"ChainingModeCBC", L"ChainingModeCFB", L"ChainingModeGCM",
                               L"ChainingModeCCM", L"ChainingModeN/A", L"Bogus" };
static const WCHAR *BLOBT[] = { L"KeyDataBlob", L"OpaqueKeyBlob", L"Rfc3565KeyWrapBlob", /* BCRYPT_AES_WRAP_KEY_BLOB */ L"RSAPUBLICBLOB",
                                L"ECCPUBLICBLOB", L"NoSuchBlob" };

static void dfz_init(void) {}

/* Who owns a handle, from its first ULONG: ours (vmmate-bcrypt's VMA0/VMH0/VMK0/VMP0), wine (Wine's ALG0, HASH,
 * KEY0, SCRT), a pseudo-handle, NULL or other. Read only for the verbose W lines. */
static const char *dfz_own(void *h)
{
    uintptr_t v = (uintptr_t)h;
    ULONG m;
    if (!h) return "null";
    if (v & 1) return "pseudo";
    if (v & 3) return "other";
    m = *(volatile ULONG *)h;
    if (m == 0x30414d56 || m == 0x30484d56 || m == 0x304b4d56 || m == 0x30504d56) return "ours";
    if (m == 0x414c4730 || m == 0x48415348 || m == 0x4b455930 || m == 0x53435254) return "wine";
    return "other";
}

/* Verbose mode: "W <export> <owner of the first handle> <owner of the second>" just before every bcrypt call, so a
 * crash's in-flight call is the last W line after the last T line (diff-fuzz.py crash_both_wine). Not part of the
 * record or its hash. */
static void dfz_w(const char *api, void *h1, void *h2)
{
    if (!dfz_verbose) return;
    printf("W %s %s %s\n", api, dfz_own(h1), dfz_own(h2));
    fflush(stdout);
}

/* A handle argument: one of ours of the wanted kind, of another kind, NULL, or a bogus value. */
static void *pick_h(dfz_in *in, int kind)
{
    uint32_t r = dfz_u8(in), s = (r >> 3) % NS, i;
    if (r < 200) /* mostly a live handle of the wanted kind */
        for (i = 0; i < NS; i++)
        {
            void *h = kind == 0 ? algs[(s + i) % NS] : kind == 1 ? (void *)hashes[(s + i) % NS] : keys[(s + i) % NS];
            if (h) return h;
        }
    switch (r & 7)
    {
    case 0: return NULL;
    case 1: return kind == 0 ? (void *)hashes[s] : algs[s];
    case 2: return kind == 2 ? (void *)hashes[s] : keys[s];
    /* pseudo handles go to algorithm arguments only: Wine's own BCryptHashData (and the other hash and key
     * functions) dereference one as an object and crash (both arms: ours declines such a handle to Wine) */
    case 3: return kind ? NULL : (void *)(uintptr_t)PSEUDO[s % (sizeof(PSEUDO) / sizeof(*PSEUDO))];
    default: return kind == 0 ? algs[s] : kind == 1 ? (void *)hashes[s] : keys[s];
    }
}

/* 1: an HMAC provider, 0: a provider opened without BCRYPT_ALG_HANDLE_HMAC_FLAG (or a plain pseudo-handle),
 * -1: anything else (a hash, key, NULL or bogus handle). Windows refuses a secret on a 0 (Wine's
 * tests/bcrypt.c test_BcryptHash; Wine >= 11.16, d9a5080d); an older Wine oracle hashes and ignores it. */
static int hmac_alg(void *h)
{
    uintptr_t v = (uintptr_t)h;
    int i;
    if (!h) return -1;
    for (i = 0; i < NS; i++) if (algs[i] == h) return !!(algfl[i] & BCRYPT_ALG_HANDLE_HMAC_FLAG);
    if (!(v & 1)) return -1;
    v >>= 4; /* Windows' BCRYPT_*_ALG_HANDLE index: HMAC MD5..SHA512 are 9..13, HMAC MD2/MD4 18/19 */
    return (v >= 9 && v <= 13) || v == 18 || v == 19;
}

/* Most hash and key calls get a live object: when none is there, make one first on the prelude's providers. */
static void ensure(dfz_in *in, int kind)
{
    int i, live = 0;
    NTSTATUS st;
    for (i = 0; i < NS; i++) live |= kind == 1 ? !!hashes[i] : !!keys[i];
    if (live || dfz_u8(in) >= 220) return;
    if (kind == 1 && algs[0] && !hashes[0])
    {
        UCHAR sec[32];
        ULONG n = 1 + dfz_pick(in, 32);
        dfz_bytes(in, sec, n);
        if (hmac_alg(algs[0]) != 1) n = 0; /* a plain provider takes no secret (hmac_alg) */
        st = (dfz_w("BCryptCreateHash", algs[0], NULL), BCryptCreateHash(algs[0], &hashes[0], NULL, 0, n ? sec : NULL, n, 0));
        if (st) hashes[0] = NULL;
        dfz_rec("ensure hash %lu = %lx h%d", n, st, dfz_h(hashes[0]));
    }
    else if (kind == 2 && algs[1] && !keys[0])
    {
        UCHAR sec[32];
        ULONG n = 16 + 8 * dfz_pick(in, 3);
        dfz_bytes(in, sec, n);
        st = (dfz_w("BCryptGenerateSymmetricKey", algs[1], NULL), BCryptGenerateSymmetricKey(algs[1], &keys[0], NULL, 0, sec, n, 0));
        if (st) keys[0] = NULL;
        keyrand[0] = 0;
        dfz_rec("ensure key %lu = %lx h%d", n, st, dfz_h(keys[0]));
    }
}

/* The first min(n, cap) bytes from the input, a fixed fill after them: a call reads all n bytes, and bytes past
 * the input would be whatever an earlier case (or call) left in the buffer, which differs between the arms when
 * that call's output did (diff-fuzz bcrypt seed 3 case 885: a digest over 16 stale bytes). Reads the same input
 * as dfz_bytes(in, dst, min(n, cap)), so seeds keep their cases. */
static void dfz_head(dfz_in *in, UCHAR *dst, size_t n, size_t cap)
{
    dfz_bytes(in, dst, n > cap ? cap : n);
    if (n > cap) memset(dst + cap, 0x5a, n - cap);
}

static UCHAR *maybe(dfz_in *in, UCHAR *buf) { return (dfz_u8(in) & 15) == 0 ? NULL : buf; }

static void dfz_case(dfz_in *in)
{
    static UCHAR a[1024], b[1024], c[1024];
    int i, ops = 0;
    NTSTATUS st;
    ULONG got;
    memset(algs, 0, sizeof(algs)); memset(hashes, 0, sizeof(hashes)); memset(keys, 0, sizeof(keys));
    memset(keyrand, 0, sizeof(keyrand)); memset(algfl, 0, sizeof(algfl));
    bloblen = 0;
    { /* prelude: a hash provider (maybe HMAC) and an AES provider in a mode, as most callers start */
        static const WCHAR *H[] = { L"MD5", L"SHA1", L"SHA256", L"SHA384", L"SHA512" };
        uint32_t hi = dfz_pick(in, 5), hm = dfz_u8(in) & 1, mi = dfz_pick(in, 4);
        st = (dfz_w("BCryptOpenAlgorithmProvider", NULL, NULL), BCryptOpenAlgorithmProvider(&algs[0], H[hi], NULL, hm ? BCRYPT_ALG_HANDLE_HMAC_FLAG : 0));
        if (st) algs[0] = NULL;
        else algfl[0] = hm ? BCRYPT_ALG_HANDLE_HMAC_FLAG : 0;
        dfz_rec("pre %ls %u = %lx h%d", H[hi], hm, st, dfz_h(algs[0]));
        st = (dfz_w("BCryptOpenAlgorithmProvider", NULL, NULL), BCryptOpenAlgorithmProvider(&algs[1], L"AES", NULL, 0));
        if (st) algs[1] = NULL;
        else st = (dfz_w("BCryptSetProperty", algs[1], NULL), BCryptSetProperty(algs[1], L"ChainingMode", (UCHAR *)MODE[mi], (lstrlenW(MODE[mi]) + 1) * 2, 0));
        dfz_rec("pre AES %ls = %lx h%d", MODE[mi], st, dfz_h(algs[1]));
    }
    while (dfz_more(in) && ops++ < 40)
    {
        uint32_t op = dfz_u8(in) % 22, s = dfz_u8(in) % NS;
        switch (op)
        {
        case 0: case 1: { /* open a provider */
            uint32_t ai = dfz_pick(in, 16), fl = dfz_u8(in);
            ULONG flags = (fl & 3) == 1 ? BCRYPT_ALG_HANDLE_HMAC_FLAG : (fl & 3) == 2 ? 0x20 /* REUSABLE */ : 0;
            if (fl == 0xff) flags = dfz_u32(in);
            if (algs[s]) break;
            st = (dfz_w("BCryptOpenAlgorithmProvider", NULL, NULL), BCryptOpenAlgorithmProvider(&algs[s], ALG[ai], NULL, flags));
            if (st) algs[s] = NULL;
            else algfl[s] = flags;
            dfz_rec("open %d %ls %lx = %lx h%d", s, ALG[ai], flags, st, dfz_h(algs[s]));
            if (!st && ai >= 6 && ai <= 7) /* two of the AES slots get a mode right away */
            {
                const WCHAR *m = MODE[ai == 6 ? 1 : 3];
                st = (dfz_w("BCryptSetProperty", algs[s], NULL), BCryptSetProperty(algs[s], L"ChainingMode", (UCHAR *)m, (lstrlenW(m) + 1) * 2, 0));
                dfz_rec("mode %ls = %lx", m, st);
            }
            break; }
        case 2: { /* get a property of any handle */
            void *h = pick_h(in, dfz_pick(in, 3));
            uint32_t pi = dfz_pick(in, 15), n = dfz_len(in, 4, sizeof(a));
            UCHAR *buf = maybe(in, a);
            dfz_fill(a, sizeof(a)); got = 0xcccccccc;
            st = (dfz_w("BCryptGetProperty", h, NULL), BCryptGetProperty(h, PROP[pi], buf, n, &got, 0));
            dfz_rec("getprop h%d %ls %u = %lx got=%lx", dfz_h(h), PROP[pi], n, st, got);
            if (pi != 12) dfz_buf("prop", buf, n); /* ProviderHandle is a pointer */
            break; }
        case 3: { /* set a property */
            void *h = pick_h(in, dfz_pick(in, 3) == 2 ? 2 : 0);
            uint32_t pi = dfz_pick(in, 8);
            if (pi < 7)
            {
                ULONG n = (lstrlenW(MODE[pi]) + 1) * 2;
                if (dfz_u8(in) < 32) n = dfz_len(in, n, 64);
                memcpy(a, MODE[pi], (lstrlenW(MODE[pi]) + 1) * 2);
                st = (dfz_w("BCryptSetProperty", h, NULL), BCryptSetProperty(h, L"ChainingMode", a, n, 0));
                dfz_rec("setprop h%d %ls %lu = %lx", dfz_h(h), MODE[pi], n, st);
            }
            else
            {
                ULONG v = dfz_pick(in, 4) * 4 + 12;
                st = (dfz_w("BCryptSetProperty", h, NULL), BCryptSetProperty(h, L"AuthTagLength", (UCHAR *)&v, sizeof(v), 0));
                dfz_rec("settag h%d %lu = %lx", dfz_h(h), v, st);
            }
            break; }
        case 4: case 5: { /* create a hash */
            void *alg = pick_h(in, 0);
            uint32_t on = dfz_len(in, 0, sizeof(hobj[0])), sn = dfz_len(in, 16, sizeof(b)), fl = dfz_u8(in);
            UCHAR *obj = (dfz_u8(in) & 3) == 3 ? hobj[s] : NULL;
            ULONG flags = (fl & 7) == 1 ? 0x20 : (fl & 7) == 2 ? dfz_u32(in) : 0;
            if (hashes[s]) break;
            dfz_head(in, b, sn, 64);
            if (!obj) on = 0;
            st = (dfz_w("BCryptCreateHash", alg, NULL), BCryptCreateHash(alg, &hashes[s], obj, on, (fl & 8) ? NULL : b, (fl & 8) ? 0 : sn, flags));
            if (st) hashes[s] = NULL;
            if (!(fl & 8) && !hmac_alg(alg))
            { /* Windows refuses it; an older Wine makes a hash: dropped unnumbered, so no later call diverges */
                if (!st) (dfz_w("BCryptDestroyHash", hashes[s], NULL), BCryptDestroyHash(hashes[s]));
                hashes[s] = NULL;
                dfz_rec("nohmac hash %d alg h%d obj %u sec %u fl %lx = %lx", s, dfz_h(alg), on, sn, flags, st);
                break;
            }
            dfz_rec("hash %d alg h%d obj %u sec %u fl %lx = %lx h%d", s, dfz_h(alg), on, sn, flags, st,
                    dfz_h(hashes[s]));
            break; }
        case 6: case 7: { /* hash data */
            void *h;
            ensure(in, 1);
            h = pick_h(in, 1);
            uint32_t n = dfz_len(in, 64, sizeof(a));
            dfz_head(in, a, n, 48);
            st = (dfz_w("BCryptHashData", h, NULL), BCryptHashData(h, (dfz_u8(in) & 15) ? a : NULL, n, 0));
            dfz_rec("data h%d %u = %lx", dfz_h(h), n, st);
            break; }
        case 8: { /* finish a hash */
            void *h;
            ensure(in, 1);
            h = pick_h(in, 1);
            uint32_t n = dfz_len(in, 32, 128);
            UCHAR *out = maybe(in, a);
            dfz_fill(a, sizeof(a));
            st = (dfz_w("BCryptFinishHash", h, NULL), BCryptFinishHash(h, out, n, 0));
            dfz_rec("finish h%d %u = %lx", dfz_h(h), n, st);
            dfz_buf("digest", out, n);
            break; }
        case 9: { /* duplicate a hash */
            void *h = pick_h(in, 1);
            uint32_t d = (s + 1) % NS, on = dfz_len(in, 0, sizeof(hobj[0]));
            UCHAR *obj = (dfz_u8(in) & 1) ? hobj[d] : NULL;
            if (hashes[d] || !hashes[s]) break;
            if (!obj) on = 0;
            st = (dfz_w("BCryptDuplicateHash", h, NULL), BCryptDuplicateHash(h, &hashes[d], obj, on, 0));
            if (st) hashes[d] = NULL;
            dfz_rec("duphash h%d obj %u = %lx h%d", dfz_h(h), on, st, dfz_h(hashes[d]));
            break; }
        case 10: { /* destroy a hash */
            if (!hashes[s]) break;
            st = (dfz_w("BCryptDestroyHash", hashes[s], NULL), BCryptDestroyHash(hashes[s]));
            dfz_rec("destroyhash h%d = %lx", dfz_h(hashes[s]), st);
            dfz_hclose(hashes[s]);
            hashes[s] = NULL;
            break; }
        case 11: { /* one-shot hash */
            void *alg = pick_h(in, 0);
            uint32_t sn = dfz_len(in, 16, 128), n = dfz_len(in, 64, sizeof(b)), on = dfz_len(in, 32, 128);
            dfz_head(in, b, n, 48);
            dfz_head(in, c, sn, 32);
            dfz_fill(a, sizeof(a));
            UCHAR *sec = (dfz_u8(in) & 1) ? c : NULL;
            st = (dfz_w("BCryptHash", alg, NULL), BCryptHash(alg, sec, sn, b, n, a, on));
            dfz_rec("%sbhash h%d sec %u in %u out %u = %lx", sec && !hmac_alg(alg) ? "nohmac " : "", dfz_h(alg), sn, n,
                    on, st);
            dfz_buf("digest", a, on);
            break; }
        case 12: { /* PBKDF2 */
            void *alg = pick_h(in, 0);
            uint32_t pn = dfz_len(in, 8, 64), sn = dfz_len(in, 16, 64), dn = dfz_len(in, 32, 200);
            ULONGLONG it = dfz_pick(in, 4);
            dfz_bytes(in, b, pn); dfz_bytes(in, c, sn);
            dfz_fill(a, sizeof(a));
            st = (dfz_w("BCryptDeriveKeyPBKDF2", alg, NULL), BCryptDeriveKeyPBKDF2(alg, b, pn, (dfz_u8(in) & 7) ? c : NULL, sn, it, a, dn, 0));
            dfz_rec("pbkdf2 h%d pwd %u salt %u it %llu dk %u = %lx", dfz_h(alg), pn, sn, it, dn, st);
            dfz_buf("dk", a, dn);
            break; }
        case 13: { /* CAPI derivation */
            void *h = pick_h(in, 1), *alg = (dfz_u8(in) & 1) ? pick_h(in, 0) : NULL;
            uint32_t n = dfz_len(in, 32, 200);
            dfz_fill(a, sizeof(a));
            st = (dfz_w("BCryptDeriveKeyCapi", h, alg), BCryptDeriveKeyCapi(h, alg, a, n, 0));
            dfz_rec("capi h%d h%d %u = %lx", dfz_h(h), dfz_h(alg), n, st);
            dfz_buf("key", a, n);
            break; }
        case 14: { /* a symmetric key */
            void *alg = pick_h(in, 0);
            uint32_t sn = dfz_u8(in) < 200 ? 16 + 8 * dfz_pick(in, 3) : dfz_len(in, 16, 64);
            uint32_t on = dfz_len(in, 0, sizeof(kobj[0]));
            UCHAR *obj = (dfz_u8(in) & 3) == 3 ? kobj[s] : NULL;
            if (keys[s]) break;
            dfz_bytes(in, b, sn);
            if (!obj) on = 0;
            st = (dfz_w("BCryptGenerateSymmetricKey", alg, NULL), BCryptGenerateSymmetricKey(alg, &keys[s], obj, on, b, sn, 0));
            if (st) keys[s] = NULL;
            keyrand[s] = 0;
            dfz_rec("symkey %d alg h%d sec %u obj %u = %lx h%d", s, dfz_h(alg), sn, on, st, dfz_h(keys[s]));
            break; }
        case 15: case 16: { /* encrypt / decrypt */
            void *k;
            uint32_t n = dfz_len(in, 16 * (1 + dfz_pick(in, 3)), 256), ivn = dfz_len(in, 16, 32);
            uint32_t on = dfz_len(in, n + 16, sizeof(a)), m = dfz_u8(in);
            ULONG flags = (m & 3) == 1 ? BCRYPT_BLOCK_PADDING : (m & 3) == 2 ? dfz_u32(in) & 0xff : 0;
            BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO ai;
            UCHAR nonce[16], tag[32], aad[16], iv[32];
            UCHAR *ivp = (m & 4) ? NULL : iv, *outp = (m & 8) ? NULL : a;
            int auth = (m & 0x30) == 0x10 || (m & 0x30) == 0x20;
            int rnd = 0;
            ensure(in, 2);
            k = pick_h(in, 2);
            for (i = 0; i < NS; i++) if (keys[i] == k && keyrand[i]) rnd = 1;
            dfz_head(in, b, n, 64);
            dfz_bytes(in, iv, ivn);
            if (auth)
            {
                BCRYPT_INIT_AUTH_MODE_INFO(ai);
                dfz_head(in, nonce, sizeof(nonce), 12); dfz_bytes(in, aad, 16);
                ai.pbNonce = nonce; ai.cbNonce = (m & 0x40) ? 12 : dfz_len(in, 12, 16);
                ai.pbAuthData = (m & 0x80) ? aad : NULL; ai.cbAuthData = ai.pbAuthData ? 16 : 0;
                ai.pbTag = tag; ai.cbTag = dfz_len(in, 16, 32);
                dfz_fill(tag, sizeof(tag));
                if (op == 16) dfz_bytes(in, tag, 16);
                if ((m & 0x30) == 0x20) ai.dwInfoVersion = dfz_u8(in);
            }
            dfz_fill(a, sizeof(a)); got = 0xcccccccc;
            if (op == 15)
                st = (dfz_w("BCryptEncrypt", k, NULL), BCryptEncrypt(k, b, n, auth ? &ai : NULL, ivp, ivp ? ivn : 0, outp, outp ? on : 0, &got, flags));
            else
                st = (dfz_w("BCryptDecrypt", k, NULL), BCryptDecrypt(k, b, n, auth ? &ai : NULL, ivp, ivp ? ivn : 0, outp, outp ? on : 0, &got, flags));
            /* the auth info's checked fields (version, nonce and tag lengths) and the key's chaining mode (read
             * after the call) are in the record: they decide which argument check answers */
            {
                WCHAR mode[40] = { 0 };
                ULONG ml = 0;
                const char *mc = "-";
                if (k && !(dfz_w("BCryptGetProperty", k, NULL), BCryptGetProperty(k, L"ChainingMode", (UCHAR *)mode, sizeof(mode) - 2, &ml, 0)))
                    mc = !wcscmp(mode, L"ChainingModeECB") ? "ECB" : !wcscmp(mode, L"ChainingModeCBC") ? "CBC" :
                         !wcscmp(mode, L"ChainingModeCFB") ? "CFB" : !wcscmp(mode, L"ChainingModeGCM") ? "GCM" :
                         !wcscmp(mode, L"ChainingModeCCM") ? "CCM" : "other";
                dfz_rec("%s h%d m%s in %u iv%s %u out%s %u fl %lx auth %d v%lu n%lu t%lu = %lx got=%lx",
                        op == 15 ? "enc" : "dec", dfz_h(k), mc, n, ivp ? "" : "-null", ivp ? ivn : 0,
                        outp ? "" : "-null", outp ? on : 0, flags, auth, auth ? ai.dwInfoVersion : 0,
                        auth ? ai.cbNonce : 0, auth ? ai.cbTag : 0, st, got);
            }
            if (rnd) break;
            dfz_buf("out", outp, outp ? on : 0);
            dfz_buf("iv", ivp, ivp ? ivn : 0);
            if (auth) dfz_buf("tag", tag, sizeof(tag));
            break; }
        case 17: { /* export */
            void *k;
            uint32_t bi = dfz_pick(in, 6), on = dfz_len(in, 44, sizeof(blob));
            UCHAR *outp = (dfz_u8(in) & 3) ? blob : NULL;
            int rnd = 0;
            ensure(in, 2);
            k = pick_h(in, 2);
            for (i = 0; i < NS; i++) if (keys[i] == k && keyrand[i]) rnd = 1;
            dfz_fill(blob, sizeof(blob)); got = 0xcccccccc;
            st = (dfz_w("BCryptExportKey", k, NULL), BCryptExportKey(k, NULL, BLOBT[bi], outp, outp ? on : 0, &got, 0));
            dfz_rec("export h%d %ls %u = %lx got=%lx", dfz_h(k), BLOBT[bi], outp ? on : 0, st, got);
            /* the opaque blob is the implementation's own layout: its length is compared, not its bytes */
            if (!rnd && bi != 1) dfz_buf("blob", outp, outp ? on : 0);
            bloblen = !st && outp && got <= sizeof(blob) ? got : 0;
            break; }
        case 18: { /* import (the last exported blob, maybe damaged, or random bytes) */
            void *alg = pick_h(in, 0);
            uint32_t bi = dfz_pick(in, 3), n = bloblen, on = dfz_len(in, 0, sizeof(kobj[0])), m = dfz_u8(in);
            UCHAR *obj = (m & 1) ? kobj[s] : NULL;
            if (keys[s]) break;
            if (!n || (m & 6) == 6) { n = dfz_len(in, 44, 128); dfz_bytes(in, blob, n); }
            else if ((m & 6) == 4) { uint32_t at = dfz_u8(in) % n; blob[at] ^= dfz_u8(in) | 1; }
            else if ((m & 6) == 2) n = dfz_len(in, n, n + 8 < sizeof(blob) ? n + 8 : sizeof(blob));
            if (!obj) on = 0;
            st = (dfz_w("BCryptImportKey", alg, NULL), BCryptImportKey(alg, NULL, BLOBT[bi], &keys[s], obj, on, blob, n, 0));
            if (st) keys[s] = NULL;
            keyrand[s] = 0;
            dfz_rec("import %d alg h%d %ls in %u obj %u = %lx h%d", s, dfz_h(alg), BLOBT[bi], n, on, st,
                    dfz_h(keys[s]));
            break; }
        case 19: { /* duplicate / destroy a key */
            if (!keys[s]) break;
            if (dfz_u8(in) & 1)
            {
                uint32_t d = (s + 1) % NS, on = dfz_len(in, 0, sizeof(kobj[0]));
                UCHAR *obj = (dfz_u8(in) & 1) ? kobj[d] : NULL;
                if (keys[d]) break;
                if (!obj) on = 0;
                st = (dfz_w("BCryptDuplicateKey", keys[s], NULL), BCryptDuplicateKey(keys[s], &keys[d], obj, on, 0));
                if (st) keys[d] = NULL;
                keyrand[d] = keyrand[s];
                dfz_rec("dupkey h%d obj %u = %lx h%d", dfz_h(keys[s]), on, st, dfz_h(keys[d]));
            }
            else
            {
                st = (dfz_w("BCryptDestroyKey", keys[s], NULL), BCryptDestroyKey(keys[s]));
                dfz_rec("destroykey h%d = %lx", dfz_h(keys[s]), st);
                dfz_hclose(keys[s]);
                keys[s] = NULL;
            }
            break; }
        case 20: { /* generate a key pair (random: its outputs are lengths only) */
            void *alg = pick_h(in, 0);
            static const ULONG BITS[] = { 512, 1024, 512, 256, 384, 0, 1000, 521 }; /* no 2048+: slow generation */
            ULONG bits = BITS[dfz_pick(in, 8)];
            WCHAR name[32] = { 0 };
            if (keys[s]) break;
            /* asymmetric providers only: Wine's BCryptGenerateKeyPair accepts an AES handle, and its
             * BCryptEncrypt on that key then hangs on an uninitialised critical section (both arms; Wine bug) */
            if ((dfz_w("BCryptGetProperty", alg, NULL), BCryptGetProperty(alg, L"AlgorithmName", (UCHAR *)name, sizeof(name) - 2, &got, 0)) ||
                (wcsncmp(name, L"RSA", 3) && wcsncmp(name, L"EC", 2) && wcsncmp(name, L"DSA", 3)))
                bits = 0x7fffffff;
            if (bits == 0x7fffffff) { dfz_rec("genpair skipped"); break; }
            st = (dfz_w("BCryptGenerateKeyPair", alg, NULL), BCryptGenerateKeyPair(alg, &keys[s], bits, 0));
            if (st) keys[s] = NULL;
            keyrand[s] = 1;
            dfz_rec("genpair %d alg h%d %lu = %lx h%d", s, dfz_h(alg), bits, st, dfz_h(keys[s]));
            if (!st && (dfz_u8(in) & 3))
            {
                st = (dfz_w("BCryptFinalizeKeyPair", keys[s], NULL), BCryptFinalizeKeyPair(keys[s], 0));
                dfz_rec("finalize = %lx", st);
            }
            break; }
        case 21: { /* close a provider */
            int live = 0;
            for (i = 0; i < NS; i++) live |= hashes[i] || keys[i];
            if (!algs[s] || live) break; /* closing under live objects is undefined on Windows */
            st = (dfz_w("BCryptCloseAlgorithmProvider", algs[s], NULL), BCryptCloseAlgorithmProvider(algs[s], 0));
            dfz_rec("close h%d = %lx", dfz_h(algs[s]), st);
            dfz_hclose(algs[s]);
            algs[s] = NULL;
            break; }
        }
    }
    for (i = 0; i < NS; i++)
    {
        if (hashes[i]) dfz_rec("end destroyhash %lx", (dfz_w("BCryptDestroyHash", hashes[i], NULL), BCryptDestroyHash(hashes[i])));
        if (keys[i]) dfz_rec("end destroykey %lx", (dfz_w("BCryptDestroyKey", keys[i], NULL), BCryptDestroyKey(keys[i])));
    }
    for (i = 0; i < NS; i++)
        if (algs[i]) dfz_rec("end close %lx", (dfz_w("BCryptCloseAlgorithmProvider", algs[i], NULL), BCryptCloseAlgorithmProvider(algs[i], 0)));
}
