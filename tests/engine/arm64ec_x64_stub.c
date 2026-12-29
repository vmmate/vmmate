/* slc-rs stub probe: x64 code calls an unimplemented export of an ARM64X builtin and must get a
 * clean EXCEPTION_WINE_STUB (0x80000100) naming the DLL and function, caught by a frame-based
 * __except handler in the x64 caller (unwinds through the stub), with no access violation first.
 * argv[1] = dll (default slc.dll), argv[2] = export (default SLConsumeRight). */
#include <windows.h>
#include <stdio.h>
#include <string.h>

#define EXCEPTION_WINE_STUB 0x80000100

static DWORD first_code;
static int vectored_count;
static char got_mod[64], got_fn[128];

static LONG CALLBACK veh( EXCEPTION_POINTERS *ep )
{
    if (!vectored_count++) first_code = ep->ExceptionRecord->ExceptionCode;
    return EXCEPTION_CONTINUE_SEARCH;
}

static int filter( EXCEPTION_POINTERS *ep )
{
    EXCEPTION_RECORD *rec = ep->ExceptionRecord;
    if (rec->ExceptionCode == EXCEPTION_WINE_STUB && rec->NumberParameters >= 2)
    {
        lstrcpynA( got_mod, (const char *)rec->ExceptionInformation[0], sizeof(got_mod) );
        if (rec->ExceptionInformation[1] >> 16)
            lstrcpynA( got_fn, (const char *)rec->ExceptionInformation[1], sizeof(got_fn) );
        else
            sprintf( got_fn, "#%u", (unsigned)rec->ExceptionInformation[1] );
    }
    return EXCEPTION_EXECUTE_HANDLER;
}

static DWORD WINAPI watchdog( void *arg )
{
    Sleep( 20000 );
    printf( "STUBPROBE FAIL timeout (first exception %08lx, %d seen)\n", first_code, vectored_count );
    fflush( stdout );
    ExitProcess( 3 );
}

int main( int argc, char **argv )
{
    const char *dll = argc > 1 ? argv[1] : "slc.dll", *fn = argc > 2 ? argv[2] : "SLConsumeRight";
    HMODULE mod = LoadLibraryA( dll );
    FARPROC p;
    DWORD code = 0;

    if (!mod) { printf( "STUBPROBE FAIL LoadLibrary %s %lu\n", dll, GetLastError() ); return 2; }
    if (!(p = GetProcAddress( mod, fn ))) { printf( "STUBPROBE FAIL GetProcAddress %s\n", fn ); return 2; }
    CloseHandle( CreateThread( NULL, 0, watchdog, NULL, 0, NULL ) );
    AddVectoredExceptionHandler( 1, veh );
    __try
    {
        ((void (WINAPI *)(void *, void *, void *, void *))p)( NULL, NULL, NULL, NULL );
    }
    __except( code = GetExceptionCode(), filter( GetExceptionInformation() ) )
    {
    }
    printf( "caught %08lx first %08lx vectored %d module '%s' function '%s'\n", code, first_code,
            vectored_count, got_mod, got_fn );
    if (code == EXCEPTION_WINE_STUB && first_code == EXCEPTION_WINE_STUB && vectored_count == 1 &&
        !lstrcmpiA( got_mod, dll ) && !strcmp( got_fn, fn ))
    {
        printf( "STUBPROBE PASS %s.%s\n", dll, fn );
        return 0;
    }
    printf( "STUBPROBE FAIL\n" );
    return 1;
}
