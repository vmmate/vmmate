/* A statically linked x86-64 Windows-ABI leaf function, extracted as a raw position-independent
 * blob (leaf.bin = the .text section): no calls, no globals, no OS. Build: build.sh. */

typedef unsigned long long u64;
typedef unsigned int u32;
typedef unsigned char u8;

/* CRC-32 (IEEE, reflected) computed bit by bit, then mixed with a 3x3 integer matrix power so
 * the function exercises loads, shifts, conditional moves, multiplies and stack spills. */
u64 leaf(const u8 *p, u64 n, u32 k)
{
    u32 crc = 0xffffffffu;
    for (u64 i = 0; i < n; i++) {
        crc ^= p[i];
        for (int b = 0; b < 8; b++)
            crc = (crc >> 1) ^ (0xedb88320u & (0u - (crc & 1)));
    }
    crc = ~crc;
    u64 m[9] = { crc, 1, 2, 3, crc >> 8, 5, 6, 7, crc >> 16 };
    u64 r[9] = { 1, 0, 0, 0, 1, 0, 0, 0, 1 };
    while (k--) {
        u64 t[9];
        for (int i = 0; i < 3; i++)
            for (int j = 0; j < 3; j++)
                t[3 * i + j] = r[3 * i] * m[j] + r[3 * i + 1] * m[3 + j] + r[3 * i + 2] * m[6 + j];
        for (int i = 0; i < 9; i++)
            r[i] = t[i];
    }
    u64 h = 0;
    for (int i = 0; i < 9; i++)
        h = (h ^ r[i]) * 0x9e3779b97f4a7c15ull;
    return h;
}
