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
 * The call boundary of the FFmpeg subset's decoders (engine/media/ffdec.c), reached through
 * vmmmedia.so's FFDEC call codes: the same layout for 64-bit and WoW64 callers (32- and 64-bit
 * fields, pointers widened). crates/vmmate-media/src/abi.rs mirrors it (ffdec_* structures).
 */
#ifndef FFDEC_ABI_H
#define FFDEC_ABI_H

#include <stdint.h>

#define FFDEC_VERSION 1

/* call codes (vmmmedia.so routes FFDEC_FIRST..FFDEC_LAST here) */
#define FFDEC_FIRST   40
#define FFDEC_CREATE  40
#define FFDEC_DESTROY 41
#define FFDEC_PUSH    42
#define FFDEC_DRAIN   43
#define FFDEC_FLUSH   44
#define FFDEC_PEEK    45
#define FFDEC_POP     46
#define FFDEC_LAST    49

/* status */
#define FFDEC_OK            0
#define FFDEC_E_UNSUPPORTED 1
#define FFDEC_E_BACKEND     2
#define FFDEC_E_ARGS        3
#define FFDEC_E_NO_FRAME    4
#define FFDEC_E_UNKNOWN     5
#define FFDEC_E_DATA        6
#define FFDEC_E_FULL        7

/* codecs (values 3 and 4 are retired and must not be reused) */
#define FFDEC_WMV1   1
#define FFDEC_WMV2   2
#define FFDEC_MPEG4  5
#define FFDEC_WMAV1  10
#define FFDEC_WMAV2  11
#define FFDEC_WMAPRO 12
#define FFDEC_WMALOSSLESS 13

/* video output layouts */
#define FFDEC_NV12 0
#define FFDEC_I420 1
#define FFDEC_YV12 2

struct ffdec_call   { uint32_t code; int32_t status; uint64_t handle; uint64_t params; };
struct ffdec_create { uint32_t version, codec, width, height, channels, rate, block_align, bitrate;
                      uint32_t out_channels, out_float; uint64_t extra, extra_len; };
/* pts and duration in the caller's units (100 ns); duration 0: unknown */
struct ffdec_push   { uint64_t data, len; int64_t pts, duration; uint32_t has_pts, _pad; };
/* reorder (video): the decoder delays pictures for B-frames (has_b_frames); 0 from older glue */
struct ffdec_peek   { uint32_t available, has_pts; int64_t pts, duration; uint32_t width, height, channels, rate, samples, reorder;
                      uint64_t bytes; };
struct ffdec_pop    { uint64_t dst, dst_len; uint32_t layout, pitch, rows, _pad; uint64_t written; };

_Static_assert( sizeof(struct ffdec_call) == 24, "ffdec_call" );
_Static_assert( sizeof(struct ffdec_create) == 56, "ffdec_create" );
_Static_assert( sizeof(struct ffdec_push) == 40, "ffdec_push" );
_Static_assert( sizeof(struct ffdec_peek) == 56, "ffdec_peek" );
_Static_assert( sizeof(struct ffdec_pop) == 40, "ffdec_pop" );

#endif /* FFDEC_ABI_H */
