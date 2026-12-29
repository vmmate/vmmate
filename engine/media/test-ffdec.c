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
 * Standalone smoke test of engine/media/ffdec.c linked against vmmate's FFmpeg subset: verifies
 * that retired codec numbers 3 and 4 return FFDEC_E_UNSUPPORTED with handle 0, bad version stays
 * FFDEC_E_ARGS, and CREATE + PUSH garbage + DRAIN + PEEK + DESTROY for WMV1, WMV2, MPEG4 and the
 * four WMA codecs succeeds without crashing. Never shipped. Build:
 *   clang -Wall -Wextra -Werror -O1 -I<subset>/include -Iengine/media engine/media/ffdec.c \
 *     engine/media/test-ffdec.c <subset>/libavcodec.61.dylib <subset>/libswresample.5.dylib \
 *     <subset>/libavutil.59.dylib -Wl,-rpath,<subset> -o test-ffdec
 */
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include "ffdec_abi.h"

void vmmate_ffdec_call( struct ffdec_call *call );

static int32_t do_call( uint32_t code, uint64_t *handle, void *params )
{
    struct ffdec_call c = { code, -1, *handle, (uint64_t)(uintptr_t)params };
    vmmate_ffdec_call( &c );
    *handle = c.handle;
    return c.status;
}

static int check_retired( uint32_t codec )
{
    struct ffdec_create c;
    uint64_t h = 0xdeadbeefULL;
    int32_t st;

    memset( &c, 0, sizeof(c) );
    c.version = FFDEC_VERSION;
    c.codec = codec;
    c.width = 64;
    c.height = 48;
    st = do_call( FFDEC_CREATE, &h, &c );
    if (st != FFDEC_E_UNSUPPORTED || h != 0)
    {
        fprintf( stderr, "FAIL retired codec %u: status=%d handle=%llu\n",
                 codec, st, (unsigned long long)h );
        return 1;
    }
    return 0;
}

static int check_video( const char *name, uint32_t codec, const uint8_t *extra, uint64_t extra_len )
{
    static const uint8_t garbage[64] = { 0x00, 0x00, 0x01, 0xff, 0xaa, 0x55, 0xde, 0xad };
    struct ffdec_create c;
    struct ffdec_push p;
    struct ffdec_peek pk;
    uint64_t h = 0;
    int32_t st;

    memset( &c, 0, sizeof(c) );
    c.version = FFDEC_VERSION;
    c.codec = codec;
    c.width = 64;
    c.height = 48;
    c.extra = (uint64_t)(uintptr_t)extra;
    c.extra_len = extra_len;
    st = do_call( FFDEC_CREATE, &h, &c );
    if (st != FFDEC_OK || h == 0)
    {
        fprintf( stderr, "FAIL video %s CREATE: status=%d handle=%llu\n",
                 name, st, (unsigned long long)h );
        return 1;
    }
    memset( &p, 0, sizeof(p) );
    p.data = (uint64_t)(uintptr_t)garbage;
    p.len = sizeof(garbage);
    p.has_pts = 1;
    p.pts = 100000;
    do_call( FFDEC_PUSH, &h, &p );
    do_call( FFDEC_DRAIN, &h, NULL );
    do_call( FFDEC_PEEK, &h, &pk );
    st = do_call( FFDEC_DESTROY, &h, NULL );
    if (st != FFDEC_OK || h != 0)
    {
        fprintf( stderr, "FAIL video %s DESTROY: status=%d handle=%llu\n",
                 name, st, (unsigned long long)h );
        return 1;
    }
    return 0;
}

static int check_audio( const char *name, uint32_t codec, const uint8_t *extra, uint64_t extra_len )
{
    static const uint8_t garbage[128] = { 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0 };
    struct ffdec_create c;
    struct ffdec_push p;
    struct ffdec_peek pk;
    uint64_t h = 0;
    int32_t st;

    memset( &c, 0, sizeof(c) );
    c.version = FFDEC_VERSION;
    c.codec = codec;
    c.channels = 2;
    c.rate = 44100;
    c.block_align = 1024;
    c.bitrate = 128000;
    c.out_channels = 2;
    c.out_float = 1;
    c.extra = (uint64_t)(uintptr_t)extra;
    c.extra_len = extra_len;
    st = do_call( FFDEC_CREATE, &h, &c );
    if (st != FFDEC_OK && st != FFDEC_E_UNSUPPORTED)
    {
        fprintf( stderr, "FAIL audio %s CREATE: unexpected status=%d\n", name, st );
        return 1;
    }
    if (st == FFDEC_E_UNSUPPORTED)
    {
        if (h != 0)
        {
            fprintf( stderr, "FAIL audio %s CREATE unsupported left handle=%llu\n",
                     name, (unsigned long long)h );
            return 1;
        }
        return 0;
    }
    if (h == 0)
    {
        fprintf( stderr, "FAIL audio %s CREATE ok with handle 0\n", name );
        return 1;
    }
    memset( &p, 0, sizeof(p) );
    p.data = (uint64_t)(uintptr_t)garbage;
    p.len = sizeof(garbage);
    do_call( FFDEC_PUSH, &h, &p );
    do_call( FFDEC_DRAIN, &h, NULL );
    do_call( FFDEC_PEEK, &h, &pk );
    st = do_call( FFDEC_DESTROY, &h, NULL );
    if (st != FFDEC_OK || h != 0)
    {
        fprintf( stderr, "FAIL audio %s DESTROY: status=%d handle=%llu\n",
                 name, st, (unsigned long long)h );
        return 1;
    }
    return 0;
}

int main( void )
{
    static const uint8_t wmv2_extra[4] = { 0, 0, 0, 0 };
    static const uint8_t wma1_extra[4] = { 0, 0, 0, 0 };
    static const uint8_t wma2_extra[6] = { 0, 0, 0, 0, 0, 0 };
    static const uint8_t wmapro_extra[18] = {
        16, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0
    };
    struct ffdec_create bad;
    uint64_t h = 0x1234ULL;
    int fails = 0;

    /* retired codec numbers 3 (WMV3) and 4 (VC1) */
    fails += check_retired( 3 );
    fails += check_retired( 4 );

    /* bad ABI version stays FFDEC_E_ARGS */
    memset( &bad, 0, sizeof(bad) );
    bad.version = FFDEC_VERSION + 1;
    bad.codec = FFDEC_WMV1;
    bad.width = 64;
    bad.height = 48;
    if (do_call( FFDEC_CREATE, &h, &bad ) != FFDEC_E_ARGS || h != 0)
    {
        fprintf( stderr, "FAIL bad version did not return FFDEC_E_ARGS with handle 0\n" );
        fails++;
    }

    fails += check_video( "wmv1", FFDEC_WMV1, NULL, 0 );
    fails += check_video( "wmv2", FFDEC_WMV2, wmv2_extra, sizeof(wmv2_extra) );
    fails += check_video( "mpeg4", FFDEC_MPEG4, NULL, 0 );

    fails += check_audio( "wmav1", FFDEC_WMAV1, wma1_extra, sizeof(wma1_extra) );
    fails += check_audio( "wmav2", FFDEC_WMAV2, wma2_extra, sizeof(wma2_extra) );
    fails += check_audio( "wmapro", FFDEC_WMAPRO, wmapro_extra, sizeof(wmapro_extra) );
    fails += check_audio( "wmalossless", FFDEC_WMALOSSLESS, wmapro_extra, sizeof(wmapro_extra) );

    if (fails)
        return 1;
    printf( "test-ffdec ok\n" );
    return 0;
}
