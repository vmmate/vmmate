/* bcrypt probe (scripts/module-harness.py test bcrypt --crate vmmate-bcrypt
 * --probe tests/engine/bcryptprobe.c --libs bcrypt): bcrypt's answers for hashes, HMAC, PBKDF2,
 * AES (ECB, CBC with chaining and padding, CFB8, GCM), key blobs and wrap, properties, error codes
 * and Wine-only algorithms, IV lengths (BC1), asymmetric verify (RSA PKCS#1/PSS, ECDSA P-256/P-384
 * on public blobs), printed as text so a run on Wine's bcrypt and runs on vmmate's (default,
 * kill switches, verify mode) compare line for line. Built for aarch64, x86-64 (ARM64EC on a
 * native engine) and i386. The last line names the Rust build that served, or "impl=wine".
 *
 * `bcryptprobe.exe bench [seconds]` instead prints throughput of the hot paths (MB/s, ops/s):
 * the CPU before/after numbers of docs/designs/crypto-bcrypt.md. */
#define _WIN32_WINNT 0x0A00 /* BCryptHash, pseudo-handles */
#include <windows.h>
#include <bcrypt.h>
#ifndef BCRYPT_SHA256_ALG_HANDLE
#define BCRYPT_RNG_ALG_HANDLE ((BCRYPT_ALG_HANDLE)0x00000081)
#define BCRYPT_SHA256_ALG_HANDLE ((BCRYPT_ALG_HANDLE)0x00000041)
#define BCRYPT_HMAC_SHA256_ALG_HANDLE ((BCRYPT_ALG_HANDLE)0x000000b1)
#endif
#include <stdio.h>
#include <string.h>
#include <stdlib.h>

#ifndef STATUS_AUTH_TAG_MISMATCH
#define STATUS_AUTH_TAG_MISMATCH ((NTSTATUS)0xC000A002)
#endif

static void hex(const char *tag, const UCHAR *p, ULONG n)
{
    ULONG i;
    printf("%s ", tag);
    for (i = 0; i < n; i++) printf("%02x", p[i]);
    printf("\n");
}

static void st(const char *tag, NTSTATUS s)
{
    printf("%s %08lx\n", tag, (unsigned long)s);
}

static UCHAR data[4096];

static void hashes(void)
{
    static const WCHAR *algs[] = {L"MD5", L"SHA1", L"SHA256", L"SHA384", L"SHA512"};
    static const ULONG lens[] = {0, 1, 3, 55, 56, 63, 64, 65, 111, 112, 127, 128, 129, 1000, 4096};
    UCHAR out[64], out2[64];
    char tag[64];
    unsigned a, l;
    for (a = 0; a < 5; a++)
    {
        BCRYPT_ALG_HANDLE alg = NULL, hmac = NULL;
        BCRYPT_HASH_HANDLE h = NULL, h2 = NULL;
        ULONG hl = 0, ol = 0, got = 0;
        NTSTATUS s = BCryptOpenAlgorithmProvider(&alg, algs[a], NULL, 0);
        snprintf(tag, sizeof(tag), "open %ls", algs[a]);
        st(tag, s);
        if (s) continue;
        BCryptOpenAlgorithmProvider(&hmac, algs[a], MS_PRIMITIVE_PROVIDER, BCRYPT_ALG_HANDLE_HMAC_FLAG);
        st("  len", BCryptGetProperty(alg, BCRYPT_HASH_LENGTH, (UCHAR *)&hl, sizeof(hl), &got, 0));
        printf("  hashlen %lu size %lu\n", hl, got);
        st("  objlen", BCryptGetProperty(alg, BCRYPT_OBJECT_LENGTH, (UCHAR *)&ol, sizeof(ol), &got, 0));
        printf("  objlen %lu\n", ol);
        for (l = 0; l < sizeof(lens) / sizeof(lens[0]); l++)
        {
            snprintf(tag, sizeof(tag), "  %ls(%lu)", algs[a], lens[l]);
            memset(out, 0, sizeof(out));
            BCryptHash(alg, NULL, 0, data, lens[l], out, hl);
            hex(tag, out, hl);
            snprintf(tag, sizeof(tag), "  hmac-%ls(%lu)", algs[a], lens[l]);
            BCryptHash(hmac, data + 7, lens[l] % 200, data, lens[l], out, hl);
            hex(tag, out, hl);
        }
        /* incremental in odd pieces, duplicate mid-way, reusable */
        st("  create", BCryptCreateHash(hmac, &h, NULL, 0, (UCHAR *)"key", 3, BCRYPT_HASH_REUSABLE_FLAG));
        BCryptHashData(h, data, 13, 0);
        st("  dup", BCryptDuplicateHash(h, &h2, NULL, 0, 0));
        BCryptHashData(h, data + 13, 300, 0);
        st("  finish", BCryptFinishHash(h, out, hl, 0));
        hex("  inc", out, hl);
        BCryptHashData(h, data, 313, 0);
        BCryptFinishHash(h, out2, hl, 0);
        printf("  reuse-same %d\n", !memcmp(out, out2, hl));
        BCryptHashData(h2, data + 13, 300, 0);
        BCryptFinishHash(h2, out2, hl, 0);
        printf("  dup-same %d\n", !memcmp(out, out2, hl));
        st("  finish-badlen", BCryptFinishHash(h2, out2, hl - 1, 0));
        st("  hash-badlen", BCryptHash(alg, NULL, 0, data, 3, out, hl + 1));
        st("  hashdata-null", BCryptHashData(h2, NULL, 5, 0));
        st("  destroy", BCryptDestroyHash(h2));
        st("  destroy", BCryptDestroyHash(h));
        st("  close", BCryptCloseAlgorithmProvider(hmac, 0));
        st("  close", BCryptCloseAlgorithmProvider(alg, 0));
    }
    {
        UCHAR o[32];
        st("pseudo sha256", BCryptHash(BCRYPT_SHA256_ALG_HANDLE, NULL, 0, (UCHAR *)"abc", 3, o, 32));
        hex("  =", o, 32);
        st("pseudo hmac-sha256", BCryptHash(BCRYPT_HMAC_SHA256_ALG_HANDLE, (UCHAR *)"Jefe", 4,
                                            (UCHAR *)"what do ya want for nothing?", 28, o, 32));
        hex("  =", o, 32);
        st("close pseudo", BCryptCloseAlgorithmProvider(BCRYPT_SHA256_ALG_HANDLE, 0));
    }
}

static void pbkdf2(void)
{
    BCRYPT_ALG_HANDLE alg;
    UCHAR dk[100];
    static const ULONG iters[] = {1, 2, 1000, 4096};
    static const WCHAR *algs[] = {L"SHA1", L"SHA256", L"SHA512"};
    unsigned a, i;
    for (a = 0; a < 3; a++)
    {
        BCryptOpenAlgorithmProvider(&alg, algs[a], NULL, BCRYPT_ALG_HANDLE_HMAC_FLAG);
        for (i = 0; i < 4; i++)
        {
            char tag[64];
            snprintf(tag, sizeof(tag), "pbkdf2 %ls %lu", algs[a], iters[i]);
            st(tag, BCryptDeriveKeyPBKDF2(alg, (UCHAR *)"password", 8, (UCHAR *)"salt", 4, iters[i], dk, 100, 0));
            hex("  =", dk, 100);
        }
        st("pbkdf2 0 iter", BCryptDeriveKeyPBKDF2(alg, (UCHAR *)"p", 1, (UCHAR *)"s", 1, 0, dk, 16, 0));
        st("pbkdf2 0 len", BCryptDeriveKeyPBKDF2(alg, (UCHAR *)"p", 1, (UCHAR *)"s", 1, 1, dk, 0, 0));
        BCryptCloseAlgorithmProvider(alg, 0);
    }
}

