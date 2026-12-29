/*
 * hx.c: the oracle's heap DLL front (crates/vmmate-heap/oracle). Built three times into a DLL named
 * hx.dll: with HX=vmh_ over vmmate-heap (glue/vmmate_heap_glue.c + the Rust staticlib), with HX=w11_
 * over Wine 11.0's own dlls/ntdll/heap.c compiled with its exports renamed, and with HX=w11_ HX_VMP
 * over that heap.c with the engine's vmmate-heap patch applied (its exports dispatch to the glue). Wine's kernel32 heap test
 * is compiled once with redirect.h, so the two runs differ only in the heap implementation.
 *
 * The kernel32 wrappers follow Wine 11.0 dlls/kernelbase/memory.c.
 *
 * SPDX-License-Identifier: LGPL-2.1-or-later
 */
#include <stdarg.h>
#include <string.h>

#include "ntstatus.h"
#define WIN32_NO_STATUS
#include "windef.h"
#include "winbase.h"
#include "winternl.h"

#define CAT2(a, b) a##b
#define CAT(a, b) CAT2(a, b)
#define R(f) CAT(HX, f)

HANDLE WINAPI R(RtlCreateHeap)( ULONG, void *, SIZE_T, SIZE_T, void *, RTL_HEAP_PARAMETERS * );
HANDLE WINAPI R(RtlDestroyHeap)( HANDLE );
void * WINAPI R(RtlAllocateHeap)( HANDLE, ULONG, SIZE_T );
BOOLEAN WINAPI R(RtlFreeHeap)( HANDLE, ULONG, void * );
void * WINAPI R(RtlReAllocateHeap)( HANDLE, ULONG, void *, SIZE_T );
SIZE_T WINAPI R(RtlSizeHeap)( HANDLE, ULONG, const void * );
BOOLEAN WINAPI R(RtlValidateHeap)( HANDLE, ULONG, const void * );
NTSTATUS WINAPI R(RtlWalkHeap)( HANDLE, void * );
BOOLEAN WINAPI R(RtlLockHeap)( HANDLE );
BOOLEAN WINAPI R(RtlUnlockHeap)( HANDLE );
ULONG WINAPI R(RtlCompactHeap)( HANDLE, ULONG );
NTSTATUS WINAPI R(RtlQueryHeapInformation)( HANDLE, HEAP_INFORMATION_CLASS, void *, SIZE_T, SIZE_T * );
NTSTATUS WINAPI R(RtlSetHeapInformation)( HANDLE, HEAP_INFORMATION_CLASS, void *, SIZE_T );
BOOLEAN WINAPI R(RtlGetUserInfoHeap)( HANDLE, ULONG, void *, void **, ULONG * );
BOOLEAN WINAPI R(RtlSetUserValueHeap)( HANDLE, ULONG, void *, void * );
BOOLEAN WINAPI R(RtlSetUserFlagsHeap)( HANDLE, ULONG, void *, ULONG, ULONG );
ULONG WINAPI R(RtlGetProcessHeaps)( ULONG, HANDLE * );

#ifdef HX_VMH
BOOL vmh_decide(void);
void vmh_tls_init(void);
void vmh_thread_detach(void);
#else
void heap_thread_detach(void);
#endif
#ifdef HX_VMP
void vmh_tls_init(void);
#endif

#define EXPORT __declspec(dllexport)

static HANDLE process_heap;

static BOOL set_ntstatus( NTSTATUS status )
{
    if (status) SetLastError( RtlNtStatusToDosError( status ));
    return !status;
}

EXPORT NTSTATUS WINAPI hx_RtlWalkHeap( HANDLE heap, void *entry ) { return R(RtlWalkHeap)( heap, entry ); }
EXPORT HANDLE WINAPI hx_GetProcessHeap(void) { return process_heap; }
EXPORT DWORD WINAPI hx_GetProcessHeaps( DWORD count, HANDLE *heaps ) { return R(RtlGetProcessHeaps)( count, heaps ); }

EXPORT HANDLE WINAPI hx_HeapCreate( DWORD flags, SIZE_T init_size, SIZE_T max_size )
{
    HANDLE ret = R(RtlCreateHeap)( flags, NULL, max_size, init_size, NULL, NULL );
    if (!ret) SetLastError( ERROR_NOT_ENOUGH_MEMORY );
    return ret;
}

EXPORT BOOL WINAPI hx_HeapDestroy( HANDLE heap )
{
    if (!R(RtlDestroyHeap)( heap )) return TRUE;
    SetLastError( ERROR_INVALID_HANDLE );
    return FALSE;
}

