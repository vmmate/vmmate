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
 * The boundary between the engine's LGPL media glue (vmmmedia.so, winedmo.so) and vmmate's media
 * library, a separate dynamic library (libvmmate_media.dylib, closed) installed beside them. The
 * glue never links the library: it loads it at run time from its own directory (never through a
 * search path) and reaches it only through the C entry points below, after checking the
 * boundary's version. Without the library every call fails cleanly (unsupported).
 */
#ifndef VMMATE_MEDIA_H
#define VMMATE_MEDIA_H

#include <dlfcn.h>
#include <limits.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>

/* Bumped whenever a structure or entry point below changes (crates/vmmate-media GLUE_ABI). */
#define VMMATE_MEDIA_ABI 2
#define VMMATE_MEDIA_LIB "libvmmate_media.dylib"

struct vmmate_demux_io
{
    void *ctx;
    UINT64 size;
    int (*read_at)( void *ctx, UINT64 offset, BYTE *buf, UINT64 len );
};

/* kind: 0 video (format: subtype FOURCC or RGB D3DFORMAT, extra: MF_MT_USER_DATA), 1 AAC audio
   (extra: AudioSpecificConfig), 2 other audio (extra: the complete WAVEFORMATEX, at least 18
   bytes, with its cbSize extra bytes) */
struct vmmate_stream
{
    UINT32 kind, format, width, height, fps_num, fps_den, rate, channels;
    const BYTE *extra;
    UINT32 extra_len;
    char language[4];
    const char *name;
};

struct vmmate_sample
{
    UINT32 stream, sync;
    INT64 dts, pts, duration;
    UINT64 size;
};

struct vmmate_media_api
{
    unsigned int (*unix_call)( void *call );
    int (*demux_supports)( const char *mime, UINT64 len );
    void *(*demux_open)( const struct vmmate_demux_io *io, int *status );
    void (*demux_close)( void *h );
    void (*demux_info)( void *h, UINT32 *streams, INT64 *duration );
    int (*demux_stream)( void *h, UINT32 index, struct vmmate_stream *out );
    int (*demux_read)( void *h, BYTE *dst, UINT64 cap, struct vmmate_sample *out );
    int (*demux_seek)( void *h, INT64 time );
    const char *(*demux_mime)( void *h ); /* the container's MIME type ("video/mp4", "video/avi") */
};

static struct vmmate_media_api vmmate_media_table;
static const struct vmmate_media_api *vmmate_media_loaded;
static pthread_once_t vmmate_media_once = PTHREAD_ONCE_INIT;

/* 1 when a and b name the same file (dyld may report a path with its symlinks resolved) */
static int vmmate_media_same_file( const char *a, const char *b )
{
    struct stat sa, sb;
    return !strcmp( a, b ) || (!stat( a, &sa ) && !stat( b, &sb ) && sa.st_dev == sb.st_dev && sa.st_ino == sb.st_ino);
}

/* Every failure leaves vmmate's media classes without their library (they fail as unsupported,
   and Wine's are used where registered) and says why in one stderr line. */
static void vmmate_media_load( void )
{
    static const char name[] = "/" VMMATE_MEDIA_LIB;
    struct vmmate_media_api t;
    unsigned int (*version)( void );
    const char *slash, *missing;
    char path[PATH_MAX];
    Dl_info info = { 0 }, got = { 0 };
    size_t dir;
    void *h;

    /* the directory this module was loaded from */
    if (!dladdr( (void *)vmmate_media_load, &info ) || !info.dli_fname)
    {
        fprintf( stderr, "vmmate media: cannot find the path of the media glue; media library off\n" );
        return;
    }
    /* an absolute path only: a relative one would resolve against the current directory */
    if (info.dli_fname[0] != '/' || !(slash = strrchr( info.dli_fname, '/' )) ||
        (dir = slash - info.dli_fname) + sizeof(name) > sizeof(path))
    {
        fprintf( stderr, "vmmate media: unusable module path %s; media library off\n", info.dli_fname );
        return;
    }
    memcpy( path, info.dli_fname, dir );
    memcpy( path + dir, name, sizeof(name) );
    if (!(h = dlopen( path, RTLD_NOW | RTLD_LOCAL )))
    {
        const char *why = dlerror();
        fprintf( stderr, "vmmate media: cannot load %s (%s); media library off\n", path, why ? why : "unknown" );
        return;
    }
    version = (unsigned int (*)( void ))dlsym( h, "vmmate_media_abi_version" );
    /* the library dyld loaded must be the one asked for: DYLD_LIBRARY_PATH can put another file
       of the same name first (dlopen(3); hardened processes ignore it). This keeps vmmate from
       using such a substitute; its initializers have already run by now (whoever sets the
       environment controls the process anyway). */
    if (!version || !dladdr( (void *)version, &got ) || !got.dli_fname ||
        !vmmate_media_same_file( got.dli_fname, path ))
    {
        fprintf( stderr, "vmmate media: %s is not vmmate's media library (loaded %s); media library off\n",
                 path, version && got.dli_fname ? got.dli_fname : "no boundary version" );
        goto fail;
    }
    if (version() != VMMATE_MEDIA_ABI)
    {
        fprintf( stderr, "vmmate media: %s has boundary version %u, this glue needs %u; media library off\n",
                 path, version(), VMMATE_MEDIA_ABI );
        goto fail;
    }
#define LOAD( field, sym ) if (!(*(void **)&t.field = dlsym( h, sym ))) { missing = sym; goto missing; }
    LOAD( unix_call, "vmmate_media_unix_call" );
    LOAD( demux_supports, "vmmate_demux_supports" );
    LOAD( demux_open, "vmmate_demux_open" );
    LOAD( demux_close, "vmmate_demux_close" );
    LOAD( demux_info, "vmmate_demux_info" );
    LOAD( demux_stream, "vmmate_demux_stream" );
    LOAD( demux_read, "vmmate_demux_read" );
    LOAD( demux_seek, "vmmate_demux_seek" );
    LOAD( demux_mime, "vmmate_demux_mime" );
#undef LOAD
    vmmate_media_table = t;
    __atomic_store_n( &vmmate_media_loaded, &vmmate_media_table, __ATOMIC_RELEASE ); /* after the table */
    return; /* the library stays loaded for the life of the process */
missing:
    fprintf( stderr, "vmmate media: %s has no %s; media library off\n", path, missing );
fail:
    dlclose( h );
}

/* The library's entry points, or NULL when it is missing or of another boundary version. */
static inline const struct vmmate_media_api *vmmate_media( void )
{
    pthread_once( &vmmate_media_once, vmmate_media_load );
    return vmmate_media_loaded;
}

#endif /* VMMATE_MEDIA_H */