static void aes_mode(BCRYPT_ALG_HANDLE alg, const WCHAR *mode, ULONG keylen)
{
    BCRYPT_KEY_HANDLE key = NULL;
    UCHAR iv[16], ct[600], pt[600];
    ULONG r = 0, i;
    char tag[96];
    NTSTATUS s;
    snprintf(tag, sizeof(tag), "aes %ls k%lu", mode, keylen * 8);
    st(tag, BCryptSetProperty(alg, BCRYPT_CHAINING_MODE, (UCHAR *)mode, (lstrlenW(mode) + 1) * 2, 0));
    s = BCryptGenerateSymmetricKey(alg, &key, NULL, 0, data + 100, keylen, 0);
    st("  genkey", s);
    if (s) return;
    if (!lstrcmpW(mode, BCRYPT_CHAIN_MODE_GCM))
    {
        BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO info;
        UCHAR tag16[16];
        /* 192 and 208: eight blocks then a four-block group (then one block): ARM64EC's ghash8_lean then ghash4 */
        ULONG lens[] = {0, 1, 16, 17, 64, 100, 513, 192, 208};
        for (i = 0; i < sizeof(lens) / sizeof(lens[0]); i++)
        {
            BCRYPT_INIT_AUTH_MODE_INFO(info);
            info.pbNonce = data + 200; info.cbNonce = 12;
            info.pbAuthData = data + 300; info.cbAuthData = i * 7;
            info.pbTag = tag16; info.cbTag = 16;
            s = BCryptEncrypt(key, data, lens[i], &info, NULL, 0, ct, sizeof(ct), &r, 0);
            snprintf(tag, sizeof(tag), "  gcm enc %lu", lens[i]);
            st(tag, s);
            hex("  ct", ct, r);
            hex("  tag", tag16, 16);
            s = BCryptDecrypt(key, ct, lens[i], &info, NULL, 0, pt, sizeof(pt), &r, 0);
            printf("  gcm dec %08lx same %d\n", (unsigned long)s, !memcmp(pt, data, lens[i]));
            tag16[0] ^= 1;
            s = BCryptDecrypt(key, ct, lens[i], &info, NULL, 0, pt, sizeof(pt), &r, 0);
            printf("  gcm badtag %d\n", s == STATUS_AUTH_TAG_MISMATCH);
        }
        info.cbTag = 11;
        st("  gcm tag11", BCryptEncrypt(key, data, 16, &info, NULL, 0, ct, sizeof(ct), &r, 0));
        st("  gcm null-info", BCryptEncrypt(key, data, 16, NULL, NULL, 0, ct, sizeof(ct), &r, 0));
        info.cbTag = 16;
        st("  gcm padding", BCryptEncrypt(key, data, 16, &info, NULL, 0, ct, sizeof(ct), &r, BCRYPT_BLOCK_PADDING));
        BCryptDestroyKey(key);
        return;
    }
    for (i = 0; i <= 40; i += 5)
    {
        /* padded round trip of i bytes */
        memcpy(iv, data + 50, 16);
        s = BCryptEncrypt(key, data, i, NULL, !lstrcmpW(mode, BCRYPT_CHAIN_MODE_ECB) ? NULL : iv, 16, ct, sizeof(ct), &r, BCRYPT_BLOCK_PADDING);
        snprintf(tag, sizeof(tag), "  pad enc %lu", i);
        st(tag, s);
        hex("  ct", ct, r);
        hex("  iv", iv, 16);
        memcpy(iv, data + 50, 16);
        s = BCryptDecrypt(key, ct, r, NULL, !lstrcmpW(mode, BCRYPT_CHAIN_MODE_ECB) ? NULL : iv, 16, pt, sizeof(pt), &r, BCRYPT_BLOCK_PADDING);
        printf("  pad dec %08lx len %lu same %d\n", (unsigned long)s, r, !memcmp(pt, data, i));
    }
    /* chaining across calls: 3 calls without an IV after one with it */
    memcpy(iv, data + 60, 16);
    s = BCryptEncrypt(key, data, 64, NULL, !lstrcmpW(mode, BCRYPT_CHAIN_MODE_ECB) ? NULL : iv, 16, ct, 64, &r, 0);
    st("  chain0", s);
    for (i = 1; i < 4; i++)
    {
        s = BCryptEncrypt(key, data + 64 * i, 64, NULL, NULL, 0, ct + 64 * i, 64, &r, 0);
        st("  chain", s);
    }
    hex("  chained", ct, 256);
    st("  size15", BCryptEncrypt(key, data, 15, NULL, NULL, 0, ct, 64, &r, 0));
    st("  small-out", BCryptEncrypt(key, data, 32, NULL, NULL, 0, ct, 16, &r, 0));
    st("  null-out", BCryptEncrypt(key, data, 32, NULL, NULL, 0, NULL, 0, &r, 0));
    printf("  null-out len %lu\n", r);
    if (!lstrcmpW(mode, BCRYPT_CHAIN_MODE_ECB))
        st("  ecb-iv", BCryptEncrypt(key, data, 16, NULL, iv, 16, ct, 16, &r, 0));
    /* bad padding */
    memset(ct, 0x55, 32);
    s = BCryptDecrypt(key, ct, 32, NULL, NULL, 0, pt, sizeof(pt), &r, BCRYPT_BLOCK_PADDING);
    printf("  badpad %s\n", s ? "err" : "ok");
    BCryptDestroyKey(key);
}

