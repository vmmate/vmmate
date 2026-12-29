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
 * The contract check of winedmo_ffmpeg.so (vmmate_ffmpeg.h): its contract version, 0 when the
 * FFmpeg libraries found at run time are not the major versions it was built against (their ABI
 * changes only with the major version).
 */
#include <libavutil/avutil.h>
#include <libavformat/avformat.h>
#include <libavcodec/avcodec.h>

__attribute__((visibility("default"))) unsigned int vmmate_ffmpeg_glue_abi( void )
{
    if (AV_VERSION_MAJOR( avutil_version() ) != LIBAVUTIL_VERSION_MAJOR ||
        AV_VERSION_MAJOR( avformat_version() ) != LIBAVFORMAT_VERSION_MAJOR ||
        AV_VERSION_MAJOR( avcodec_version() ) != LIBAVCODEC_VERSION_MAJOR)
        return 0;
    return 1;
}
