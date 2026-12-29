/* SPDX-License-Identifier: LGPL-2.1-or-later
 * Copyright (C) 2026 Oleg Kozynenko and the VMMate contributors
 *
 * This library is free software; you can redistribute it and/or modify it under the terms of the
 * GNU Lesser General Public License as published by the Free Software Foundation; either version
 * 2.1 of the License, or (at your option) any later version. It is distributed in the hope that
 * it will be useful, but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU Lesser General Public License
 * (COPYING.LIB in the engine source drop) for more details.
 */
/*
 * libFuzzer harness of the FFmpeg subset's video decoders behind vmmate_ffdec_call (ffdec.c):
 * hostile bitstreams through the same create/push/peek/pop/drain calls the media DLL makes, with
 * caller-side sizes taken from the input (an undersized or odd destination, any layout). Never
 * shipped. Build against an ASan-instrumented static subset (engine/media/ffmpeg/build.sh's
 * decoder flags plus --cc=clang --extra-cflags=-fsanitize=address,fuzzer-no-link), 64- and
 * 32-bit (-m32):
 *   clang [-m32] -g -fsanitize=fuzzer,address -I<subset>/include -Iengine/media engine/media/ffdec.c \
 *     engine/media/ffdec_fuzz.c <subset>/lib/libavcodec.a <subset>/lib/libswresample.a \
 *     <subset>/lib/libavutil.a -lm -lpthread -o ffdec_fuzz
 * Input: codec selector, width, height (u16 LE each), extradata length (u16 LE) and bytes, then
 * packets as [u16 LE length][bytes]; seeds: crates/vmmate-media/tests/data's AVI chunks.
 */
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include "ffdec_abi.h"

void vmmate_ffdec_call( struct ffdec_call *call );

static int32_t call( uint32_t code, uint64_t *handle, void *params )
{
    struct ffdec_call c = { code, -1, *handle, (uint64_t)(uintptr_t)params };
    vmmate_ffdec_call( &c );
    *handle = c.handle;
    return c.status;
}

static uint32_t u16( const uint8_t **d, size_t *n )
{
    uint32_t v;
    if (*n < 2) { *n = 0; return 0; }
    v = (*d)[0] | (*d)[1] << 8;
    *d += 2; *n -= 2;
    return v;
}

static void pop_all( uint64_t *h, uint32_t layout, uint32_t shrink )
{
    for (int i = 0; i < 64; i++)
    {
        struct ffdec_peek pk;
        struct ffdec_pop p;
        uint8_t *buf;
        uint64_t pitch, rows, len;

        if (call( FFDEC_PEEK, h, &pk ) != FFDEC_OK || !pk.available) return;
        pitch = (pk.width + 1) & ~1u;
        rows = pk.height;
        len = pitch * rows + pitch * ((rows + 1) / 2);
        if (len > shrink) len -= shrink; /* an undersized buffer must be refused, not overrun */
        buf = malloc( len ? len : 1 );
        if (!buf) return;
        memset( &p, 0, sizeof(p) );
        p.dst = (uint64_t)(uintptr_t)buf;
        p.dst_len = len;
        p.layout = layout;
        p.pitch = pitch;
        p.rows = rows;
        if (call( FFDEC_POP, h, &p ) == FFDEC_E_ARGS)
        {
            memset( &p, 0, sizeof(p) ); /* dropped, as the media DLL does */
            call( FFDEC_POP, h, &p );
        }
        free( buf );
    }
}

int LLVMFuzzerTestOneInput( const uint8_t *data, size_t size )
{
    /* 3 and 4 are the retired numbers of WMV3 and VC-1, which create must refuse */
    static const uint32_t codecs[] = { FFDEC_MPEG4, FFDEC_MPEG4, FFDEC_MPEG4, FFDEC_MPEG4,
                                       FFDEC_WMV1, FFDEC_WMV2, 3, 4 };
    struct ffdec_create c;
    uint64_t h = 0, none = 0;
    uint32_t sel, extra_len, layout, shrink;

    if (size < 9) return 0;
    sel = data[0];
    data++; size--;
    memset( &c, 0, sizeof(c) );
    c.version = FFDEC_VERSION;
    c.codec = codecs[sel & 7];
    layout = (sel >> 3) % 3;
    shrink = sel & 0x80 ? 1 : 0;
    c.width = u16( &data, &size );
    c.height = u16( &data, &size );
    extra_len = u16( &data, &size ) % 512;
    if (extra_len > size) extra_len = size;
    c.extra = (uint64_t)(uintptr_t)data;
    c.extra_len = extra_len;
    data += extra_len; size -= extra_len;
    if (call( FFDEC_CREATE, &h, &c ) != FFDEC_OK) return 0;
    while (size)
    {
        uint32_t n = u16( &data, &size );
        struct ffdec_push p;
        if (n > size) n = size;
        memset( &p, 0, sizeof(p) );
        p.data = (uint64_t)(uintptr_t)data;
        p.len = n;
        p.has_pts = 1;
        p.pts = (int64_t)size;
        call( FFDEC_PUSH, &h, &p );
        data += n; size -= n;
        pop_all( &h, layout, shrink );
    }
    call( FFDEC_DRAIN, &h, &none );
    pop_all( &h, layout, shrink );
    call( FFDEC_DESTROY, &h, &none );
    return 0;
}