static void aes(void)
{
    BCRYPT_ALG_HANDLE alg = NULL;
    BCRYPT_KEY_HANDLE key = NULL, key2 = NULL, kek = NULL;
    UCHAR blob[128], buf[64], ct[64], ct2[64];
    ULONG got = 0, size = 0, r = 0, v[3];
    WCHAR mode[32];
    NTSTATUS s = BCryptOpenAlgorithmProvider(&alg, BCRYPT_AES_ALGORITHM, NULL, 0);
    st("open AES", s);
    if (s) return;
    st("  blocklen", BCryptGetProperty(alg, BCRYPT_BLOCK_LENGTH, (UCHAR *)&got, 4, &size, 0));
    printf("  = %lu\n", got);
    st("  mode", BCryptGetProperty(alg, BCRYPT_CHAINING_MODE, (UCHAR *)mode, sizeof(mode), &size, 0));
    printf("  = %ls %lu\n", mode, size);
    st("  keylens", BCryptGetProperty(alg, BCRYPT_KEY_LENGTHS, (UCHAR *)v, sizeof(v), &size, 0));
    printf("  = %lu %lu %lu\n", v[0], v[1], v[2]);
    st("  taglen-cbc", BCryptGetProperty(alg, BCRYPT_AUTH_TAG_LENGTH, (UCHAR *)v, sizeof(v), &size, 0));
    st("  ccm", BCryptSetProperty(alg, BCRYPT_CHAINING_MODE, (UCHAR *)BCRYPT_CHAIN_MODE_CCM, sizeof(BCRYPT_CHAIN_MODE_CCM), 0));
    st("  key17", BCryptGenerateSymmetricKey(alg, &key, NULL, 0, data, 17, 0));
    {
        static const WCHAR *modes[] = {BCRYPT_CHAIN_MODE_CBC, BCRYPT_CHAIN_MODE_ECB, BCRYPT_CHAIN_MODE_CFB, BCRYPT_CHAIN_MODE_GCM};
        static const ULONG keys[] = {16, 24, 32};
        unsigned m, k;
        for (m = 0; m < 4; m++)
            for (k = 0; k < 3; k++)
            {
                if (m == 3 && k == 1) continue; /* AES-192-GCM: Wine has none */
                aes_mode(alg, modes[m], keys[k]);
            }
    }
    BCryptSetProperty(alg, BCRYPT_CHAINING_MODE, (UCHAR *)BCRYPT_CHAIN_MODE_CBC, sizeof(BCRYPT_CHAIN_MODE_CBC), 0);
    /* blobs */
    st("genkey", BCryptGenerateSymmetricKey(alg, &key, NULL, 0, data + 5, 16, 0));
    st("  strength", BCryptGetProperty(key, BCRYPT_KEY_STRENGTH, (UCHAR *)&got, 4, &size, 0));
    printf("  = %lu\n", got);
    st("  export", BCryptExportKey(key, NULL, BCRYPT_KEY_DATA_BLOB, blob, sizeof(blob), &size, 0));
    hex("  blob", blob, size);
    st("  export-small", BCryptExportKey(key, NULL, BCRYPT_KEY_DATA_BLOB, blob, 10, &size, 0));
    st("  export-opaque", BCryptExportKey(key, NULL, BCRYPT_OPAQUE_KEY_BLOB, blob, sizeof(blob), &size, 0));
    printf("  opaque len %lu\n", size);
    st("  import-opaque", BCryptImportKey(alg, NULL, BCRYPT_OPAQUE_KEY_BLOB, &key2, NULL, 0, blob, size, 0));
    memset(buf, 0, 16);
    BCryptEncrypt(key, data, 32, NULL, buf, 16, ct, 32, &r, 0);
    memset(buf, 0, 16);
    BCryptEncrypt(key2, data, 32, NULL, buf, 16, ct2, 32, &r, 0);
    printf("  opaque same %d\n", !memcmp(ct, ct2, 32));
    BCryptDestroyKey(key2);
    st("  dupkey", BCryptDuplicateKey(key, &key2, NULL, 0, 0));
    memset(buf, 0, 16);
    BCryptEncrypt(key2, data, 32, NULL, buf, 16, ct2, 32, &r, 0);
    printf("  dup same %d\n", !memcmp(ct, ct2, 32));
    BCryptDestroyKey(key2);
    st("kek", BCryptGenerateSymmetricKey(alg, &kek, NULL, 0, data + 40, 32, 0));
    st("  wrap", BCryptExportKey(key, kek, BCRYPT_AES_WRAP_KEY_BLOB, blob, sizeof(blob), &size, 0));
    hex("  wrapped", blob, size);
    st("  unwrap", BCryptImportKey(alg, kek, BCRYPT_AES_WRAP_KEY_BLOB, &key2, NULL, 0, blob, size, 0));
    memset(buf, 0, 16);
    BCryptEncrypt(key2, data, 32, NULL, buf, 16, ct2, 32, &r, 0);
    printf("  unwrap same %d\n", !memcmp(ct, ct2, 32));
    BCryptDestroyKey(key2);
    blob[3] ^= 1;
    st("  unwrap-bad", BCryptImportKey(alg, kek, BCRYPT_AES_WRAP_KEY_BLOB, &key2, NULL, 0, blob, size, 0));
    st("  sign-sym", BCryptSignHash(key, NULL, data, 32, buf, 64, &r, 0));
    st("  verify-sym", BCryptVerifySignature(key, NULL, data, 32, buf, 64, 0));
    st("  destroy", BCryptDestroyKey(key));
    st("  destroy", BCryptDestroyKey(kek));
    st("  close", BCryptCloseAlgorithmProvider(alg, 0));
}

/* BC1: IVs that are not one block, and no IV on a fresh key, for AES CBC/CFB and 3DES CBC, both
 * directions. Windows answers STATUS_INVALID_PARAMETER for a wrong length and starts from a zero vector without
 * one; Wine's builtin before the BC1 lane patch overflowed nettle's CFB8 stack buffers or hung here. */
static void ivlen(void)
{
    static const WCHAR *algs[] = { BCRYPT_AES_ALGORITHM, BCRYPT_AES_ALGORITHM, BCRYPT_3DES_ALGORITHM };
    static const WCHAR *modes[] = { BCRYPT_CHAIN_MODE_CBC, BCRYPT_CHAIN_MODE_CFB, BCRYPT_CHAIN_MODE_CBC };
    static const ULONG lens[] = { 0, 1, 7, 8, 9, 15, 17, 32 };
    unsigned a, i, d;
    for (a = 0; a < 3; a++)
    {
        BCRYPT_ALG_HANDLE alg = NULL;
        BCRYPT_KEY_HANDLE key = NULL;
        UCHAR iv[32], ct[64], pt[64];
        ULONG r, keylen = a == 2 ? 24 : 16, blk = a == 2 ? 8 : 16;
        char tag[64];
        NTSTATUS s = BCryptOpenAlgorithmProvider(&alg, algs[a], NULL, 0);
        snprintf(tag, sizeof(tag), "ivlen %ls %ls", algs[a], modes[a]);
        st(tag, s);
        if (s) continue;
        st("  mode", BCryptSetProperty(alg, BCRYPT_CHAINING_MODE, (UCHAR *)modes[a], (lstrlenW(modes[a]) + 1) * 2, 0));
        for (d = 0; d < 2; d++)
        {
            /* no IV on a fresh key */
            s = BCryptGenerateSymmetricKey(alg, &key, NULL, 0, data + 100, keylen, 0);
            if (s) { st("  genkey", s); break; }
            r = 0;
            s = d ? BCryptDecrypt(key, data, 32, NULL, NULL, 0, pt, sizeof(pt), &r, 0)
                  : BCryptEncrypt(key, data, 32, NULL, NULL, 0, ct, sizeof(ct), &r, 0);
            snprintf(tag, sizeof(tag), "  %s noiv", d ? "dec" : "enc");
            st(tag, s);
            hex("  out", d ? pt : ct, s ? 0 : r);
            BCryptDestroyKey(key);
            s = BCryptGenerateSymmetricKey(alg, &key, NULL, 0, data + 100, keylen, 0);
            if (s) break;
            for (i = 0; i < sizeof(lens) / sizeof(lens[0]); i++)
            {
                if (lens[i] == blk) continue;
                memset(iv, 0, sizeof(iv));
                r = 0;
                s = d ? BCryptDecrypt(key, data, 32, NULL, iv, lens[i], pt, sizeof(pt), &r, 0)
                      : BCryptEncrypt(key, data, 32, NULL, iv, lens[i], ct, sizeof(ct), &r, 0);
                printf("  %s iv%lu %08lx len %lu\n", d ? "dec" : "enc", lens[i], (unsigned long)s, r);
            }
            BCryptDestroyKey(key);
        }
        BCryptCloseAlgorithmProvider(alg, 0);
    }
}

static void wine_only(void)
{
    BCRYPT_ALG_HANDLE alg = NULL;
    BCRYPT_KEY_HANDLE key = NULL;
    UCHAR out[64];
    ULONG r = 0;
    st("open RSA", BCryptOpenAlgorithmProvider(&alg, BCRYPT_RSA_ALGORITHM, NULL, 0));
    st("  genpair", BCryptGenerateKeyPair(alg, &key, 1024, 0));
    st("  finalize", BCryptFinalizeKeyPair(key, 0));
    st("  destroy", BCryptDestroyKey(key));
    BCryptCloseAlgorithmProvider(alg, 0);
    st("open RC4", BCryptOpenAlgorithmProvider(&alg, BCRYPT_RC4_ALGORITHM, NULL, 0));
    st("  genkey", BCryptGenerateSymmetricKey(alg, &key, NULL, 0, data, 16, 0));
    st("  enc", BCryptEncrypt(key, data, 16, NULL, NULL, 0, out, 16, &r, 0));
    hex("  ct", out, 16);
    BCryptDestroyKey(key);
    BCryptCloseAlgorithmProvider(alg, 0);
    st("open MD4", BCryptOpenAlgorithmProvider(&alg, BCRYPT_MD4_ALGORITHM, NULL, 0));
    st("  hash", BCryptHash(alg, NULL, 0, (UCHAR *)"abc", 3, out, 16));
    hex("  =", out, 16);
    BCryptCloseAlgorithmProvider(alg, 0);
    st("open bogus", BCryptOpenAlgorithmProvider(&alg, L"NOPE", NULL, 0));
    st("rng null", BCryptGenRandom(NULL, out, 16, BCRYPT_USE_SYSTEM_PREFERRED_RNG));
    st("rng null noflag", BCryptGenRandom(NULL, out, 16, 0));
    st("rng pseudo", BCryptGenRandom(BCRYPT_RNG_ALG_HANDLE, out, 16, 0));
    st("rng sha", BCryptGenRandom(BCRYPT_SHA256_ALG_HANDLE, out, 16, 0));
    st("open RNG", BCryptOpenAlgorithmProvider(&alg, BCRYPT_RNG_ALGORITHM, NULL, 0));
    st("  rng", BCryptGenRandom(alg, out, 64, 0));
    st("  rng0", BCryptGenRandom(alg, out, 0, 0));
    BCryptCloseAlgorithmProvider(alg, 0);
}

