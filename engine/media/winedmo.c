/* SPDX-License-Identifier: LGPL-2.1-or-later
 * Copyright (C) 2026 Oleg Kozynenko and the VMMate contributors
 * The WoW64 thunks and the unix-call tables follow Wine's dlls/winedmo/unixlib.c:
 * Copyright 2024 Rémi Bernon for CodeWeavers
 *
 * This library is free software; you can redistribute it and/or modify it under the terms of the
 * GNU Lesser General Public License as published by the Free Software Foundation; either version
 * 2.1 of the License, or (at your option) any later version. It is distributed in the hope that
 * it will be useful, but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU Lesser General Public License
 * (COPYING.LIB in the engine source drop) for more details.
 */
/*
 * winedmo.so for vmmate engines: Wine's winedmo unix-call interface (dlls/winedmo/unixlib.h)
 * implemented over vmmate's MP4 demultiplexer (crates/vmmate-media), loaded at run time as a
 * separate dynamic library (vmmate_media.h: never linked into this module), in place of Wine's FFmpeg backend, which vmmate engines are built without. Wine's
 * media sources (mfsrcsnk) then open MP4 files through it. File bytes come from the Windows side
 * through winedmo's read and seek callbacks, buffered in the stream context the PE side owns.
 */
#if 0
#pragma makedep unix
#endif

#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "ntstatus.h"
#define WIN32_NO_STATUS
#include "windef.h"
#include "winternl.h"
#include "wingdi.h"
#include "mmreg.h"
#include "mfobjects.h"
#include "wine/unixlib.h"
#include "unixlib.h"

#include "vmmate_media.h"
#define VMMATE_FFMPEG_DEMUXER
#include "vmmate_ffmpeg.h"

enum { DMX_OK, DMX_TOO_SMALL, DMX_EOF, DMX_ERROR, DMX_UNSUPPORTED };

static UINT64 seek_callback, read_callback;

/* One demuxer: the Rust handle and the reader state over the PE side's stream context, or (ff
   set) a demuxer of the FFmpeg backend (formats vmmate does not demultiplex itself: ASF). */
struct demuxer
{
    const unixlib_entry_t *ff; /* the FFmpeg backend's call table, NULL for vmmate's */
    UINT64 ff_handle;          /* its demuxer handle */
    void *h;
    struct stream_context *context;
    struct vmmate_demux_io io;
    UINT64 buffered_at; /* file offset of context->buffer[0] */
};

/* Moves the PE side's stream to `offset` (a multiple of the buffer capacity) and fills the
   buffer from there. */
static int fill( struct demuxer *d, UINT64 offset )
{
    struct stream_context *c = d->context;
    struct seek_callback_params sp = {.dispatch = {.callback = seek_callback}, .context = (UINT_PTR)c, .offset = offset};
    struct read_callback_params rp = {.dispatch = {.callback = read_callback}, .context = (UINT_PTR)c};
    void *ret_ptr;
    ULONG ret_len;

    if (KeUserDispatchCallback( &sp.dispatch, sizeof(sp), &ret_ptr, &ret_len ) || ret_len != sizeof(UINT64)
        || *(UINT64 *)ret_ptr != offset)
        return -1;
    rp.size = c->capacity;
    if (KeUserDispatchCallback( &rp.dispatch, sizeof(rp), &ret_ptr, &ret_len ) || ret_len != sizeof(ULONG))
        return -1;
    c->size = min( *(ULONG *)ret_ptr, c->capacity );
    c->position = offset;
    d->buffered_at = offset;
    return 0;
}

static int read_at( void *ctx, UINT64 offset, BYTE *buf, UINT64 len )
{
    struct demuxer *d = ctx;
    struct stream_context *c = d->context;

    if (offset > c->length || len > c->length - offset) return -1;
    while (len)
    {
        UINT64 block = offset - offset % c->capacity, step;
        if (!c->size || d->buffered_at != block)
        {
            if (fill( d, block )) return -1;
        }
        if (offset - block >= c->size) return -1; /* short file */
        step = min( len, c->size - (offset - block) );
        memcpy( buf, c->buffer + (offset - block), step );
        buf += step;
        offset += step;
        len -= step;
    }
    return 0;
}

static struct demuxer *get_demuxer( struct winedmo_demuxer demuxer )
{
    return (struct demuxer *)(UINT_PTR)demuxer.handle;
}

static NTSTATUS process_attach( void *arg )
{
    struct process_attach_params *params = arg;
    seek_callback = params->seek_callback;
    read_callback = params->read_callback;
    vmmate_ffmpeg_attach_params = *params; /* for the FFmpeg backend, when it is first loaded */
    return STATUS_SUCCESS;
}

