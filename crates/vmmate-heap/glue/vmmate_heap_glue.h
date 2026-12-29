/*
 * vmmate_heap_glue.h: what Wine's ntdll heap.c and loader.c call in vmmate_heap_glue.c
 * (installed as dlls/ntdll/vmmate_heap_glue.h by engine/patches-arm64ec/0083-ntdll-vmmate-heap.patch).
 *
 * SPDX-License-Identifier: LGPL-2.1-or-later
 */
#ifndef VMMATE_HEAP_GLUE_H
#define VMMATE_HEAP_GLUE_H

#include "vmmate_heap.h"

#ifndef HEAP_GENERATE_EXCEPTIONS
#define HEAP_GENERATE_EXCEPTIONS 0x00000004
#endif

extern BOOL vmh_enabled;
extern BOOL vmh_foreign;
BOOL vmh_decide(void);
BOOL vmh_decline( ULONG flags, void *addr );
void vmh_tls_init(void);
BOOL vmh_ours( HANDLE heap );

/* heap.c's exports go to vmmate-heap while it is on: every handle, unless vmh_decline let Wine
 * create a heap, then only the handles that are ours. */
static inline BOOL vmh_dispatch( HANDLE heap )
{
    return vmh_enabled && (!vmh_foreign || vmh_ours( heap ));
}

/* Report a vmmate-heap status as Wine's heap_set_status does. */
static inline void vmh_status( HANDLE heap, ULONG flags, unsigned int status )
{
    if (!status) return;
    if (status == STATUS_NO_MEMORY && ((flags | vmmate_heap_flags( heap )) & HEAP_GENERATE_EXCEPTIONS))
        RtlRaiseStatus( status );
    RtlSetLastWin32ErrorAndNtStatusFromNtStatus( status );
}

/* The hot exports, inlined into heap.c's RtlAllocateHeap, RtlFreeHeap, RtlReAllocateHeap and
 * RtlSizeHeap so a call reaches the crate without another function in between. */
static inline void *vmh_alloc( HANDLE heap, ULONG flags, SIZE_T size )
{
    unsigned int status;
    void *ret = vmmate_heap_alloc( heap, flags, size, &status );
    if (status) vmh_status( heap, flags, status );
    return ret;
}

static inline BOOLEAN vmh_free( HANDLE heap, ULONG flags, void *ptr )
{
    unsigned int status;
    if (!ptr) return TRUE;
    status = vmmate_heap_free( heap, flags, ptr );
    if (status) vmh_status( heap, flags, status );
    return !status;
}

static inline void *vmh_realloc( HANDLE heap, ULONG flags, void *ptr, SIZE_T size )
{
    unsigned int status;
    void *ret;
    if (!ptr) return NULL;
    ret = vmmate_heap_realloc( heap, flags, ptr, size, &status );
    if (status) vmh_status( heap, flags, status );
    return ret;
}

static inline SIZE_T vmh_size( HANDLE heap, ULONG flags, const void *ptr )
{
    unsigned int status;
    SIZE_T ret = vmmate_heap_size( heap, flags, ptr, &status );
    if (status) vmh_status( heap, flags, status );
    return ret;
}
void vmh_thread_detach(void);

HANDLE WINAPI vmh_RtlCreateHeap( ULONG flags, void *addr, SIZE_T total_size, SIZE_T commit_size, void *lock,
                                 RTL_HEAP_PARAMETERS *params );
HANDLE WINAPI vmh_RtlDestroyHeap( HANDLE heap );
void * WINAPI vmh_RtlAllocateHeap( HANDLE heap, ULONG flags, SIZE_T size );
BOOLEAN WINAPI vmh_RtlFreeHeap( HANDLE heap, ULONG flags, void *ptr );
void * WINAPI vmh_RtlReAllocateHeap( HANDLE heap, ULONG flags, void *ptr, SIZE_T size );
SIZE_T WINAPI vmh_RtlSizeHeap( HANDLE heap, ULONG flags, const void *ptr );
BOOLEAN WINAPI vmh_RtlValidateHeap( HANDLE heap, ULONG flags, const void *ptr );
NTSTATUS WINAPI vmh_RtlWalkHeap( HANDLE heap, void *entry );
BOOLEAN WINAPI vmh_RtlLockHeap( HANDLE heap );
BOOLEAN WINAPI vmh_RtlUnlockHeap( HANDLE heap );
ULONG WINAPI vmh_RtlCompactHeap( HANDLE heap, ULONG flags );
NTSTATUS WINAPI vmh_RtlQueryHeapInformation( HANDLE heap, HEAP_INFORMATION_CLASS info_class, void *info,
                                             SIZE_T size_in, SIZE_T *size_out );
NTSTATUS WINAPI vmh_RtlSetHeapInformation( HANDLE heap, HEAP_INFORMATION_CLASS info_class, void *info, SIZE_T size );
BOOLEAN WINAPI vmh_RtlGetUserInfoHeap( HANDLE heap, ULONG flags, void *ptr, void **user_value, ULONG *user_flags );
BOOLEAN WINAPI vmh_RtlSetUserValueHeap( HANDLE heap, ULONG flags, void *ptr, void *user_value );
BOOLEAN WINAPI vmh_RtlSetUserFlagsHeap( HANDLE heap, ULONG flags, void *ptr, ULONG clear, ULONG set );
ULONG WINAPI vmh_RtlGetProcessHeaps( ULONG count, HANDLE *heaps );

#endif /* VMMATE_HEAP_GLUE_H */