EXPORT LPVOID WINAPI hx_HeapAlloc( HANDLE heap, DWORD flags, SIZE_T size ) { return R(RtlAllocateHeap)( heap, flags, size ); }
EXPORT BOOL WINAPI hx_HeapFree( HANDLE heap, DWORD flags, LPVOID ptr ) { return R(RtlFreeHeap)( heap, flags, ptr ); }
EXPORT LPVOID WINAPI hx_HeapReAlloc( HANDLE heap, DWORD flags, LPVOID ptr, SIZE_T size ) { return R(RtlReAllocateHeap)( heap, flags, ptr, size ); }
EXPORT SIZE_T WINAPI hx_HeapSize( HANDLE heap, DWORD flags, LPCVOID ptr ) { return R(RtlSizeHeap)( heap, flags, ptr ); }
EXPORT BOOL WINAPI hx_HeapValidate( HANDLE heap, DWORD flags, LPCVOID ptr ) { return R(RtlValidateHeap)( heap, flags, ptr ); }
EXPORT SIZE_T WINAPI hx_HeapCompact( HANDLE heap, DWORD flags ) { return R(RtlCompactHeap)( heap, flags ); }
EXPORT BOOL WINAPI hx_HeapLock( HANDLE heap ) { return R(RtlLockHeap)( heap ); }
EXPORT BOOL WINAPI hx_HeapUnlock( HANDLE heap ) { return R(RtlUnlockHeap)( heap ); }

EXPORT BOOL WINAPI hx_HeapQueryInformation( HANDLE heap, HEAP_INFORMATION_CLASS info_class, PVOID info, SIZE_T size, PSIZE_T size_out )
{
    return set_ntstatus( R(RtlQueryHeapInformation)( heap, info_class, info, size, size_out ));
}

EXPORT BOOL WINAPI hx_HeapSetInformation( HANDLE heap, HEAP_INFORMATION_CLASS infoclass, PVOID info, SIZE_T size )
{
    return set_ntstatus( R(RtlSetHeapInformation)( heap, infoclass, info, size ));
}

struct rtl_heap_entry
{
    LPVOID lpData;
    SIZE_T cbData;
    BYTE cbOverhead;
    BYTE iRegionIndex;
    WORD wFlags;
    union {
        struct { HANDLE hMem; DWORD dwReserved[3]; } Block;
        struct { DWORD dwCommittedSize; DWORD dwUnCommittedSize; LPVOID lpFirstBlock; LPVOID lpLastBlock; } Region;
    };
};

#define RTL_HEAP_ENTRY_BUSY         0x0001
#define RTL_HEAP_ENTRY_REGION       0x0002
#define RTL_HEAP_ENTRY_UNCOMMITTED  0x1000

EXPORT BOOL WINAPI hx_HeapWalk( HANDLE heap, PROCESS_HEAP_ENTRY *entry )
{
    struct rtl_heap_entry rtl_entry = {0};
    NTSTATUS status;

    if (!entry) return set_ntstatus( STATUS_INVALID_PARAMETER );

    rtl_entry.lpData = entry->lpData;
    rtl_entry.cbData = entry->cbData;
    rtl_entry.cbOverhead = entry->cbOverhead;
    rtl_entry.iRegionIndex = entry->iRegionIndex;

    if (entry->wFlags & PROCESS_HEAP_ENTRY_BUSY) rtl_entry.wFlags |= RTL_HEAP_ENTRY_BUSY;
    if (entry->wFlags & PROCESS_HEAP_REGION) rtl_entry.wFlags |= RTL_HEAP_ENTRY_REGION;
    if (entry->wFlags & PROCESS_HEAP_UNCOMMITTED_RANGE) rtl_entry.wFlags |= RTL_HEAP_ENTRY_UNCOMMITTED;
    memcpy( &rtl_entry.Region, &entry->Region, sizeof(entry->Region) );

    if (!(status = R(RtlWalkHeap)( heap, &rtl_entry )))
    {
        entry->lpData = rtl_entry.lpData;
        entry->cbData = rtl_entry.cbData;
        entry->cbOverhead = rtl_entry.cbOverhead;
        entry->iRegionIndex = rtl_entry.iRegionIndex;

        if (rtl_entry.wFlags & RTL_HEAP_ENTRY_BUSY) entry->wFlags = PROCESS_HEAP_ENTRY_BUSY;
        else if (rtl_entry.wFlags & RTL_HEAP_ENTRY_REGION) entry->wFlags = PROCESS_HEAP_REGION;
        else if (rtl_entry.wFlags & RTL_HEAP_ENTRY_UNCOMMITTED) entry->wFlags = PROCESS_HEAP_UNCOMMITTED_RANGE;
        else entry->wFlags = 0;

        memcpy( &entry->Region, &rtl_entry.Region, sizeof(entry->Region) );
    }

    return set_ntstatus( status );
}