/* Forwards a call on an FFmpeg-backend demuxer with the backend's own handle in params. */
static NTSTATUS ff_forward( struct demuxer *d, struct winedmo_demuxer *slot, unsigned int code, void *params )
{
    struct winedmo_demuxer ours = *slot;
    NTSTATUS status;

    slot->handle = d->ff_handle;
    status = d->ff[code]( params );
    *slot = ours;
    return status;
}

/* Puts the PE side's stream back at its start, as a fresh demuxer expects it. */
static int rewind_context( struct stream_context *c )
{
    struct seek_callback_params sp = {.dispatch = {.callback = seek_callback}, .context = (UINT_PTR)c, .offset = 0};
    void *ret_ptr;
    ULONG ret_len;

    if (KeUserDispatchCallback( &sp.dispatch, sizeof(sp), &ret_ptr, &ret_len ) || ret_len != sizeof(UINT64)
        || *(UINT64 *)ret_ptr != 0)
        return -1;
    c->position = 0;
    c->size = 0;
    return 0;
}

static NTSTATUS demuxer_check( void *arg )
{
    struct demuxer_check_params *params = arg;
    const struct vmmate_media_api *api = vmmate_media();
    const unixlib_entry_t *ff;

    if (api && api->demux_supports( params->mime_type, sizeof(params->mime_type) )) return STATUS_SUCCESS;
    /* ASF and its MIME types: the FFmpeg subset (§9.3), loaded on first use */
    if (!vmmate_ffmpeg_wanted( params->mime_type ) || !(ff = vmmate_ffmpeg())) return STATUS_NOT_SUPPORTED;
    return ff[unix_demuxer_check]( params );
}

/* ASF's Header Object GUID, 75B22630-668E-11CF-A6D9-00AA0062CE6C, as stored */
static int is_asf( struct demuxer *d )
{
    static const unsigned char asf_header[16] = {0x30, 0x26, 0xb2, 0x75, 0x8e, 0x66, 0xcf, 0x11,
                                                 0xa6, 0xd9, 0x00, 0xaa, 0x00, 0x62, 0xce, 0x6c};
    unsigned char head[16];
    return d->io.size >= sizeof(head) && !read_at( d, 0, head, sizeof(head) ) &&
           !memcmp( head, asf_header, sizeof(head) );
}

static NTSTATUS demuxer_create( void *arg )
{
    struct demuxer_create_params *params = arg;
    struct demuxer *d;
    UINT32 streams;
    INT64 duration;
    int status;

    const struct vmmate_media_api *api = vmmate_media();
    const unixlib_entry_t *ff;
    NTSTATUS ret;

    if (!(d = calloc( 1, sizeof(*d) ))) return STATUS_NO_MEMORY;
    d->context = params->context;
    d->context->size = 0;
    d->io.ctx = d;
    d->io.size = params->context->length;
    d->io.read_at = read_at;
    status = DMX_UNSUPPORTED;
    if (!api || !(d->h = api->demux_open( &d->io, &status )))
    {
        /* not something vmmate's demultiplexer opens: when it is ASF (its header object GUID
           at the start), the FFmpeg subset's demuxer, from the stream's start; otherwise, or
           when that fails too, vmmate's answer stands (other files never load FFmpeg) */
        if (!is_asf( d ) || !(ff = vmmate_ffmpeg()) || rewind_context( params->context ) ||
            (ret = ff[unix_demuxer_create]( params )))
        {
            free( d );
            return status == DMX_UNSUPPORTED ? STATUS_NOT_SUPPORTED : STATUS_UNSUCCESSFUL;
        }
        d->ff = ff;
        d->ff_handle = params->demuxer.handle;
        params->demuxer.handle = (UINT_PTR)d;
        return STATUS_SUCCESS;
    }
    api->demux_info( d->h, &streams, &duration );
    params->demuxer.handle = (UINT_PTR)d;
    params->stream_count = streams;
    params->duration = duration;
    snprintf( params->mime_type, sizeof(params->mime_type), "%s", api->demux_mime( d->h ) );
    return STATUS_SUCCESS;
}

static NTSTATUS demuxer_destroy( void *arg )
{
    struct demuxer_destroy_params *params = arg;
    struct demuxer *d = get_demuxer( params->demuxer );

    NTSTATUS status;

    if (d->ff)
    {
        status = ff_forward( d, &params->demuxer, unix_demuxer_destroy, params );
        free( d );
        return status;
    }
    params->context = d->context;
    vmmate_media()->demux_close( d->h );
    free( d );
    return STATUS_SUCCESS;
}

