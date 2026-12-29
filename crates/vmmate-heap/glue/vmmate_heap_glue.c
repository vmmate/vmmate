/*
 * vmmate_heap_glue.c: Wine ntdll's side of vmmate-heap (crates/vmmate-heap, docs/designs/rust-heap.md).
 *
 * On 64-bit every heap of the process is a vmmate-heap heap unless VMMATE_HEAP is set to the
 * exact single-character value "0" (any other value or unset leaves it on); 32-bit (i386 under
 * WoW64) opts in only with the exact value "1". Decided when the process heap is created; when
 * off this file does nothing and Wine's heap.c runs.
 * heap.c forwards each Rtl*Heap export here while vmh is on (vmh_dispatch: every handle, unless a
 * declined RtlCreateHeap made a Wine heap, vmh_decline); the Rust side refuses handles that are not
 * its heaps. It returns NTSTATUS codes; this file reports them as Wine's heap_set_status does.
 *
 * Built into ntdll.dll (engine/patches-arm64ec/0083-ntdll-vmmate-heap.patch adds it as dlls/ntdll/vmmate_heap.c) and, with
 * VMH_SHIM defined, into the oracle's vmh.dll (crates/vmmate-heap/oracle), where the Rtl* functions
 * are exported directly.
 *
 * SPDX-License-Identifier: LGPL-2.1-or-later
 */

#include <stdarg.h>

#include "ntstatus.h"
#define WIN32_NO_STATUS
#include "windef.h"
#include "winbase.h"
#include "winternl.h"
#include "vmmate_heap.h"
#include "vmmate_heap_glue.h"
#include "wine/debug.h"

WINE_DEFAULT_DEBUG_CHANNEL(heap);

#ifdef VMH_SHIM
#define VMH_API __declspec(dllexport) WINAPI
#else
#define VMH_API WINAPI
#endif

NTSTATUS WINAPI RtlWaitOnAddress( const void *addr, const void *cmp, SIZE_T size, const LARGE_INTEGER *timeout );
void WINAPI RtlWakeAddressAll( const void *addr );
void WINAPI RtlWakeAddressSingle( const void *addr );
ULONG WINAPI RtlGetNtGlobalFlags(void);
void WINAPI RtlSetLastWin32ErrorAndNtStatusFromNtStatus( NTSTATUS status );
void DECLSPEC_NORETURN WINAPI RtlRaiseStatus( NTSTATUS status );

#ifndef HEAP_VALIDATE_PARAMS
#define HEAP_VALIDATE_PARAMS 0x40000000
#endif

BOOL vmh_enabled;
BOOL vmh_foreign;
static ULONG vmh_tls = ~0u;

#ifndef VMH_SHIM
/* What the x64 JIT binds HeapAlloc/HeapFree call sites with (docs/designs/x64-heap-binding.md):
 * exported as data from the ARM64EC side (ntdll.spec), filled by vmh_tls_init, enabled last. */
struct vmh_x64_abi
{
    UINT version;          /* the leaves' ABI version (vmmate_heap_x64_leaves) */
    UINT enabled;          /* nonzero once the fields below are set */
    ULONG_PTR teb_slot;    /* offsetof(TEB, TlsSlots[i]) of the thread-cache slot */
    ULONG_PTR alloc_leaf;
    ULONG_PTR free_leaf;
};
struct vmh_x64_abi vmmate_heap_x64_abi;
#endif

static void *vmh_reserve( size_t size, int exec )
{
    void *addr = NULL;
    SIZE_T s = size;
    if (NtAllocateVirtualMemory( NtCurrentProcess(), &addr, 0, &s, MEM_RESERVE,
                                 exec ? PAGE_EXECUTE_READWRITE : PAGE_READWRITE )) return NULL;
    return addr;
}

