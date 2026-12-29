/* x86_dualmap.exe (x64 and i386): code written through one view of a pagefile section and run
 * through another view of it. This is .NET's W^X scheme (DOTNET_EnableWriteXorExecute, on by
 * default since .NET 7): the code heap is a PAGE_EXECUTE_READWRITE | SEC_RESERVE section mapped
 * once into a placeholder (VirtualAlloc2 + MapViewOfFile3), committed PAGE_EXECUTE_READ, and
 * written through short-lived PAGE_READWRITE views (MapViewOfFile FILE_MAP_WRITE).
 *
 * Under the hardened runtime macOS refuses PROT_EXEC on a shared file mapping, so the commit
 * failed and every x86/x64 .NET app died with "Failed to create CoreCLR ... Out Of Memory".
 * Guest code never runs natively (the emulator translates it), so the host mapping needs no
 * PROT_EXEC; the emulator must still see writes through the other view (no instruction-cache
 * flush is needed on x86, and .NET skips it for code that has not run before).
 *
 * Covers: the .NET pattern (placeholder + MapViewOfFile3 + commit RX + RW views), a plain
 * MapViewOfFile(FILE_MAP_EXECUTE) view, rewrites through a long-lived and through fresh RW
 * views without FlushInstructionCache, from another thread, with FlushInstructionCache, many
 * rewrites of the same bytes, and that the executable view stays read-only.
 * Prints "dualmap ok" and exits 0 when every check passes.
 */
#include <windows.h>
#include <stdio.h>
#include <string.h>

typedef int (*fn_t)(void);
typedef PVOID (WINAPI *VirtualAlloc2_t)( HANDLE, PVOID, SIZE_T, ULONG, ULONG, void *, ULONG );
typedef PVOID (WINAPI *MapViewOfFile3_t)( HANDLE, HANDLE, PVOID, ULONG64, SIZE_T, ULONG, ULONG, void *, ULONG );

#ifndef MEM_RESERVE_PLACEHOLDER
#define MEM_RESERVE_PLACEHOLDER 0x00040000
#endif
#ifndef MEM_REPLACE_PLACEHOLDER
#define MEM_REPLACE_PLACEHOLDER 0x00004000
#endif

#define SECTION_SIZE 0x40000
static int failures;
static HANDLE section;
static unsigned char *rw_long;

/* mov eax, imm32 ; ret */
static void emit( unsigned char *p, int v )
{
    p[0] = 0xb8;
    p[1] = v & 0xff; p[2] = (v >> 8) & 0xff; p[3] = (v >> 16) & 0xff; p[4] = (v >> 24) & 0xff;
    p[5] = 0xc3;
}

static void check( int ok, const char *what )
{
    printf( "%s: %s\n", what, ok ? "ok" : "FAILED" );
    if (!ok) failures++;
}

/* .NET's GetRWMapping: a fresh read-write view of [offset, offset+size) */
static unsigned char *rw_view( SIZE_T offset )
{
    return MapViewOfFile( section, FILE_MAP_READ | FILE_MAP_WRITE, 0, (DWORD)offset, 0x10000 );
}

static DWORD WINAPI writer( void *arg )
{
    emit( rw_long + 0x2100, 0x7777 );
    return 0;
}