EXPORT BOOL WINAPI hx_HeapSummary( HANDLE heap, DWORD flags, LPHEAP_SUMMARY heap_summary )
{
    SIZE_T allocated = 0, committed = 0, uncommitted = 0;
    PROCESS_HEAP_ENTRY entry;

    if (heap_summary->cb != sizeof(*heap_summary))
    {
        SetLastError( ERROR_INVALID_PARAMETER );
        return FALSE;
    }
    memset( &entry, 0, sizeof(entry) );
    if (!hx_HeapLock( heap )) return FALSE;
    while (hx_HeapWalk( heap, &entry ))
    {
        if (entry.wFlags & PROCESS_HEAP_ENTRY_BUSY) allocated += entry.cbData;
        else if (entry.wFlags & PROCESS_HEAP_REGION)
        {
            committed += entry.Region.dwCommittedSize;
            uncommitted += entry.Region.dwUnCommittedSize;
        }
    }
    if (GetLastError() != ERROR_NO_MORE_ITEMS)
    {
        hx_HeapUnlock( heap );
        return FALSE;
    }
    hx_HeapUnlock( heap );
    heap_summary->cbAllocated = allocated;
    heap_summary->cbCommitted = committed;
    heap_summary->cbReserved = committed + uncommitted;
    heap_summary->cbMaxReserve = heap_summary->cbReserved;
    return TRUE;
}

static BOOLEAN WINAPI hx_RtlGetUserInfoHeap( HANDLE h, ULONG f, void *p, void **v, ULONG *uf ) { return R(RtlGetUserInfoHeap)( h, f, p, v, uf ); }
static BOOLEAN WINAPI hx_RtlSetUserValueHeap( HANDLE h, ULONG f, void *p, void *v ) { return R(RtlSetUserValueHeap)( h, f, p, v ); }
static BOOLEAN WINAPI hx_RtlSetUserFlagsHeap( HANDLE h, ULONG f, void *p, ULONG c, ULONG s ) { return R(RtlSetUserFlagsHeap)( h, f, p, c, s ); }

static const struct { const char *name; void *func; } redirects[] =
{
    { "HeapAlloc", hx_HeapAlloc },
    { "HeapReAlloc", hx_HeapReAlloc },
    { "HeapFree", hx_HeapFree },
    { "HeapSize", hx_HeapSize },
    { "HeapCreate", hx_HeapCreate },
    { "HeapDestroy", hx_HeapDestroy },
    { "HeapValidate", hx_HeapValidate },
    { "HeapWalk", hx_HeapWalk },
    { "HeapLock", hx_HeapLock },
    { "HeapUnlock", hx_HeapUnlock },
    { "HeapCompact", hx_HeapCompact },
    { "HeapSummary", hx_HeapSummary },
    { "HeapQueryInformation", hx_HeapQueryInformation },
    { "HeapSetInformation", hx_HeapSetInformation },
    { "GetProcessHeap", hx_GetProcessHeap },
    { "GetProcessHeaps", hx_GetProcessHeaps },
    { "RtlGetUserInfoHeap", hx_RtlGetUserInfoHeap },
    { "RtlSetUserValueHeap", hx_RtlSetUserValueHeap },
    { "RtlSetUserFlagsHeap", hx_RtlSetUserFlagsHeap },
};

EXPORT FARPROC WINAPI hx_GetProcAddress( HMODULE module, LPCSTR name )
{
    unsigned int i;
    if ((ULONG_PTR)name >> 16)
        for (i = 0; i < ARRAY_SIZE(redirects); i++)
            if (!strcmp( name, redirects[i].name )) return (FARPROC)redirects[i].func;
    return GetProcAddress( module, name );
}

BOOL WINAPI DllMain( HINSTANCE inst, DWORD reason, void *reserved )
{
    switch (reason)
    {
    case DLL_PROCESS_ATTACH:
#ifdef HX_VMH
        vmh_decide();
#endif
        process_heap = R(RtlCreateHeap)( HEAP_GROWABLE, NULL, 0, 0, NULL, NULL );
#if defined(HX_VMH) || defined(HX_VMP)
        vmh_tls_init();
#endif
        break;
    case DLL_THREAD_DETACH:
#ifdef HX_VMH
        vmh_thread_detach();
#else
        heap_thread_detach();
#endif
        break;
    }
    return TRUE;
}