static int vmh_commit( void *addr, size_t size, int exec )
{
    SIZE_T s = size;
    return !NtAllocateVirtualMemory( NtCurrentProcess(), &addr, 0, &s, MEM_COMMIT,
                                     exec ? PAGE_EXECUTE_READWRITE : PAGE_READWRITE );
}

static void vmh_decommit( void *addr, size_t size )
{
    SIZE_T s = size;
    NtFreeVirtualMemory( NtCurrentProcess(), &addr, &s, MEM_DECOMMIT );
}

static void vmh_release( void *addr, size_t size )
{
    SIZE_T s = 0;
    NtFreeVirtualMemory( NtCurrentProcess(), &addr, &s, MEM_RELEASE );
}

static unsigned int vmh_thread_id(void)
{
    return HandleToULong( NtCurrentTeb()->ClientId.UniqueThread );
}

static void vmh_wait( const unsigned int *addr, unsigned int expected, unsigned int timeout_ms )
{
    LARGE_INTEGER timeout;

    timeout.QuadPart = -(LONGLONG)timeout_ms * 10000;
    RtlWaitOnAddress( addr, &expected, sizeof(expected), timeout_ms == ~0u ? NULL : &timeout );
}

static void vmh_wake( const unsigned int *addr )
{
    RtlWakeAddressAll( addr );
}

static void vmh_wake_one( const unsigned int *addr )
{
    RtlWakeAddressSingle( addr );
}

static void **vmh_tls_slot(void)
{
    ULONG i = vmh_tls;
    if (i >= ARRAY_SIZE( NtCurrentTeb()->TlsSlots )) return NULL;
    return &NtCurrentTeb()->TlsSlots[i];
}

static struct vmmate_heap_os vmh_os =
{
    vmh_reserve, vmh_commit, vmh_decommit, vmh_release, vmh_thread_id, vmh_wait, vmh_wake, vmh_wake_one, vmh_tls_slot, 0x1000
};

/* Decide once, before the process heap exists (single-threaded then). */
BOOL vmh_decide(void)
{
    static BOOL decided;
    SYSTEM_BASIC_INFORMATION sbi;

    if (decided) return vmh_enabled;
    decided = TRUE;
#ifndef VMH_SHIM
    {
        static const WCHAR nameW[] = {'V','M','M','A','T','E','_','H','E','A','P',0};
        WCHAR buf[4];
        UNICODE_STRING name, value;
        NTSTATUS status;

        RtlInitUnicodeString( &name, nameW );
        value.Length = 0;
        value.MaximumLength = sizeof(buf);
        value.Buffer = buf;
        status = RtlQueryEnvironmentVariable_U( NULL, &name, &value );
#ifdef _WIN64
        if (!status && value.Length == sizeof(WCHAR) && buf[0] == '0') return FALSE;
#else
        if (status || value.Length != sizeof(WCHAR) || buf[0] != '1') return FALSE;
#endif
    }
#endif
    if (!NtQuerySystemInformation( SystemBasicInformation, &sbi, sizeof(sbi), NULL ) && sbi.PageSize >= 0x1000)
        vmh_os.page_size = sbi.PageSize;
    vmh_enabled = vmmate_heap_init( &vmh_os );
#ifndef VMH_SHIM
    if (vmh_enabled)
    {
        /* J3: VMMATE_HEAP_LCACHE=0 keeps no released large region for reuse */
        static const WCHAR lcW[] = {'V','M','M','A','T','E','_','H','E','A','P','_','L','C','A','C','H','E',0};
        WCHAR buf[4];
        UNICODE_STRING name, value;

        RtlInitUnicodeString( &name, lcW );
        value.Length = 0;
        value.MaximumLength = sizeof(buf);
        value.Buffer = buf;
        if (!RtlQueryEnvironmentVariable_U( NULL, &name, &value ) && value.Length == sizeof(WCHAR) && buf[0] == '0')
            vmmate_heap_set_lcache( 0 );
    }
#endif
    return vmh_enabled;
}