/* ---- asymmetric verify: keys made and signed by Wine (our RSA/ECDSA handles hand
 * key generation and signing to Wine), public blobs exported and imported again (ours in the rust
 * modes), then verified: statuses only, so the text is the same on every run. ---- */

#ifndef STATUS_INVALID_SIGNATURE
#define STATUS_INVALID_SIGNATURE ((NTSTATUS)0xC000A000)
#endif

static UCHAR pubblob[4096];

/* a key pair of `alg` (bits) and its public blob of `type` in pubblob; returns the blob length */
static ULONG make_pair(BCRYPT_ALG_HANDLE alg, ULONG bits, const WCHAR *type, BCRYPT_KEY_HANDLE *priv)
{
    ULONG len = 0;
    if (BCryptGenerateKeyPair(alg, priv, bits, 0) || BCryptFinalizeKeyPair(*priv, 0)) return 0;
    if (BCryptExportKey(*priv, NULL, type, pubblob, sizeof(pubblob), &len, 0)) return 0;
    return len;
}

static void flipped(const char *tag, BCRYPT_KEY_HANDLE k, void *pad, UCHAR *h, ULONG hl, UCHAR *s, ULONG sl,
                    ULONG flags)
{
    char t[96];
    ULONG at[] = {0, 1, 7, 8 * sl / 2, 8 * sl - 1};
    unsigned i;
    if (!sl) return;
    for (i = 0; i < 5; i++)
    {
        s[at[i] / 8] ^= 1 << (at[i] % 8);
        snprintf(t, sizeof(t), "%s sigbit%lu", tag, at[i]);
        st(t, BCryptVerifySignature(k, pad, h, hl, s, sl, flags));
        s[at[i] / 8] ^= 1 << (at[i] % 8);
    }
    h[0] ^= 0x80;
    snprintf(t, sizeof(t), "%s hashbit", tag);
    st(t, BCryptVerifySignature(k, pad, h, hl, s, sl, flags));
    h[0] ^= 0x80;
}