static void run_tests( unsigned char *rx, const char *how )
{
    MEMORY_BASIC_INFORMATION mbi;
    unsigned char *rw;
    char name[128];
    HANDLE th;
    int i, ok;

    rw_long = rw_view( 0 );
    snprintf( name, sizeof(name), "%s: read-write view", how );
    check( rw_long != NULL, name );
    if (!rw_long) return;

    snprintf( name, sizeof(name), "%s: executable view is PAGE_EXECUTE_READ", how );
    check( VirtualQuery( rx, &mbi, sizeof(mbi) ) && mbi.Protect == PAGE_EXECUTE_READ && mbi.Type == MEM_MAPPED, name );
    snprintf( name, sizeof(name), "%s: executable view is not writable", how );
    check( IsBadWritePtr( rx + 0x2000, 1 ), name );

    emit( rw_long + 0x2000, 1 );                       /* new code: no flush (.NET on x86/x64) */
    ok = ((fn_t)(rx + 0x2000))() == 1;
    snprintf( name, sizeof(name), "%s: new code through the other view", how );
    check( ok, name );

    emit( rw_long + 0x2000, 2 );                       /* rewrite through the long-lived view */
    snprintf( name, sizeof(name), "%s: rewrite through the read-write view, no flush", how );
    check( ((fn_t)(rx + 0x2000))() == 2, name );

    rw = rw_view( 0 );                                 /* a fresh view mapped after translation */
    emit( rw + 0x2000, 3 );
    UnmapViewOfFile( rw );
    snprintf( name, sizeof(name), "%s: rewrite through a fresh view, no flush", how );
    check( ((fn_t)(rx + 0x2000))() == 3, name );

    rw = rw_view( 0 );
    emit( rw + 0x2000, 4 );
    UnmapViewOfFile( rw );
    FlushInstructionCache( GetCurrentProcess(), rx + 0x2000, 6 );
    snprintf( name, sizeof(name), "%s: rewrite with FlushInstructionCache", how );
    check( ((fn_t)(rx + 0x2000))() == 4, name );

    emit( rw_long + 0x2100, 0x6666 );
    ok = ((fn_t)(rx + 0x2100))() == 0x6666;
    th = CreateThread( NULL, 0, writer, NULL, 0, NULL );
    WaitForSingleObject( th, INFINITE );
    CloseHandle( th );
    snprintf( name, sizeof(name), "%s: rewrite from another thread", how );
    check( ok && ((fn_t)(rx + 0x2100))() == 0x7777, name );

    for (i = 0, ok = 1; i < 200; i++)                  /* code heap reuse */
    {
        if (i & 1) emit( rw_long + 0x2200, i );
        else
        {
            rw = rw_view( 0 );
            emit( rw + 0x2200, i );
            UnmapViewOfFile( rw );
        }
        if (((fn_t)(rx + 0x2200))() != i) ok = 0;
    }
    snprintf( name, sizeof(name), "%s: 200 rewrites of the same bytes", how );
    check( ok, name );

    /* data next to code on one page, written through the read-write view */
    emit( rw_long + 0x2300, 0x55 );
    for (i = 0, ok = 1; i < 100; i++)
    {
        *(volatile int *)(rw_long + 0x2800) = i;
        if (((fn_t)(rx + 0x2300))() != 0x55 || *(volatile int *)(rx + 0x2800) != i) ok = 0;
    }
    snprintf( name, sizeof(name), "%s: code and written data on one page", how );
    check( ok, name );

    UnmapViewOfFile( rw_long );
}

int main(void)
{
    HMODULE kb = GetModuleHandleA( "kernelbase.dll" );
    VirtualAlloc2_t pVirtualAlloc2 = (VirtualAlloc2_t)GetProcAddress( kb, "VirtualAlloc2" );
    MapViewOfFile3_t pMapViewOfFile3 = (MapViewOfFile3_t)GetProcAddress( kb, "MapViewOfFile3" );
    unsigned char *rx;

    setvbuf( stdout, NULL, _IONBF, 0 );
    section = CreateFileMappingW( INVALID_HANDLE_VALUE, NULL, PAGE_EXECUTE_READWRITE | SEC_RESERVE,
                                  0, SECTION_SIZE, NULL );
    check( section != NULL, "section" );
    if (!section) return 1;

    /* .NET: a placeholder replaced by the view, then committed executable */
    if (pVirtualAlloc2 && pMapViewOfFile3)
    {
        void *ph = pVirtualAlloc2( GetCurrentProcess(), NULL, SECTION_SIZE, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
                                   PAGE_NOACCESS, NULL, 0 );
        rx = ph ? pMapViewOfFile3( section, GetCurrentProcess(), ph, 0, SECTION_SIZE, MEM_REPLACE_PLACEHOLDER,
                                   PAGE_EXECUTE_READWRITE, NULL, 0 ) : NULL;
        check( rx != NULL, "placeholder view (VirtualAlloc2 + MapViewOfFile3)" );
        if (rx)
        {
            void *c = VirtualAlloc( rx, 0x10000, MEM_COMMIT, PAGE_EXECUTE_READ );
            printf( "commit PAGE_EXECUTE_READ: %p error %lu\n", c, c ? 0 : GetLastError() );
            check( c == rx, "commit PAGE_EXECUTE_READ (.NET's CommitDoubleMappedMemory)" );
            if (c) run_tests( rx, "placeholder" );
            UnmapViewOfFile( rx );
        }
    }
    else printf( "no VirtualAlloc2/MapViewOfFile3: placeholder pattern skipped\n" );

    /* a plain executable view of the (now committed) pages */
    rx = MapViewOfFile( section, FILE_MAP_READ | FILE_MAP_EXECUTE, 0, 0, 0x10000 );
    printf( "MapViewOfFile(FILE_MAP_EXECUTE): %p error %lu\n", rx, rx ? 0 : GetLastError() );
    check( rx != NULL, "plain executable view" );
    if (rx)
    {
        run_tests( rx, "plain" );
        UnmapViewOfFile( rx );
    }
    CloseHandle( section );

    printf( "%s\n", failures ? "dualmap FAILED" : "dualmap ok" );
    return failures;
}