static NTSTATUS demuxer_read( void *arg )
{
    struct demuxer_read_params *params = arg;
    struct demuxer *d = get_demuxer( params->demuxer );
    struct vmmate_sample s = {0};
    UINT64 cap = params->sample.size;
    int status;

    if (d->ff) return ff_forward( d, &params->demuxer, unix_demuxer_read, params );
    status = vmmate_media()->demux_read( d->h, (BYTE *)(UINT_PTR)params->sample.data, cap, &s );
    if (status == DMX_EOF) return STATUS_END_OF_FILE;
    if (status == DMX_ERROR) return STATUS_UNSUCCESSFUL;
    params->stream = s.stream;
    params->sample.size = s.size;
    if (status == DMX_TOO_SMALL) return STATUS_BUFFER_TOO_SMALL;
    params->sample.flags = s.sync ? SAMPLE_FLAG_SYNC_POINT : 0;
    params->sample.dts = s.dts;
    params->sample.pts = s.pts;
    params->sample.duration = s.duration;
    return STATUS_SUCCESS;
}

static NTSTATUS demuxer_seek( void *arg )
{
    struct demuxer_seek_params *params = arg;
    struct demuxer *d = get_demuxer( params->demuxer );

    if (d->ff) return ff_forward( d, &params->demuxer, unix_demuxer_seek, params );
    vmmate_media()->demux_seek( get_demuxer( params->demuxer )->h, params->timestamp );
    return STATUS_SUCCESS;
}

static NTSTATUS demuxer_stream_lang( void *arg )
{
    struct demuxer_stream_lang_params *params = arg;
    struct vmmate_stream s;

    if (get_demuxer( params->demuxer )->ff)
        return ff_forward( get_demuxer( params->demuxer ), &params->demuxer, unix_demuxer_stream_lang, params );

    if (vmmate_media()->demux_stream( get_demuxer( params->demuxer )->h, params->stream, &s )) return STATUS_INVALID_PARAMETER;
    if (!s.language[0] || !strncmp( s.language, "und", 3 )) return STATUS_NOT_FOUND;
    memcpy( params->buffer, s.language, 3 );
    params->buffer[3] = 0;
    return STATUS_SUCCESS;
}

static NTSTATUS demuxer_stream_name( void *arg )
{
    struct demuxer_stream_name_params *params = arg;
    struct vmmate_stream s;

    if (get_demuxer( params->demuxer )->ff)
        return ff_forward( get_demuxer( params->demuxer ), &params->demuxer, unix_demuxer_stream_name, params );

    if (vmmate_media()->demux_stream( get_demuxer( params->demuxer )->h, params->stream, &s )) return STATUS_INVALID_PARAMETER;
    if (!s.name || !s.name[0]) return STATUS_NOT_FOUND;
    snprintf( params->buffer, sizeof(params->buffer), "%s", s.name );
    return STATUS_SUCCESS;
}

static const GUID major_video = {0x73646976, 0x0000, 0x0010, {0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71}};
static const GUID major_audio = {0x73647561, 0x0000, 0x0010, {0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71}};