static void rsa_verify(const WCHAR *name, ULONG bits)
{
    BCRYPT_ALG_HANDLE alg = NULL;
    BCRYPT_KEY_HANDLE priv = NULL, pub = NULL, dup = NULL, ppss = NULL;
    BCRYPT_PKCS1_PADDING_INFO p1;
    BCRYPT_PSS_PADDING_INFO pss;
    UCHAR h[64], sig[1024], sig2[1024], out[1024], blob2[4096];
    ULONG len, sl = 0, sl2 = 0, r = 0, v = 0, n;
    static const WCHAR *hashes[] = {L"SHA1", L"SHA256", L"SHA384", L"SHA512", L"MD5"};
    static const ULONG hlens[] = {20, 32, 48, 64, 16};
    char tag[96];
    unsigned i;

    printf("rsa %ls %lu\n", name, bits);
    st("  open", BCryptOpenAlgorithmProvider(&alg, name, NULL, 0));
    if (!alg) return;
    len = make_pair(alg, bits, BCRYPT_RSAPUBLIC_BLOB, &priv);
    printf("  blob %lu\n", len);
    if (!len) return;
    st("  import", BCryptImportKeyPair(alg, NULL, BCRYPT_RSAPUBLIC_BLOB, &pub, pubblob, len, 0));
    /* PSS on a key of its own: a PSS verify switches Wine's GnuTLS key to RSA-PSS for good, after
     * which its PKCS#1 verify and encryption fail (Wine's bug; ours keep working). */
    st("  import pss", BCryptImportKeyPair(alg, NULL, BCRYPT_RSAPUBLIC_BLOB, &ppss, pubblob, len, 0));
    st("  strength", BCryptGetProperty(pub, BCRYPT_KEY_STRENGTH, (UCHAR *)&v, sizeof(v), &r, 0));
    printf("  = %lu %lu\n", v, r);
    st("  padschemes", BCryptGetProperty(pub, BCRYPT_PADDING_SCHEMES, (UCHAR *)&v, sizeof(v), &r, 0));
    st("  export", BCryptExportKey(pub, NULL, BCRYPT_RSAPUBLIC_BLOB, blob2, sizeof(blob2), &r, 0));
    printf("  export same %d\n", r == len && !memcmp(blob2, pubblob, len));
    st("  export priv", BCryptExportKey(pub, NULL, BCRYPT_RSAPRIVATE_BLOB, blob2, sizeof(blob2), &r, 0));
    /* signature length (F3; before any PSS sign: one breaks Wine's PKCS#1 sign on
     * that key): a valid signature with a leading zero byte, passed
     * without it (k - 1 bytes), and any signature with a zero byte in front (k + 1 bytes) */
    {
        unsigned t;
        NTSTATUS ss = 0;
        p1.pszAlgId = L"SHA256";
        for (t = 0; t < 4096; t++)
        {
            memset(h, 0x5a, sizeof(h));
            memcpy(h + 4, &t, sizeof(t));
            sl = 0;
            if ((ss = BCryptSignHash(priv, &p1, h, 32, sig, sizeof(sig), &sl, BCRYPT_PAD_PKCS1)) || !sl) break;
            if (!sig[0]) break;
        }
        st("  lead0 sign", ss);
        printf("  lead0 found %d\n", sl && !sig[0]);
        if (sl && !sig[0])
        {
            st("  lead0 full", BCryptVerifySignature(pub, &p1, h, 32, sig, sl, BCRYPT_PAD_PKCS1));
            /* sig + 1, k - 1 bytes: Windows' SymCrypt accepts it (cbSignature <= k) and so do we,
             * Wine wants k bytes: covered by the host test rsa_short_signature_as_symcrypt, not
             * compared here */
        }
        if (sl)
        {
            sig2[0] = 0;
            memcpy(sig2 + 1, sig, sl);
            st("  k+1 zero lead", BCryptVerifySignature(pub, &p1, h, 32, sig2, sl + 1, BCRYPT_PAD_PKCS1));
        }
    }
    for (i = 0; i < 5; i++)
    {
        memset(h, 0x30 + i, sizeof(h));
        p1.pszAlgId = hashes[i];
        snprintf(tag, sizeof(tag), "  pkcs1 %ls", hashes[i]);
        st(tag, BCryptSignHash(priv, &p1, h, hlens[i], sig, sizeof(sig), &sl, BCRYPT_PAD_PKCS1));
        st(tag, BCryptVerifySignature(pub, &p1, h, hlens[i], sig, sl, BCRYPT_PAD_PKCS1));
        flipped(tag, pub, &p1, h, hlens[i], sig, sl, BCRYPT_PAD_PKCS1);
        st("   short hash", BCryptVerifySignature(pub, &p1, h, hlens[i] - 1, sig, sl, BCRYPT_PAD_PKCS1));
        st("   short sig", BCryptVerifySignature(pub, &p1, h, hlens[i], sig, sl - 1, BCRYPT_PAD_PKCS1));
        p1.pszAlgId = hashes[(i + 1) % 5];
        st("   other alg", BCryptVerifySignature(pub, &p1, h, hlens[i], sig, sl, BCRYPT_PAD_PKCS1));
        if (i == 1 || i == 2)
        {
            pss.pszAlgId = hashes[i];
            pss.cbSalt = hlens[i];
            snprintf(tag, sizeof(tag), "  pss %ls", hashes[i]);
            st(tag, BCryptSignHash(priv, &pss, h, hlens[i], sig2, sizeof(sig2), &sl2, BCRYPT_PAD_PSS));
            st(tag, BCryptVerifySignature(ppss, &pss, h, hlens[i], sig2, sl2, BCRYPT_PAD_PSS));
            flipped(tag, ppss, &pss, h, hlens[i], sig2, sl2, BCRYPT_PAD_PSS);
            pss.cbSalt = hlens[i] - 1;
            st("   salt-1", BCryptVerifySignature(ppss, &pss, h, hlens[i], sig2, sl2, BCRYPT_PAD_PSS));
            pss.cbSalt = 0;
            st("   salt0", BCryptVerifySignature(ppss, &pss, h, hlens[i], sig2, sl2, BCRYPT_PAD_PSS));
            st("   as pkcs1", BCryptVerifySignature(ppss, &p1, h, hlens[i], sig2, sl2, BCRYPT_PAD_PKCS1));
            pss.pszAlgId = NULL;
            st("   null alg", BCryptVerifySignature(ppss, &pss, h, hlens[i], sig2, sl2, BCRYPT_PAD_PSS));
            st("   null pad", BCryptVerifySignature(pub, NULL, h, hlens[i], sig2, sl2, BCRYPT_PAD_PSS));
        }
    }
    /* the bare-hash form (TLS 1.0 MD5+SHA-1) */
    p1.pszAlgId = NULL;
    st("  raw36 sign", BCryptSignHash(priv, &p1, h, 36, sig, sizeof(sig), &sl, BCRYPT_PAD_PKCS1));
    st("  raw36", BCryptVerifySignature(pub, &p1, h, 36, sig, sl, BCRYPT_PAD_PKCS1));
    flipped("  raw36", pub, &p1, h, 36, sig, sl, BCRYPT_PAD_PKCS1);
    p1.pszAlgId = L"SHA1";
    st("  raw36 as sha1", BCryptVerifySignature(pub, &p1, h, 20, sig, sl, BCRYPT_PAD_PKCS1));
    p1.pszAlgId = L"AES";
    st("  alg AES", BCryptVerifySignature(pub, &p1, h, 20, sig, sl, BCRYPT_PAD_PKCS1));
    p1.pszAlgId = L"sha1";
    st("  alg sha1 lower", BCryptVerifySignature(pub, &p1, h, 20, sig, sl, BCRYPT_PAD_PKCS1));
    st("  no flags", BCryptVerifySignature(pub, &p1, h, 20, sig, sl, 0));
    st("  null pad", BCryptVerifySignature(pub, NULL, h, 20, sig, sl, BCRYPT_PAD_PKCS1));
    st("  null hash", BCryptVerifySignature(pub, &p1, NULL, 20, sig, sl, BCRYPT_PAD_PKCS1));
    st("  zero sig", BCryptVerifySignature(pub, &p1, h, 20, sig, 0, BCRYPT_PAD_PKCS1));
    /* s = n - 1 and s = n (>= n) */
    {
        BCRYPT_RSAKEY_BLOB *b = (BCRYPT_RSAKEY_BLOB *)pubblob;
        UCHAR *mod = pubblob + sizeof(*b) + b->cbPublicExp;
        p1.pszAlgId = L"SHA256";
        st("  s=n", BCryptVerifySignature(pub, &p1, h, 32, mod, b->cbModulus, BCRYPT_PAD_PKCS1));
    }
    /* RSA encryption with the public key (Wine's, on the shadow): status and length */
    st("  encrypt pkcs1", BCryptEncrypt(pub, h, 16, NULL, NULL, 0, out, sizeof(out), &r, BCRYPT_PAD_PKCS1));
    printf("  = %lu\n", r);
    st("  sign with pub", BCryptSignHash(pub, &p1, h, 32, sig, sizeof(sig), &sl, BCRYPT_PAD_PKCS1));
    st("  dup", BCryptDuplicateKey(pub, &dup, NULL, 0, 0));
    p1.pszAlgId = L"SHA256";
    memset(h, 0x31, sizeof(h));
    BCryptSignHash(priv, &p1, h, 32, sig, sizeof(sig), &sl, BCRYPT_PAD_PKCS1);
    st("  dup verify", BCryptVerifySignature(dup, &p1, h, 32, sig, sl, BCRYPT_PAD_PKCS1));
    st("  dup destroy", BCryptDestroyKey(dup));
    /* blob errors */
    n = len;
    st("  short blob", BCryptImportKeyPair(alg, NULL, BCRYPT_RSAPUBLIC_BLOB, &dup, pubblob, n - 1, 0));
    st("  hdr only", BCryptImportKeyPair(alg, NULL, BCRYPT_RSAPUBLIC_BLOB, &dup, pubblob, 20, 0));
    st("  generic", BCryptImportKeyPair(alg, NULL, BCRYPT_PUBLIC_KEY_BLOB, &dup, pubblob, n, 0));
    st("  generic verify", BCryptVerifySignature(dup, &p1, h, 32, sig, sl, BCRYPT_PAD_PKCS1));
    BCryptDestroyKey(dup);
    st("  as ecc", BCryptImportKeyPair(alg, NULL, BCRYPT_ECCPUBLIC_BLOB, &dup, pubblob, n, 0));
    /* the algorithm closed before the key: the key keeps working */
    BCryptCloseAlgorithmProvider(alg, 0);
    st("  after close", BCryptVerifySignature(pub, &p1, h, 32, sig, sl, BCRYPT_PAD_PKCS1));
    st("  export after close", BCryptExportKey(pub, NULL, BCRYPT_RSAPUBLIC_BLOB, blob2, sizeof(blob2), &r, 0));
    st("  destroy", BCryptDestroyKey(pub));
    BCryptDestroyKey(ppss);
    BCryptDestroyKey(priv);
}

