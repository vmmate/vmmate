/*
 * vmmate_heap.h: the C ABI of vmmate-heap (crates/vmmate-heap/src/capi.rs), the Windows heap in Rust
 * linked into ntdll.dll. Checked against the Rust exports by crates/vmmate-heap/tests/ffi_header.rs.
 *
 * SPDX-License-Identifier: LGPL-2.1-or-later
 */
#ifndef VMMATE_HEAP_H
#define VMMATE_HEAP_H

#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Host services, installed once (vmmate_heap_init); every pointer is called with the C convention. */
struct vmmate_heap_os
{
    void *(*reserve)( size_t size, int exec );               /* 64 KiB aligned, no access; NULL on failure */
    int (*commit)( void *addr, size_t size, int exec );       /* read-write(-execute), zero-filled; nonzero on success */
    void (*decommit)( void *addr, size_t size );
    void (*release)( void *addr, size_t size );               /* a whole reservation */
    unsigned int (*thread_id)( void );                         /* nonzero, unique among live threads */
    void (*wait)( const unsigned int *addr, unsigned int expected, unsigned int timeout_ms );  /* while *addr == expected,
                                                               at most timeout_ms (~0u: forever); may return early */
    void (*wake)( const unsigned int *addr );                 /* every waiter */
    void (*wake_one)( const unsigned int *addr );             /* one waiter */
    void **(*tls)( void );                                     /* this thread's cache slot, or NULL */
    size_t page_size;
};

int vmmate_heap_init( const struct vmmate_heap_os *os );
/* offsetof(TEB, TlsSlots[i]) of os->tls(); teb_tsd: aarch64/ARM64EC read the TEB from TSD slot 6
 * (WINE_ARM64_TEB_TSD) instead of x18. Ignored unless the slot it names is os->tls() on this thread. */
void vmmate_heap_set_teb_slot( size_t teb_offset, int teb_tsd );
void *vmmate_heap_create( unsigned int flags, void *addr, size_t total, size_t commit, unsigned int global_flags );
int vmmate_heap_is_ours( void *heap );
unsigned int vmmate_heap_flags( void *heap );
void *vmmate_heap_process_heap( void );
void *vmmate_heap_destroy( void *heap );
void *vmmate_heap_alloc( void *heap, unsigned int flags, size_t size, unsigned int *status );
unsigned int vmmate_heap_free( void *heap, unsigned int flags, void *ptr );
void *vmmate_heap_realloc( void *heap, unsigned int flags, void *ptr, size_t size, unsigned int *status );
size_t vmmate_heap_size( void *heap, unsigned int flags, const void *ptr, unsigned int *status );
int vmmate_heap_validate( void *heap, unsigned int flags, const void *ptr );
unsigned int vmmate_heap_walk( void *heap, void *entry );   /* struct rtl_heap_entry */
int vmmate_heap_lock( void *heap );
int vmmate_heap_unlock( void *heap );
size_t vmmate_heap_compact( void *heap, unsigned int flags );
unsigned int vmmate_heap_query_info( void *heap, unsigned int info_class, void *info, size_t size_in, size_t *size_out );
unsigned int vmmate_heap_set_info( void *heap, unsigned int info_class, const void *info, size_t size );
int vmmate_heap_get_user_info( void *heap, unsigned int flags, const void *ptr, void **user_value,
                               unsigned int *user_flags, unsigned int *status );
int vmmate_heap_set_user_value( void *heap, unsigned int flags, void *ptr, void *user_value );
int vmmate_heap_set_user_flags( void *heap, unsigned int flags, void *ptr, unsigned int clear, unsigned int set,
                                unsigned int *status );
unsigned int vmmate_heap_process_heaps( unsigned int count, void **heaps );
void vmmate_heap_set_lcache( int on );
void vmmate_heap_lcache_stats( size_t *out );
void vmmate_heap_thread_detach( void );
/* The x64 JIT's leaves: out[0] alloc, out[1] free; returns their ABI version, 0 when this face has none. */
unsigned int vmmate_heap_x64_leaves( const void **out );

#ifdef __cplusplus
}
#endif

#endif /* VMMATE_HEAP_H */