/* The thread caches need a TLS slot: called once the PEB's TLS bitmap is set up. */
void vmh_tls_init(void)
{
    ULONG i;

    if (!vmh_enabled || vmh_tls != ~0u) return;
#ifdef VMH_SHIM
    i = TlsAlloc();
#else
    RtlAcquirePebLock();
    i = RtlFindClearBitsAndSet( NtCurrentTeb()->Peb->TlsBitmap, 1, 1 );
    RtlReleasePebLock();
#endif
    if (i >= ARRAY_SIZE( NtCurrentTeb()->TlsSlots )) return;
    vmh_tls = i;
    /* aarch64 and ARM64EC builds of this engine keep the TEB in TSD slot 6, not x18 (NtCurrentTeb) */
#if (defined(__aarch64__) || defined(__arm64ec__)) && defined(WINE_ARM64_TEB_TSD)
    vmmate_heap_set_teb_slot( FIELD_OFFSET( TEB, TlsSlots ) + i * sizeof(void *), 1 );
#else
    vmmate_heap_set_teb_slot( FIELD_OFFSET( TEB, TlsSlots ) + i * sizeof(void *), 0 );
#endif
#if defined(__arm64ec__) && !defined(VMH_SHIM)
    {
        const void *leaf[2];
        UINT version = vmmate_heap_x64_leaves( leaf );

        if (version)
        {
            vmmate_heap_x64_abi.version = version;
            vmmate_heap_x64_abi.teb_slot = FIELD_OFFSET( TEB, TlsSlots ) + i * sizeof(void *);
            vmmate_heap_x64_abi.alloc_leaf = (ULONG_PTR)leaf[0];
            vmmate_heap_x64_abi.free_leaf = (ULONG_PTR)leaf[1];
            __atomic_store_n( &vmmate_heap_x64_abi.enabled, 1, __ATOMIC_RELEASE );
        }
    }
#endif
}

/* RtlCreateHeap options vmmate-heap does not take: Wine's heap.c creates that heap instead, and from
 * then on heap.c asks vmh_ours for every handle (vmh_dispatch). Only a caller-supplied base that is
 * not 64 KiB aligned (the radix map works in allocation-granularity units). */
BOOL vmh_decline( ULONG flags, void *addr )
{
    if (!((ULONG_PTR)addr & 0xffff)) return FALSE;
    FIXME( "heap at unaligned base %p (flags %#lx): Wine's heap\n", addr, (unsigned long)flags );
    vmh_foreign = TRUE;
    return TRUE;
}

BOOL vmh_ours( HANDLE heap )
{
    return vmh_enabled && vmmate_heap_is_ours( heap );
}

HANDLE VMH_API vmh_RtlCreateHeap( ULONG flags, void *addr, SIZE_T total_size, SIZE_T commit_size,
                                  void *lock, RTL_HEAP_PARAMETERS *params )
{
    if (lock) WARN( "ignoring lock %p\n", lock );
    if (params && params->CommitRoutine) WARN( "ignoring CommitRoutine %p\n", params->CommitRoutine );
    return vmmate_heap_create( flags, addr, total_size, commit_size, RtlGetNtGlobalFlags() );
}

HANDLE VMH_API vmh_RtlDestroyHeap( HANDLE heap )
{
    /* Match Wine dlls/ntdll/heap.c RtlDestroyHeap (tested by ntdll/tests/rtl.c:3644-3645):
     * when debugged and destroying an invalid heap whose _HEAP.Flags (WinPrefix::flags at
     * offset 0x70 on 64-bit / 0x40 on 32-bit, checked in heap.rs) has HEAP_VALIDATE_PARAMS,
     * report via DbgPrint and break. Check BeingDebugged before dereferencing the handle. */
    if (heap && !vmmate_heap_is_ours( heap ) && NtCurrentTeb()->Peb->BeingDebugged)
    {
        const ULONG *flags = (const ULONG *)((const char *)heap + (sizeof(void *) == 8 ? 0x70 : 0x40));
        if (*flags & HEAP_VALIDATE_PARAMS)
        {
            DbgPrint( "Attempt to destroy an invalid heap\n" );
            DbgBreakPoint();
        }
        return heap;
    }
    return vmmate_heap_destroy( heap );
}