static void ecdsa_verify(const WCHAR *name, BCRYPT_ALG_HANDLE pseudo, ULONG bits)
{
    BCRYPT_ALG_HANDLE alg = NULL;
    BCRYPT_KEY_HANDLE priv = NULL, pub = NULL, pub2 = NULL;
    UCHAR h[64], sig[256], blob2[512];
    ULONG len, sl = 0, r = 0, v = 0;
    /* 64-byte hashes: Windows truncates them (FIPS 186-5) and so do we, Wine answers INVALID_SIGNATURE
     * for its own signature: covered by the host tests, not compared here */
    static const ULONG hl[] = {20, 32, 48, 31, 1};
    char tag[64];
    unsigned i;

    printf("ecdsa %ls\n", name);
    st("  open", BCryptOpenAlgorithmProvider(&alg, name, NULL, 0));
    if (!alg) return;
    len = make_pair(alg, bits, BCRYPT_ECCPUBLIC_BLOB, &priv);
    printf("  blob %lu\n", len);
    if (!len) return;
    st("  import", BCryptImportKeyPair(alg, NULL, BCRYPT_ECCPUBLIC_BLOB, &pub, pubblob, len, 0));
    st("  import pseudo", BCryptImportKeyPair(pseudo, NULL, BCRYPT_ECCPUBLIC_BLOB, &pub2, pubblob, len, 0));
    st("  strength", BCryptGetProperty(pub, BCRYPT_KEY_STRENGTH, (UCHAR *)&v, sizeof(v), &r, 0));
    printf("  = %lu %lu\n", v, r);
    st("  export", BCryptExportKey(pub, NULL, BCRYPT_ECCPUBLIC_BLOB, blob2, sizeof(blob2), &r, 0));
    printf("  export same %d\n", r == len && !memcmp(blob2, pubblob, len));
    st("  export priv", BCryptExportKey(pub, NULL, BCRYPT_ECCPRIVATE_BLOB, blob2, sizeof(blob2), &r, 0));
    for (i = 0; i < 5; i++)
    {
        memset(h, 0x40 + i, sizeof(h));
        snprintf(tag, sizeof(tag), "  hash%lu", hl[i]);
        sl = 0;
        st(tag, BCryptSignHash(priv, NULL, h, hl[i], sig, sizeof(sig), &sl, 0));
        printf("  siglen %lu\n", sl);
        if (!sl) continue;
        st(tag, BCryptVerifySignature(pub, NULL, h, hl[i], sig, sl, 0));
        st(tag, BCryptVerifySignature(pub2, NULL, h, hl[i], sig, sl, 0));
        flipped(tag, pub, NULL, h, hl[i], sig, sl, 0);
        st("   flags", BCryptVerifySignature(pub, NULL, h, hl[i], sig, sl, BCRYPT_PAD_PKCS1));
        st("   sig-1", BCryptVerifySignature(pub, NULL, h, hl[i], sig, sl - 1, 0));
        st("   swap", BCryptVerifySignature(pub, NULL, h, hl[i], sig + sl / 2, sl / 2, 0));
    }
    /* signature length (F3): r || s with a zero byte in front of each half
     * (2 * (cbKey + 1) bytes) and with one extra byte at the end (odd length) */
    {
        UCHAR wide[260];
        ULONG half;
        memset(h, 0x47, sizeof(h));
        sl = 0;
        BCryptSignHash(priv, NULL, h, 32, sig, sizeof(sig), &sl, 0);
        half = sl / 2;
        if (sl && sl + 2 <= sizeof(wide))
        {
            wide[0] = 0;
            memcpy(wide + 1, sig, half);
            wide[half + 1] = 0;
            memcpy(wide + half + 2, sig + half, half);
            st("  rs zero-led halves", BCryptVerifySignature(pub, NULL, h, 32, wide, sl + 2, 0));
            memcpy(wide, sig, sl);
            wide[sl] = 0;
            st("  rs odd +1", BCryptVerifySignature(pub, NULL, h, 32, wide, sl + 1, 0));
            st("  rs half only", BCryptVerifySignature(pub, NULL, h, 32, sig, half, 0));
        }
    }
    memset(sig, 0, sizeof(sig));
    st("  zero rs", BCryptVerifySignature(pub, NULL, h, 32, sig, 2 * (bits / 8), 0));
    memset(sig, 0xff, sizeof(sig));
    st("  ff rs", BCryptVerifySignature(pub, NULL, h, 32, sig, 2 * (bits / 8), 0));
    st("  null hash", BCryptVerifySignature(pub, NULL, NULL, 32, sig, sl, 0));
    /* blob errors and an off-curve point */
    st("  short", BCryptImportKeyPair(alg, NULL, BCRYPT_ECCPUBLIC_BLOB, &pub2, pubblob, len - 1, 0));
    pubblob[4]++;
    st("  cbKey+1", BCryptImportKeyPair(alg, NULL, BCRYPT_ECCPUBLIC_BLOB, &pub2, pubblob, len + 2, 0));
    pubblob[4]--;
    pubblob[0] ^= 0x10;
    st("  magic", BCryptImportKeyPair(alg, NULL, BCRYPT_ECCPUBLIC_BLOB, &pub2, pubblob, len, 0));
    pubblob[0] ^= 0x10;
    pubblob[len - 1] ^= 1;
    st("  offcurve import", BCryptImportKeyPair(alg, NULL, BCRYPT_ECCPUBLIC_BLOB, &pub2, pubblob, len, 0));
    memset(h, 0x41, sizeof(h));
    BCryptSignHash(priv, NULL, h, 32, sig, sizeof(sig), &sl, 0);
    st("  offcurve verify", BCryptVerifySignature(pub2, NULL, h, 32, sig, sl, 0));
    BCryptDestroyKey(pub2);
    pubblob[len - 1] ^= 1;
    st("  generic", BCryptImportKeyPair(alg, NULL, BCRYPT_PUBLIC_KEY_BLOB, &pub2, pubblob, len, 0));
    st("  generic verify", BCryptVerifySignature(pub2, NULL, h, 32, sig, sl, 0));
    BCryptDestroyKey(pub2);
    st("  as rsa", BCryptImportKeyPair(alg, NULL, BCRYPT_RSAPUBLIC_BLOB, &pub2, pubblob, len, 0));
    st("  agreement", BCryptSecretAgreement(priv, pub, (BCRYPT_SECRET_HANDLE *)&pub2, 0));
    BCryptCloseAlgorithmProvider(alg, 0);
    st("  after close", BCryptVerifySignature(pub, NULL, h, 32, sig, sl, 0));
    st("  destroy", BCryptDestroyKey(pub));
    BCryptDestroyKey(priv);
}

static void asym(void)
{
    rsa_verify(BCRYPT_RSA_ALGORITHM, 2048);
    rsa_verify(BCRYPT_RSA_SIGN_ALGORITHM, 1024);
    rsa_verify(BCRYPT_RSA_ALGORITHM, 3072);
    ecdsa_verify(BCRYPT_ECDSA_P256_ALGORITHM, (BCRYPT_ALG_HANDLE)0x2e1, 256);
    ecdsa_verify(BCRYPT_ECDSA_P384_ALGORITHM, (BCRYPT_ALG_HANDLE)0x2f1, 384);
}

static double now(void)
{
    LARGE_INTEGER c, f;
    QueryPerformanceCounter(&c);
    QueryPerformanceFrequency(&f);
    return (double)c.QuadPart / (double)f.QuadPart;
}

/* "bench SECS ROW": only the rows whose name contains ROW (one row per process, so the module harness can
 * attach that process's served/declined counters to the row: BC3) */
static const char *bench_only;

/* throughput of one operation: runs `body` until `secs` elapse; prints units per second. A body that sets
 * bench_fail ends its row with a FAIL line and no bench line (the module harness then voids that row alone) */
static int bench_fail;
#define BENCH(name, unit, per, secs, body) do { \
    double t0 = now(), t; unsigned long long n = 0; \
    if (bench_only && !strstr(name, bench_only)) break; \
    bench_fail = 0; \
    do { body; n++; } while (!bench_fail && (t = now() - t0) < (secs)); \
    if (bench_fail) printf("FAIL %s\n", name); \
    else printf("bench %-28s %12.1f %s\n", name, (double)n * (per) / t, unit); \
} while (0)

