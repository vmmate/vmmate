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
 * The boundary between winemagic's LGPL glue (winemagic.so: glue.c, gl.c) and vmmate's display
 * core, a separate dynamic library (libvmmate_display.dylib, closed) installed beside it. The glue
 * never links the core: magic_init loads it once, from the directory winemagic.so itself was
 * loaded from (never through a search path), checks the boundary's version and resolves every
 * entry point of vmmate_display_api.h by name. The glue then calls them through
 * vmmate_display.<name> (one pointer each, resolved once: no lookup on the present or blit paths).
 * Without the library, or with another version of it, the driver does not start and says why on
 * stderr; Wine keeps its null display driver.
 */
#ifndef VMMATE_DISPLAY_H
#define VMMATE_DISPLAY_H

#define VMM_FN( ret, name, params )
#include "vmmate_display_api.h"  /* its types */
#undef VMM_FN

/* Bumped whenever an entry point of vmmate_display_api.h changes (crates/vmmate-display GLUE_ABI). */
#define VMMATE_DISPLAY_ABI 7
#define VMMATE_DISPLAY_LIB "libvmmate_display.dylib"

struct vmmate_display_api
{
#define VMM_FN( ret, name, params ) ret (*name) params;
#include "vmmate_display_api.h"
#undef VMM_FN
};

/* The core's entry points, filled by vmmate_display_load; all NULL until it succeeded. */
extern struct vmmate_display_api vmmate_display __attribute__((visibility("hidden")));

/* Loads the core once per process (later calls return the first result): 1 when every entry
   point is resolved, 0 (with a message on stderr) when not. */
int vmmate_display_load( void ) __attribute__((visibility("hidden")));

#ifdef VMMATE_DISPLAY_LOADER  /* defined by exactly one file of the module (glue.c) */
#include <dlfcn.h>
#include <limits.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>

struct vmmate_display_api vmmate_display;

/* 1 when a and b name the same file (dyld may report a path with its symlinks resolved) */
static int vmmate_display_same_file( const char *a, const char *b )
{
    struct stat sa, sb;
    return !strcmp( a, b ) || (!stat( a, &sa ) && !stat( b, &sb ) && sa.st_dev == sb.st_dev && sa.st_ino == sb.st_ino);
}
static int vmmate_display_loaded;
static pthread_once_t vmmate_display_once = PTHREAD_ONCE_INIT;

static void vmmate_display_load_once( void )
{
    static const char name[] = "/" VMMATE_DISPLAY_LIB;
    struct vmmate_display_api t;
    unsigned int (*version)( void );
    const char *slash, *missing;
    char path[PATH_MAX];
    Dl_info info = { 0 }, got = { 0 };
    size_t dir;
    void *h;

    /* the directory winemagic.so was loaded from */
    if (!dladdr( (void *)vmmate_display_load_once, &info ) || !info.dli_fname)
    {
        fprintf( stderr, "winemagic: cannot find the path of winemagic.so; display driver disabled\n" );
        return;
    }
    /* an absolute path only: a relative one would resolve against the current directory */
    if (info.dli_fname[0] != '/' || !(slash = strrchr( info.dli_fname, '/' )) ||
        (dir = slash - info.dli_fname) + sizeof(name) > sizeof(path))
    {
        fprintf( stderr, "winemagic: unusable module path %s; display driver disabled\n", info.dli_fname );
        return;
    }
    memcpy( path, info.dli_fname, dir );
    memcpy( path + dir, name, sizeof(name) );
    if (!(h = dlopen( path, RTLD_NOW | RTLD_LOCAL )))
    {
        fprintf( stderr, "winemagic: cannot load %s (%s); display driver disabled\n", path, dlerror() );
        return;
    }
    version = (unsigned int (*)( void ))dlsym( h, "vmmate_display_abi_version" );
    /* the library dyld loaded must be the one asked for: DYLD_LIBRARY_PATH can put another file
       of the same name first (dlopen(3); hardened processes ignore it) */
    if (!version || !dladdr( (void *)version, &got ) || !got.dli_fname ||
        !vmmate_display_same_file( got.dli_fname, path ))
    {
        fprintf( stderr, "winemagic: %s is not vmmate's display library (loaded %s); display driver disabled\n",
                 path, version && got.dli_fname ? got.dli_fname : "no boundary version" );
        goto fail;
    }
    if (version() != VMMATE_DISPLAY_ABI)
    {
        fprintf( stderr, "winemagic: %s has boundary version %u, this driver needs %u; display driver disabled\n",
                 path, version(), VMMATE_DISPLAY_ABI );
        goto fail;
    }
#define VMM_FN( ret, name, params ) \
    if (!(*(void **)&t.name = dlsym( h, "vmm_" #name ))) { missing = "vmm_" #name; goto missing; }
#include "vmmate_display_api.h"
#undef VMM_FN
    vmmate_display = t;
    __atomic_store_n( &vmmate_display_loaded, 1, __ATOMIC_RELEASE );  /* after the table */
    return;  /* the library stays loaded for the life of the process */
missing:
    fprintf( stderr, "winemagic: %s has no %s; display driver disabled\n", path, missing );
fail:
    dlclose( h );
}

/* 1 once the table is complete (any thread; the load itself runs in magic_init) */
static inline int vmmate_display_ready( void )
{
    return __atomic_load_n( &vmmate_display_loaded, __ATOMIC_ACQUIRE );
}

int vmmate_display_load( void )
{
    pthread_once( &vmmate_display_once, vmmate_display_load_once );
    return vmmate_display_ready();
}
#endif /* VMMATE_DISPLAY_LOADER */

#endif /* VMMATE_DISPLAY_H */