void * VMH_API vmh_RtlAllocateHeap( HANDLE heap, ULONG flags, SIZE_T size )
{
    return vmh_alloc( heap, flags, size );
}

BOOLEAN VMH_API vmh_RtlFreeHeap( HANDLE heap, ULONG flags, void *ptr )
{
    return vmh_free( heap, flags, ptr );
}

void * VMH_API vmh_RtlReAllocateHeap( HANDLE heap, ULONG flags, void *ptr, SIZE_T size )
{
    return vmh_realloc( heap, flags, ptr, size );
}

SIZE_T VMH_API vmh_RtlSizeHeap( HANDLE heap, ULONG flags, const void *ptr )
{
    return vmh_size( heap, flags, ptr );
}

BOOLEAN VMH_API vmh_RtlValidateHeap( HANDLE heap, ULONG flags, const void *ptr )
{
    return vmmate_heap_validate( heap, flags, ptr );
}

NTSTATUS VMH_API vmh_RtlWalkHeap( HANDLE heap, void *entry )
{
    return vmmate_heap_walk( heap, entry );
}

BOOLEAN VMH_API vmh_RtlLockHeap( HANDLE heap )
{
    return vmmate_heap_lock( heap );
}

BOOLEAN VMH_API vmh_RtlUnlockHeap( HANDLE heap )
{
    return vmmate_heap_unlock( heap );
}

ULONG VMH_API vmh_RtlCompactHeap( HANDLE heap, ULONG flags )
{
    SIZE_T ret = vmmate_heap_compact( heap, flags );
    return ret > 0xffffffff ? 0xffffffff : ret;
}

NTSTATUS VMH_API vmh_RtlQueryHeapInformation( HANDLE heap, HEAP_INFORMATION_CLASS info_class, void *info,
                                              SIZE_T size_in, SIZE_T *size_out )
{
    return vmmate_heap_query_info( heap, info_class, info, size_in, (size_t *)size_out );
}

NTSTATUS VMH_API vmh_RtlSetHeapInformation( HANDLE heap, HEAP_INFORMATION_CLASS info_class, void *info, SIZE_T size )
{
    return vmmate_heap_set_info( heap, info_class, info, size );
}

BOOLEAN VMH_API vmh_RtlGetUserInfoHeap( HANDLE heap, ULONG flags, void *ptr, void **user_value, ULONG *user_flags )
{
    unsigned int status, uf = 0;
    int ret = vmmate_heap_get_user_info( heap, flags, ptr, user_value, &uf, &status );
    *user_flags = uf;
    vmh_status( heap, flags, status );
    return ret;
}

BOOLEAN VMH_API vmh_RtlSetUserValueHeap( HANDLE heap, ULONG flags, void *ptr, void *user_value )
{
    return vmmate_heap_set_user_value( heap, flags, ptr, user_value );
}

BOOLEAN VMH_API vmh_RtlSetUserFlagsHeap( HANDLE heap, ULONG flags, void *ptr, ULONG clear, ULONG set )
{
    unsigned int status;
    int ret = vmmate_heap_set_user_flags( heap, flags, ptr, clear, set, &status );
    if (status) RtlSetLastWin32ErrorAndNtStatusFromNtStatus( status );
    return ret;
}

ULONG VMH_API vmh_RtlGetProcessHeaps( ULONG count, HANDLE *heaps )
{
    return vmmate_heap_process_heaps( count, heaps );
}

void vmh_thread_detach(void)
{
    if (vmh_enabled) vmmate_heap_thread_detach();
}