static void bench(double secs)
{
    static UCHAR big[1 << 20], out[1 << 20 | 16], gct[1 << 20], gct64[1 << 16];
    BCRYPT_ALG_HANDLE sha, hmac, aes, sha1, sha512;
    BCRYPT_KEY_HANDLE kcbc, kecb, kgcm;
    BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO info, dinfo, dinfo64;
    UCHAR d[64], iv[16], tag[16], dtag[16], dtag64[16];
    NTSTATUS dsetup, dsetup64;
    ULONG r;
    memset(big, 0x5a, sizeof(big));
    BCryptOpenAlgorithmProvider(&sha, BCRYPT_SHA256_ALGORITHM, NULL, 0);
    BCryptOpenAlgorithmProvider(&sha1, BCRYPT_SHA1_ALGORITHM, NULL, 0);
    BCryptOpenAlgorithmProvider(&sha512, BCRYPT_SHA512_ALGORITHM, NULL, 0);
    BCryptOpenAlgorithmProvider(&hmac, BCRYPT_SHA256_ALGORITHM, NULL, BCRYPT_ALG_HANDLE_HMAC_FLAG);
    BCryptOpenAlgorithmProvider(&aes, BCRYPT_AES_ALGORITHM, NULL, 0);
    BENCH("sha256 1MB", "MB/s", 1.0, secs, BCryptHash(sha, NULL, 0, big, sizeof(big), d, 32));
    BENCH("sha1 1MB", "MB/s", 1.0, secs, BCryptHash(sha1, NULL, 0, big, sizeof(big), d, 20));
    BENCH("sha512 1MB", "MB/s", 1.0, secs, BCryptHash(sha512, NULL, 0, big, sizeof(big), d, 64));
    BENCH("sha256 1KB", "MB/s", 1024.0 / (1 << 20), secs, BCryptHash(sha, NULL, 0, big, 1024, d, 32));
    BENCH("sha512 1KB", "MB/s", 1024.0 / (1 << 20), secs, BCryptHash(sha512, NULL, 0, big, 1024, d, 64));
    BENCH("sha256 64B (one-shot)", "ops/s", 1.0, secs, BCryptHash(sha, NULL, 0, big, 64, d, 32));
    BENCH("hmac-sha256 64B (one-shot)", "ops/s", 1.0, secs, BCryptHash(hmac, (UCHAR *)"key", 3, big, 64, d, 32));
    BENCH("hash create+data+finish 64B", "ops/s", 1.0, secs, {
        BCRYPT_HASH_HANDLE h; BCryptCreateHash(sha, &h, NULL, 0, NULL, 0, 0);
        BCryptHashData(h, big, 64, 0); BCryptFinishHash(h, d, 32, 0); BCryptDestroyHash(h); });
    BENCH("pbkdf2-sha256 10000 it", "ops/s", 1.0, secs,
          BCryptDeriveKeyPBKDF2(hmac, (UCHAR *)"password", 8, (UCHAR *)"salt", 4, 10000, d, 32, 0));
    BCryptSetProperty(aes, BCRYPT_CHAINING_MODE, (UCHAR *)BCRYPT_CHAIN_MODE_CBC, sizeof(BCRYPT_CHAIN_MODE_CBC), 0);
    BCryptGenerateSymmetricKey(aes, &kcbc, NULL, 0, big, 32, 0);
    BCryptSetProperty(aes, BCRYPT_CHAINING_MODE, (UCHAR *)BCRYPT_CHAIN_MODE_ECB, sizeof(BCRYPT_CHAIN_MODE_ECB), 0);
    BCryptGenerateSymmetricKey(aes, &kecb, NULL, 0, big, 16, 0);
    BCryptSetProperty(aes, BCRYPT_CHAINING_MODE, (UCHAR *)BCRYPT_CHAIN_MODE_GCM, sizeof(BCRYPT_CHAIN_MODE_GCM), 0);
    BCryptGenerateSymmetricKey(aes, &kgcm, NULL, 0, big, 16, 0);
    BENCH("aes256-cbc enc 1MB", "MB/s", 1.0, secs, { memset(iv, 0, 16);
        BCryptEncrypt(kcbc, big, sizeof(big), NULL, iv, 16, out, sizeof(out), &r, 0); });
    BENCH("aes256-cbc dec 1MB", "MB/s", 1.0, secs, { memset(iv, 0, 16);
        BCryptDecrypt(kcbc, out, sizeof(big), NULL, iv, 16, big, sizeof(big), &r, 0); });
    BENCH("aes256-cbc enc 1KB", "MB/s", 1024.0 / (1 << 20), secs, { memset(iv, 0, 16);
        BCryptEncrypt(kcbc, big, 1024, NULL, iv, 16, out, sizeof(out), &r, 0); });
    BENCH("aes256-cbc dec 1KB", "MB/s", 1024.0 / (1 << 20), secs, { memset(iv, 0, 16);
        BCryptDecrypt(kcbc, out, 1024, NULL, iv, 16, big, sizeof(big), &r, 0); });
    BENCH("aes128-ecb enc 1MB", "MB/s", 1.0, secs,
          BCryptEncrypt(kecb, big, sizeof(big), NULL, NULL, 0, out, sizeof(out), &r, 0));
    BENCH("aes256-cbc enc 64B", "ops/s", 1.0, secs, { memset(iv, 0, 16);
        BCryptEncrypt(kcbc, big, 64, NULL, iv, 16, out, 64, &r, 0); });
    BCRYPT_INIT_AUTH_MODE_INFO(info);
    info.pbNonce = d; info.cbNonce = 12; info.pbTag = tag; info.cbTag = 16;
    BENCH("aes128-gcm enc 1MB", "MB/s", 1.0, secs,
          BCryptEncrypt(kgcm, big, sizeof(big), &info, NULL, 0, out, sizeof(out), &r, 0));
    BENCH("aes128-gcm enc 1KB", "ops/s", 1.0, secs,
          BCryptEncrypt(kgcm, big, 1024, &info, NULL, 0, out, sizeof(out), &r, 0));
    /* TLS records are up to 16 KiB, bulk transfers larger: 64 KiB both ways, and decryption of a real
     * ciphertext with its tag (a tag mismatch could skip the CTR pass), made outside the timed loops
     * whichever row runs, so the setup-only baseline counts the same calls; a failed setup encrypt or
     * decrypt voids its own row (FAIL line, no bench line) and the rows after it still run */
    BCRYPT_INIT_AUTH_MODE_INFO(dinfo);
    dinfo.pbNonce = d; dinfo.cbNonce = 12; dinfo.pbTag = dtag; dinfo.cbTag = 16;
    dinfo64 = dinfo;
    dinfo64.pbTag = dtag64;
    dsetup = BCryptEncrypt(kgcm, big, sizeof(gct), &dinfo, NULL, 0, gct, sizeof(gct), &r, 0);
    dsetup64 = BCryptEncrypt(kgcm, big, sizeof(gct64), &dinfo64, NULL, 0, gct64, sizeof(gct64), &r, 0);
    BENCH("aes128-gcm enc 64KB", "MB/s", 65536.0 / (1 << 20), secs,
          BCryptEncrypt(kgcm, big, 65536, &info, NULL, 0, out, sizeof(out), &r, 0));
    BENCH("aes128-gcm dec 1MB", "MB/s", 1.0, secs,
          bench_fail = dsetup || BCryptDecrypt(kgcm, gct, sizeof(gct), &dinfo, NULL, 0, out, sizeof(out), &r, 0));
    BENCH("aes128-gcm dec 64KB", "MB/s", 65536.0 / (1 << 20), secs,
          bench_fail = dsetup64 || BCryptDecrypt(kgcm, gct64, sizeof(gct64), &dinfo64, NULL, 0, out, sizeof(out), &r, 0));
    BENCH("genrandom 32B", "ops/s", 1.0, secs, BCryptGenRandom(NULL, d, 32, BCRYPT_USE_SYSTEM_PREFERRED_RNG));
    BENCH("genrandom 1MB", "MB/s", 1.0, secs, BCryptGenRandom(NULL, out, 1 << 20, BCRYPT_USE_SYSTEM_PREFERRED_RNG));
}

