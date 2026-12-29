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
 * winedmo.so's FFmpeg backend (docs/designs/mfplat-rust.md §9.3): Wine's own winedmo demuxer
 * (dlls/winedmo/unix_*.c, unchanged) built against vmmate's LGPL FFmpeg subset as
 * vmmate-ffmpeg/winedmo_ffmpeg.so, beside the subset's dylibs. winedmo.so loads it only when a
 * stream is not MP4 and its type is one the subset demultiplexes (ASF: WMV/WMA), and vmmmedia.so
 * when vmmate's WMV/WMA decoder classes first decode (its decoders, engine/media/ffdec.c), from its own
 * directory (never a search path), checks that dyld loaded that very file and that it was built
 * against the FFmpeg it finds (vmmate_ffmpeg_glue_abi), and then calls its unix-call table
 * (VMMATE_FFMPEG_DEMUXER) or its decoder entry (VMMATE_FFMPEG_DECODERS). Every failure says why in
 * one stderr line and leaves those formats unsupported.
 */
#ifndef VMMATE_FFMPEG_H
#define VMMATE_FFMPEG_H

#include <dlfcn.h>
#include <limits.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>

#define VMMATE_FFMPEG_GLUE "/vmmate-ffmpeg/winedmo_ffmpeg.so"
/* Bumped when winedmo_ffmpeg.so's contract with winedmo.so changes (engine/media/ffmpeg_abi.c). */
#define VMMATE_FFMPEG_ABI 1

/* The MIME types the subset's demuxer serves (ASF); everything else never loads it. */
static inline int vmmate_ffmpeg_wanted( const char *mime )
{
    return !strcmp( mime, "video/x-ms-asf" ) || !strcmp( mime, "video/x-ms-wmv" ) || !strcmp( mime, "audio/x-ms-wma" );
}

static int vmmate_ffmpeg_same_file( const char *a, const char *b )
{
    struct stat sa, sb;
    return !strcmp( a, b ) || (!stat( a, &sa ) && !stat( b, &sb ) && sa.st_dev == sb.st_dev && sa.st_ino == sb.st_ino);
}

/* Loads vmmate-ffmpeg/winedmo_ffmpeg.so from beside the calling module with every check; the dlopen
   handle, or NULL (with one stderr line naming `what` and why). */
static void *vmmate_ffmpeg_open( const char *what )
{
    static const char name[] = VMMATE_FFMPEG_GLUE;
    unsigned int (*abi)( void );
    char path[PATH_MAX];
    Dl_info info = { 0 }, got = { 0 };
    const char *slash, *why;
    size_t dir;
    void *h;

    if (!dladdr( (void *)vmmate_ffmpeg_open, &info ) || !info.dli_fname || info.dli_fname[0] != '/' ||
        !(slash = strrchr( info.dli_fname, '/' )) || (dir = slash - info.dli_fname) + sizeof(name) > sizeof(path))
    {
        fprintf( stderr, "vmmate media: unusable module path for the FFmpeg backend; %s off\n", what );
        return NULL;
    }
    memcpy( path, info.dli_fname, dir );
    memcpy( path + dir, name, sizeof(name) );
    if (!(h = dlopen( path, RTLD_NOW | RTLD_LOCAL )))
    {
        why = dlerror();
        fprintf( stderr, "vmmate media: cannot load %s (%s); %s off\n", path, why ? why : "unknown", what );
        return NULL;
    }
    abi = (unsigned int (*)( void ))dlsym( h, "vmmate_ffmpeg_glue_abi" );
    /* the module dyld loaded must be the one asked for (DYLD_LIBRARY_PATH cannot substitute it
       for use; its initializers have run by now, which only whoever sets the environment can
       cause) */
    if (!abi || !dladdr( (void *)abi, &got ) || !got.dli_fname || !vmmate_ffmpeg_same_file( got.dli_fname, path ))
    {
        fprintf( stderr, "vmmate media: %s is not vmmate's FFmpeg backend; %s off\n", path, what );
        dlclose( h );
        return NULL;
    }
    if (abi() != VMMATE_FFMPEG_ABI)
    {
        fprintf( stderr, "vmmate media: %s has contract %u (or another FFmpeg than it was built for), this glue needs %u; %s off\n",
                 path, abi(), VMMATE_FFMPEG_ABI, what );
        dlclose( h );
        return NULL;
    }
    return h; /* stays loaded for the life of the process */
}

#ifdef VMMATE_FFMPEG_DEMUXER
static struct process_attach_params vmmate_ffmpeg_attach_params;
static const unixlib_entry_t *vmmate_ffmpeg_table;
static pthread_once_t vmmate_ffmpeg_once = PTHREAD_ONCE_INIT;

static void vmmate_ffmpeg_load( void )
{
    const unixlib_entry_t *table;
    void *h;

    if (!(h = vmmate_ffmpeg_open( "ASF" ))) return;
    if (!(table = dlsym( h, "__wine_unix_call_funcs" )))
    {
        fprintf( stderr, "vmmate media: the FFmpeg backend has no unix-call table; ASF off\n" );
        dlclose( h );
        return;
    }
    if (table[unix_process_attach]( &vmmate_ffmpeg_attach_params ))
    {
        fprintf( stderr, "vmmate media: the FFmpeg backend failed to attach; ASF off\n" );
        dlclose( h );
        return;
    }
    __atomic_store_n( &vmmate_ffmpeg_table, table, __ATOMIC_RELEASE );
}

/* The backend's unix-call table (Wine's winedmo order), or NULL when it is missing or unusable. */
static inline const unixlib_entry_t *vmmate_ffmpeg( void )
{
    pthread_once( &vmmate_ffmpeg_once, vmmate_ffmpeg_load );
    return vmmate_ffmpeg_table;
}
#endif /* VMMATE_FFMPEG_DEMUXER */

#ifdef VMMATE_FFMPEG_DECODERS
static void (*vmmate_ffdec_entry)( void *call );
static pthread_once_t vmmate_ffdec_once = PTHREAD_ONCE_INIT;

static void vmmate_ffdec_load( void )
{
    void (*entry)( void *call );
    void *h;

    if (!(h = vmmate_ffmpeg_open( "WMV/WMA decoding" ))) return;
    if (!(*(void **)&entry = dlsym( h, "vmmate_ffdec_call" )))
    {
        fprintf( stderr, "vmmate media: the FFmpeg backend has no decoders; WMV/WMA decoding off\n" );
        dlclose( h );
        return;
    }
    __atomic_store_n( &vmmate_ffdec_entry, entry, __ATOMIC_RELEASE );
}

/* The subset's decoder entry (engine/media/ffdec.c), or NULL. */
static inline void (*vmmate_ffdec( void ))( void *call )
{
    pthread_once( &vmmate_ffdec_once, vmmate_ffdec_load );
    return vmmate_ffdec_entry;
}
#endif /* VMMATE_FFMPEG_DECODERS */

#endif /* VMMATE_FFMPEG_H */