static NTSTATUS demuxer_stream_type( void *arg )
{
    struct demuxer_stream_type_params *params = arg;
    struct media_type *mt = &params->media_type;
    struct vmmate_stream s;
    UINT32 size;

    if (get_demuxer( params->demuxer )->ff)
        return ff_forward( get_demuxer( params->demuxer ), &params->demuxer, unix_demuxer_stream_type, params );

    if (vmmate_media()->demux_stream( get_demuxer( params->demuxer )->h, params->stream, &s )) return STATUS_INVALID_PARAMETER;
    if (s.kind == 0)
    {
        /* MFVIDEOFORMAT, then the decoder configuration (MF_MT_USER_DATA), e.g. MPEG-4 Part 2's
           VOL header; the library bounds it (1 KB). */
        MFVIDEOFORMAT *f;
        size = sizeof(*f) + s.extra_len;
        mt->major = major_video;
        if (!mt->format || mt->format_size < size)
        {
            mt->format_size = size;
            return STATUS_BUFFER_TOO_SMALL;
        }
        f = mt->video;
        memset( f, 0, size );
        f->dwSize = size;
        f->videoInfo.dwWidth = s.width;
        f->videoInfo.dwHeight = s.height;
        f->videoInfo.PixelAspectRatio.Numerator = 1;
        f->videoInfo.PixelAspectRatio.Denominator = 1;
        f->videoInfo.FramesPerSecond.Numerator = s.fps_num;
        f->videoInfo.FramesPerSecond.Denominator = s.fps_den;
        f->guidFormat = major_video;
        f->guidFormat.Data1 = s.format; /* FOURCC subtype ('H264') */
        if (s.extra_len) memcpy( f + 1, s.extra, s.extra_len );
    }
    else if (s.kind == 2)
    {
        /* the stream's own WAVEFORMATEX (MP3 in MP4, AVI audio); the library bounds it (64 KB)
           and keeps cbSize within it */
        if (s.extra_len < 18) return STATUS_INVALID_PARAMETER;
        /* consumers read cbSize extra bytes, and WAVEFORMATEXTENSIBLE's fields by the tag */
        if (((const WAVEFORMATEX *)s.extra)->cbSize != s.extra_len - 18) return STATUS_INVALID_PARAMETER;
        if (((const WAVEFORMATEX *)s.extra)->wFormatTag == 0xfffe /* WAVE_FORMAT_EXTENSIBLE */ && s.extra_len < 40 /* WAVEFORMATEXTENSIBLE */)
            return STATUS_INVALID_PARAMETER;
        size = s.extra_len;
        mt->major = major_audio;
        if (!mt->format || mt->format_size < size)
        {
            mt->format_size = size;
            return STATUS_BUFFER_TOO_SMALL;
        }
        memcpy( mt->audio, s.extra, size );
    }
    else
    {
        /* HEAACWAVEFORMAT: WAVEFORMATEX (WAVE_FORMAT_MPEG_HEAAC), HEAACWAVEINFO's 12 bytes (raw
           AAC payload), then the AudioSpecificConfig. */
        WAVEFORMATEX *w;
        BYTE *info;
        size = sizeof(*w) + 12 + s.extra_len;
        mt->major = major_audio;
        if (!mt->format || mt->format_size < size)
        {
            mt->format_size = size;
            return STATUS_BUFFER_TOO_SMALL;
        }
        w = mt->audio;
        memset( w, 0, size );
        w->wFormatTag = s.format;
        w->nChannels = s.channels;
        w->nSamplesPerSec = s.rate;
        w->nBlockAlign = 1;
        w->wBitsPerSample = 16;
        w->cbSize = 12 + s.extra_len;
        info = (BYTE *)(w + 1);
        info[2] = 0xfe; /* wAudioProfileLevelIndication: unknown */
        memcpy( info + 12, s.extra, s.extra_len );
    }
    mt->format_size = size;
    return STATUS_SUCCESS;
}

const unixlib_entry_t __wine_unix_call_funcs[] =
{
    process_attach,
    demuxer_check,
    demuxer_create,
    demuxer_destroy,
    demuxer_read,
    demuxer_seek,
    demuxer_stream_lang,
    demuxer_stream_name,
    demuxer_stream_type,
};

C_ASSERT( ARRAY_SIZE(__wine_unix_call_funcs) == unix_funcs_count );

#ifdef _WIN64

typedef ULONG PTR32;

/* 32-bit callers: the structures holding pointers differ in layout. */
static NTSTATUS wow64_demuxer_create( void *arg )
{
    struct
    {
        PTR32 url;
        PTR32 context;
        struct winedmo_demuxer demuxer;
        char mime_type[256];
        UINT32 stream_count;
        INT64 duration;
    } *params32 = arg;
    struct demuxer_create_params params = {0};
    NTSTATUS status;

    params.url = UintToPtr( params32->url );
    params.context = UintToPtr( params32->context );
    if ((status = demuxer_create( &params ))) return status;
    params32->demuxer = params.demuxer;
    memcpy( params32->mime_type, params.mime_type, 256 );
    params32->stream_count = params.stream_count;
    params32->duration = params.duration;
    return status;
}

static NTSTATUS wow64_demuxer_destroy( void *arg )
{
    struct
    {
        struct winedmo_demuxer demuxer;
        PTR32 context;
    } *params32 = arg;
    struct demuxer_destroy_params params = {.demuxer = params32->demuxer};
    NTSTATUS status;

    if ((status = demuxer_destroy( &params ))) return status;
    params32->context = PtrToUint( params.context );
    return status;
}

const unixlib_entry_t __wine_unix_call_wow64_funcs[] =
{
    process_attach,
    demuxer_check,
    wow64_demuxer_create,
    wow64_demuxer_destroy,
    demuxer_read,
    demuxer_seek,
    demuxer_stream_lang,
    demuxer_stream_name,
    demuxer_stream_type,
};

C_ASSERT( ARRAY_SIZE(__wine_unix_call_wow64_funcs) == unix_funcs_count );

#endif /* _WIN64 */