/* verify throughput: the crypt32 cycle (import, verify, destroy) and verify alone */
static void bench_asym(double secs)
{
    BCRYPT_ALG_HANDLE rsa, p256, p384;
    BCRYPT_KEY_HANDLE priv, pub;
    BCRYPT_PKCS1_PADDING_INFO p1 = {L"SHA256"};
    UCHAR h[48], sig[512], b256[256], b384[256], brsa[1024], brsa4[1024];
    ULONG sl, l256, l384, lrsa, lrsa4, s256, s384, srsa4;
    UCHAR sig256[128], sig384[128], sig4[1024];
    memset(h, 7, sizeof(h));
    BCryptOpenAlgorithmProvider(&rsa, BCRYPT_RSA_ALGORITHM, NULL, 0);
    BCryptOpenAlgorithmProvider(&p256, BCRYPT_ECDSA_P256_ALGORITHM, NULL, 0);
    BCryptOpenAlgorithmProvider(&p384, BCRYPT_ECDSA_P384_ALGORITHM, NULL, 0);
    lrsa = make_pair(rsa, 2048, BCRYPT_RSAPUBLIC_BLOB, &priv);
    memcpy(brsa, pubblob, lrsa);
    BCryptSignHash(priv, &p1, h, 32, sig, sizeof(sig), &sl, BCRYPT_PAD_PKCS1);
    BCryptDestroyKey(priv);
    lrsa4 = make_pair(rsa, 4096, BCRYPT_RSAPUBLIC_BLOB, &priv);
    memcpy(brsa4, pubblob, lrsa4);
    BCryptSignHash(priv, &p1, h, 32, sig4, sizeof(sig4), &srsa4, BCRYPT_PAD_PKCS1);
    BCryptDestroyKey(priv);
    l256 = make_pair(p256, 256, BCRYPT_ECCPUBLIC_BLOB, &priv);
    memcpy(b256, pubblob, l256);
    BCryptSignHash(priv, NULL, h, 32, sig256, sizeof(sig256), &s256, 0);
    BCryptDestroyKey(priv);
    l384 = make_pair(p384, 384, BCRYPT_ECCPUBLIC_BLOB, &priv);
    memcpy(b384, pubblob, l384);
    BCryptSignHash(priv, NULL, h, 48, sig384, sizeof(sig384), &s384, 0);
    BCryptDestroyKey(priv);
    BENCH("rsa2048 import+verify+destroy", "ops/s", 1.0, secs, {
        BCryptImportKeyPair(rsa, NULL, BCRYPT_RSAPUBLIC_BLOB, &pub, brsa, lrsa, 0);
        if (BCryptVerifySignature(pub, &p1, h, 32, sig, sl, BCRYPT_PAD_PKCS1)) printf("FAIL rsa\n");
        BCryptDestroyKey(pub); });
    BCryptImportKeyPair(rsa, NULL, BCRYPT_RSAPUBLIC_BLOB, &pub, brsa, lrsa, 0);
    BENCH("rsa2048 verify", "ops/s", 1.0, secs, BCryptVerifySignature(pub, &p1, h, 32, sig, sl, BCRYPT_PAD_PKCS1));
    BCryptDestroyKey(pub);
    BENCH("rsa4096 import+verify+destroy", "ops/s", 1.0, secs, {
        BCryptImportKeyPair(rsa, NULL, BCRYPT_RSAPUBLIC_BLOB, &pub, brsa4, lrsa4, 0);
        if (BCryptVerifySignature(pub, &p1, h, 32, sig4, srsa4, BCRYPT_PAD_PKCS1)) printf("FAIL rsa4\n");
        BCryptDestroyKey(pub); });
    BENCH("p256 import+verify+destroy", "ops/s", 1.0, secs, {
        BCryptImportKeyPair(p256, NULL, BCRYPT_ECCPUBLIC_BLOB, &pub, b256, l256, 0);
        if (BCryptVerifySignature(pub, NULL, h, 32, sig256, s256, 0)) printf("FAIL p256\n");
        BCryptDestroyKey(pub); });
    BCryptImportKeyPair(p256, NULL, BCRYPT_ECCPUBLIC_BLOB, &pub, b256, l256, 0);
    BENCH("p256 verify", "ops/s", 1.0, secs, BCryptVerifySignature(pub, NULL, h, 32, sig256, s256, 0));
    BCryptDestroyKey(pub);
    BENCH("p384 import+verify+destroy", "ops/s", 1.0, secs, {
        BCryptImportKeyPair(p384, NULL, BCRYPT_ECCPUBLIC_BLOB, &pub, b384, l384, 0);
        if (BCryptVerifySignature(pub, NULL, h, 48, sig384, s384, 0)) printf("FAIL p384\n");
        BCryptDestroyKey(pub); });
}

typedef NTSTATUS (WINAPI *hash_fn)(BCRYPT_ALG_HANDLE, PUCHAR, ULONG, PUCHAR, ULONG, PUCHAR, ULONG);

/* ns per BCryptHash(NULL handle) call: an empty call, refused before any work */
static double empty_call_ns(hash_fn f, double secs)
{
    UCHAR d[32];
    double t0 = now(), t;
    unsigned long long n = 0;
    int i;
    do { for (i = 0; i < 1000; i++) f(NULL, NULL, 0, d, 1, d, 32); n += 1000; } while ((t = now() - t0) < secs);
    return t * 1e9 / (double)n;
}

/* "hop SECS" (BC3): the cost of the module's hop in front of Wine. bcrypt.dll's import resolves to the module's
 * export, which under its kill switch passes the call to bcrypt_wine.dll; calling bcrypt_wine.dll's export
 * directly skips that hop. Both refuse a NULL handle at once, so the difference is the hop's cost per call. */
static void hop(double secs)
{
    HMODULE w = LoadLibraryA("bcrypt_wine.dll");
    hash_fn direct = w ? (hash_fn)(void *)GetProcAddress(w, "BCryptHash") : NULL;
    double via = empty_call_ns(BCryptHash, secs);
    if (!direct)
    {
        printf("hop BCryptHash(NULL): via bcrypt.dll %.1f ns, bcrypt_wine.dll not loadable\n", via);
        return;
    }
    double dir = empty_call_ns(direct, secs);
    printf("hop BCryptHash(NULL): via bcrypt.dll %.1f ns, bcrypt_wine.dll direct %.1f ns, hop %.1f ns\n", via, dir,
           via - dir);
}

int main(int argc, char **argv)
{
    fprintf(stderr, "pid=%lu\n", (unsigned long)GetCurrentProcessId()); /* module-harness: this process's counters */
    unsigned i;
    for (i = 0; i < sizeof(data); i++) data[i] = (UCHAR)(i * 131 + (i >> 7));
    if (argc > 1 && !strcmp(argv[1], "bench"))
    {
        bench_only = argc > 3 ? argv[3] : NULL;
        bench(argc > 2 ? atof(argv[2]) : 1.0);
        /* its key generation is slow: skipped for a symmetric row */
        if (!bench_only || strstr(bench_only, "rsa") || strstr(bench_only, "p256") || strstr(bench_only, "p384"))
            bench_asym(argc > 2 ? atof(argv[2]) : 1.0);
        return 0;
    }
    if (argc > 1 && !strcmp(argv[1], "hop"))
    {
        hop(argc > 2 ? atof(argv[2]) : 1.0);
        return 0;
    }
    if (argc > 1 && !strcmp(argv[1], "benchasym"))
    {
        bench_asym(argc > 2 ? atof(argv[2]) : 1.0);
        return 0;
    }
    hashes();
    pbkdf2();
    aes();
    ivlen();
    wine_only();
    asym();
    printf("impl=%s\n", GetModuleHandleW(L"vmmate_bcrypt_arm64.dll") ? "arm64"
                        : GetModuleHandleW(L"vmmate_bcrypt_ec.dll") ? "ec"
                        : GetModuleHandleW(L"vmmate_bcrypt_x86.dll") ? "x86" : "wine");
    return 0;
}
