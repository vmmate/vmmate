/*
 * Engine probe `handles` (patch 0065, the handle table, own runtime K2;
 * docs/designs/k2-handles.md). With the OBJ family on, file descriptors come with the open's reply
 * and closes of ordinary objects are queued in process for the wineserver, which applies them
 * before any other request. Everything a program can observe must be what Wine's own paths give:
 * scripts/engine-probes.py runs it with VMMATE_NT_OBJ=0, on, and VMMATE_NT_VERIFY=OBJ, and the
 * result lines must be identical (64-bit and WoW64).
 *
 *   handles.exe <out-file> [bench-files]     the result lines go to <out-file>; stdout gets
 *                                            "time <what> <us per op>" lines
 *   handles.exe child <op> <handle> [...]    (internal: the child process of the inheritance and
 *                                            remote-close cases)
 */
#include <windows.h>
#include <winternl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifndef STATUS_HANDLE_NOT_CLOSABLE
#define STATUS_HANDLE_NOT_CLOSABLE ((NTSTATUS)0xC0000235)
#endif
#ifndef STATUS_INVALID_HANDLE
#define STATUS_INVALID_HANDLE ((NTSTATUS)0xC0000008)
#endif

__declspec(dllimport) NTSTATUS WINAPI NtClose( HANDLE );
__declspec(dllimport) NTSTATUS WINAPI NtQueryObject( HANDLE, OBJECT_INFORMATION_CLASS, void *, ULONG, ULONG * );
__declspec(dllimport) NTSTATUS WINAPI NtCompareObjects( HANDLE, HANDLE );

static FILE *out;
static char dir[MAX_PATH];

static void line( const char *fmt, ... )
{
    va_list ap;
    va_start( ap, fmt );
    vfprintf( out, fmt, ap );
    va_end( ap );
    fputc( '\n', out );
    fflush( out );
}

static void path( char *buf, const char *name )
{
    snprintf( buf, MAX_PATH, "%s\\%s", dir, name );
}

static HANDLE create( const char *name, DWORD access, DWORD share, DWORD disp, DWORD flags )
{
    char p[MAX_PATH];
    path( p, name );
    return CreateFileA( p, access, share, NULL, disp, flags, NULL );
}

static BOOL exists( const char *name )
{
    char p[MAX_PATH];
    path( p, name );
    return GetFileAttributesA( p ) != INVALID_FILE_ATTRIBUTES;
}

static void put( HANDLE h, const char *s )
{
    DWORD n;
    WriteFile( h, s, (DWORD)strlen( s ), &n, NULL );
}

static void get( HANDLE h, char *buf, DWORD len )
{
    DWORD n = 0;
    SetFilePointer( h, 0, NULL, FILE_BEGIN );
    if (!ReadFile( h, buf, len - 1, &n, NULL )) n = 0;
    buf[n] = 0;
}

/* a close followed at once by an exclusive open, a read of the attributes and a delete */
static void case_close_then_exclusive( void )
{
    HANDLE h, h2;
    BOOL ok = TRUE;
    int i;

    for (i = 0; i < 200 && ok; i++)
    {
        h = create( "excl.txt", GENERIC_WRITE, FILE_SHARE_READ, CREATE_ALWAYS, 0 );
        put( h, "x" );
        CloseHandle( h );
        h2 = create( "excl.txt", GENERIC_READ | GENERIC_WRITE, 0, OPEN_EXISTING, 0 );
        if (h2 == INVALID_HANDLE_VALUE) ok = FALSE;
        else CloseHandle( h2 );
    }
    line( "close then exclusive open: %s after %d rounds", ok ? "ok" : "SHARING VIOLATION", i );
    {
        char p[MAX_PATH];
        path( p, "excl.txt" );
        line( "delete: %d, exists afterwards %d", DeleteFileA( p ), exists( "excl.txt" ));
    }
}

static void case_double_close( void )
{
    HANDLE h = CreateEventA( NULL, TRUE, FALSE, NULL ), f;
    line( "event close: %08lx, again: %08lx", NtClose( h ), NtClose( h ));
    f = create( "dbl.txt", GENERIC_WRITE, 0, CREATE_ALWAYS, FILE_FLAG_DELETE_ON_CLOSE );
    line( "file close: %08lx, again: %08lx, exists %d", NtClose( f ), NtClose( f ), exists( "dbl.txt" ));
    line( "bogus closes: %08lx %08lx %08lx", NtClose( (HANDLE)0x7ff0 ), NtClose( (HANDLE)0 ),
          NtClose( (HANDLE)0x1ffff4 ));
}

static void case_reuse( void )
{
    /* named events: server handles (unnamed ones are K3's process-local objects, whose values come back
     * only after 64 other closes, k2-handles.md 2.7) */
    HANDLE a = CreateEventA( NULL, FALSE, FALSE, "vmm-handles-reuse-a" ), b, c;
    CloseHandle( a );
    b = CreateEventA( NULL, FALSE, FALSE, "vmm-handles-reuse-b" );
    c = create( "reuse.txt", GENERIC_READ | GENERIC_WRITE, 0, CREATE_ALWAYS, FILE_FLAG_DELETE_ON_CLOSE );
    line( "value reused after close: %d; file after it: %d", a == b, (ULONG_PTR)c > (ULONG_PTR)b );
    CloseHandle( b );
    CloseHandle( c );
}

static void case_protect( void )
{
    HANDLE h = CreateEventA( NULL, FALSE, FALSE, NULL );
    DWORD flags = 0;
    BOOL set = SetHandleInformation( h, HANDLE_FLAG_PROTECT_FROM_CLOSE, HANDLE_FLAG_PROTECT_FROM_CLOSE );
    NTSTATUS s1;
    GetHandleInformation( h, &flags );
    s1 = NtClose( h );
    SetHandleInformation( h, HANDLE_FLAG_PROTECT_FROM_CLOSE, 0 );
    line( "protected: set %d flags %lx close %08lx; unprotected close %08lx", set, flags, s1, NtClose( h ));
}

static void case_delete_on_close( void )
{
    HANDLE h = create( "doc.txt", GENERIC_WRITE | DELETE, FILE_SHARE_DELETE, CREATE_ALWAYS, FILE_FLAG_DELETE_ON_CLOSE );
    put( h, "temp" );
    line( "delete-on-close: exists before close %d", exists( "doc.txt" ));
    CloseHandle( h );
    line( "delete-on-close: exists after close %d", exists( "doc.txt" ));
}

/* a delete pending on one handle makes the last close of another one delete the file */
static void case_disposition_two_handles( void )
{
    HANDLE a = create( "disp.txt", GENERIC_READ | GENERIC_WRITE | DELETE,
                       FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, CREATE_ALWAYS, 0 );
    HANDLE b = create( "disp.txt", GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                       OPEN_EXISTING, 0 );
    FILE_DISPOSITION_INFO di = { TRUE };
    char buf[16];
    BOOL set;

    put( a, "disp" );
    get( b, buf, sizeof(buf) );
    set = SetFileInformationByHandle( a, FileDispositionInfo, &di, sizeof(di) );
    CloseHandle( a );
    line( "disposition: set %d, read '%s', exists with b open %d", set, buf, exists( "disp.txt" ));
    CloseHandle( b );
    line( "disposition: exists after the last close %d", exists( "disp.txt" ));

    /* DeleteFile while another handle is open: the last close deletes */
    a = create( "del2.txt", GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                CREATE_ALWAYS, 0 );
    {
        char p[MAX_PATH];
        path( p, "del2.txt" );
        set = DeleteFileA( p );
    }
    line( "delete while open: %d, exists %d", set, exists( "del2.txt" ));
    CloseHandle( a );
    line( "delete while open: exists after close %d", exists( "del2.txt" ));
}

static void case_duplicate( void )
{
    HANDLE h = create( "dup.txt", GENERIC_READ | GENERIC_WRITE, 0, CREATE_ALWAYS, FILE_FLAG_DELETE_ON_CLOSE ), d = 0, d2 = 0;
    char buf[32];
    BOOL ok;

    put( h, "duplicate" );
    ok = DuplicateHandle( GetCurrentProcess(), h, GetCurrentProcess(), &d, 0, FALSE, DUPLICATE_SAME_ACCESS );
    CloseHandle( h );
    get( d, buf, sizeof(buf) );
    line( "duplicate: %d, read through it after closing the source '%s', exists %d", ok, buf, exists( "dup.txt" ));
    /* close-source duplicate in the same process, with less access */
    ok = DuplicateHandle( GetCurrentProcess(), d, GetCurrentProcess(), &d2, GENERIC_READ, FALSE, DUPLICATE_CLOSE_SOURCE );
    get( d2, buf, sizeof(buf) );
    line( "close-source duplicate: %d, same value %d, read '%s', old value close %08lx", ok, d == d2, buf,
          d == d2 ? 0 : NtClose( d ));
    {
        DWORD n = 0;
        BOOL w = WriteFile( d2, "x", 1, &n, NULL );
        line( "write through the read-only duplicate: %d (error %lu)", w, w ? 0 : GetLastError() );
    }
    CloseHandle( d2 );
    line( "duplicate: exists after the last close %d", exists( "dup.txt" ));
}

static void case_pipe( void )
{
    HANDLE r, w;
    char buf[16];
    DWORD n = 0;
    BOOL ok;

    CreatePipe( &r, &w, NULL, 0 );
    WriteFile( w, "pipe", 4, &n, NULL );
    CloseHandle( w );
    ok = ReadFile( r, buf, sizeof(buf), &n, NULL );
    ok = ReadFile( r, buf, sizeof(buf), &n, NULL );
    line( "pipe: read after the writer closed: %d error %lu", ok, ok ? 0 : GetLastError() );
    CloseHandle( r );
}

static void case_directory( void )
{
    char p[MAX_PATH], q[MAX_PATH];
    WIN32_FIND_DATAA fd;
    HANDLE h, f;
    int n = 0;

    path( p, "sub" );
    CreateDirectoryA( p, NULL );
    path( q, "sub\\a.txt" );
    f = CreateFileA( q, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL );
    CloseHandle( f );
    snprintf( q, sizeof(q), "%s\\sub\\*", dir );
    if ((h = FindFirstFileA( q, &fd )) != INVALID_HANDLE_VALUE)
    {
        do n++; while (FindNextFileA( h, &fd ));
        FindClose( h );
    }
    path( q, "sub\\a.txt" );
    DeleteFileA( q );
    line( "directory: %d entries, remove %d, exists %d", n, RemoveDirectoryA( p ), exists( "sub" ));
}

static void case_query( void )
{
    HANDLE h = CreateEventA( NULL, FALSE, FALSE, NULL );
    OBJECT_BASIC_INFORMATION obi;
    ULONG len = 0;
    NTSTATUS s;
    struct { BOOLEAN inherit, protect; } hf;

    SetHandleInformation( h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT );
    s = NtQueryObject( h, ObjectBasicInformation, &obi, sizeof(obi), &len );
    line( "query basic: %08lx attributes %lx access %lx len %lu", s, obi.Attributes, obi.GrantedAccess, len );
    s = NtQueryObject( h, 4 /* ObjectHandleFlagInformation */, &hf, sizeof(hf), &len );
    line( "query flags: %08lx inherit %d protect %d len %lu", s, hf.inherit, hf.protect, len );
    len = 77;
    s = NtQueryObject( h, 4, &hf, 1, &len );
    line( "query flags, short buffer: %08lx len %lu", s, len );
    {
        HANDLE d = 0, other = CreateEventA( NULL, FALSE, FALSE, NULL ), f, fd2 = 0;
        char buf[16];
        DuplicateHandle( GetCurrentProcess(), h, GetCurrentProcess(), &d, 0, FALSE, DUPLICATE_SAME_ACCESS );
        line( "compare: dup %08lx, other %08lx, self %08lx, closed %08lx, pseudo %08lx",
              NtCompareObjects( h, d ), NtCompareObjects( h, other ), NtCompareObjects( h, h ),
              NtCompareObjects( h, (HANDLE)0x7ff0 ), NtCompareObjects( GetCurrentProcess(), GetCurrentProcess() ));
        CloseHandle( d );
        CloseHandle( other );
        line( "compare after close: %08lx", NtCompareObjects( h, d ));
        /* a duplicate of a file whose descriptor is cached reads the same file and position */
        f = create( "share.txt", GENERIC_READ | GENERIC_WRITE, 0, CREATE_ALWAYS, FILE_FLAG_DELETE_ON_CLOSE );
        put( f, "shared" );
        DuplicateHandle( GetCurrentProcess(), f, GetCurrentProcess(), &fd2, GENERIC_READ, FALSE, 0 );
        get( fd2, buf, sizeof(buf) );
        {
            DWORD n = 0;
            BOOL w = WriteFile( fd2, "y", 1, &n, NULL );
            line( "shared duplicate: reads '%s', position %lu, write %d (error %lu)", buf,
                  SetFilePointer( f, 0, NULL, FILE_CURRENT ), w, w ? 0 : GetLastError() );
        }
        CloseHandle( fd2 );
        CloseHandle( f );
    }
    CloseHandle( h );
    s = NtQueryObject( h, ObjectBasicInformation, &obi, sizeof(obi), &len );
    line( "query after close: %08lx", s );
}

/* the child gets an inheritable file handle and an op */
static void case_child( const char *self )
{
    SECURITY_ATTRIBUTES sa = { sizeof(sa), NULL, TRUE };
    SECURITY_DESCRIPTOR sd;
    char p[MAX_PATH], cmd[2 * MAX_PATH], buf[64];
    STARTUPINFOA si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    HANDLE h, h2, n;
    DWORD code = 99;

    /* a security descriptor keeps this creation on the server's path (K4.6 creates other new files in
     * the process, with handle values from the reserved pool): the remote close case below needs the
     * server to hand the freed value out again */
    InitializeSecurityDescriptor( &sd, SECURITY_DESCRIPTOR_REVISION );
    SetSecurityDescriptorDacl( &sd, TRUE, NULL, FALSE );
    sa.lpSecurityDescriptor = &sd;

    path( p, "inherit.txt" );
    h = CreateFileA( p, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, &sa, CREATE_ALWAYS, 0, NULL );
    snprintf( cmd, sizeof(cmd), "\"%s\" child write %p", self, h );
    if (CreateProcessA( NULL, cmd, NULL, NULL, TRUE, 0, NULL, NULL, &si, &pi ))
    {
        WaitForSingleObject( pi.hProcess, 30000 );
        GetExitCodeProcess( pi.hProcess, &code );
        CloseHandle( pi.hProcess );
        CloseHandle( pi.hThread );
    }
    get( h, buf, sizeof(buf) );
    line( "inherit: child exit %lu, parent reads '%s'", code, buf );

    /* the child closes the parent's handle from outside (DUPLICATE_CLOSE_SOURCE); the value is then
     * reused for another file: a read through it must see the new file */
    put( h, "-old" );
    get( h, buf, sizeof(buf) );  /* the descriptor is cached now */
    snprintf( cmd, sizeof(cmd), "\"%s\" child steal %p %lu", self, h, GetCurrentProcessId() );
    code = 99;
    if (CreateProcessA( NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi ))
    {
        WaitForSingleObject( pi.hProcess, 30000 );
        GetExitCodeProcess( pi.hProcess, &code );
        CloseHandle( pi.hProcess );
        CloseHandle( pi.hThread );
    }
    path( p, "other.txt" );
    n = CreateFileA( p, GENERIC_READ | GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, FILE_FLAG_DELETE_ON_CLOSE, NULL );
    put( n, "new" );
    get( n, buf, sizeof(buf) );
    line( "remote close: child exit %lu, value reused %d, new file reads '%s'", code, n == h, buf );
    h2 = n;
    CloseHandle( h2 );
    if (n != h) line( "remote close: old value close %08lx", NtClose( h ));
    path( p, "inherit.txt" );
    DeleteFileA( p );
}

static int child( int argc, char **argv )
{
    HANDLE h = (HANDLE)(ULONG_PTR)strtoull( argv[3], NULL, 16 ), parent, got = 0;
    if (!strcmp( argv[2], "write" ))
    {
        DWORD n;
        return WriteFile( h, "from child", 10, &n, NULL ) ? 0 : 2;
    }
    if (!strcmp( argv[2], "steal" ) && argc > 4)
    {
        parent = OpenProcess( PROCESS_DUP_HANDLE, FALSE, strtoul( argv[4], NULL, 10 ));
        if (!parent) return 3;
        if (!DuplicateHandle( parent, h, GetCurrentProcess(), &got, 0, FALSE,
                              DUPLICATE_CLOSE_SOURCE | DUPLICATE_SAME_ACCESS )) return 4;
        CloseHandle( got );
        CloseHandle( parent );
        return 0;
    }
    return 1;
}

static DWORD WINAPI worker( void *arg )
{
    int id = (int)(ULONG_PTR)arg, i;
    char name[32], buf[32];
    LONG bad = 0;

    for (i = 0; i < 300; i++)
    {
        HANDLE e = CreateEventA( NULL, FALSE, FALSE, NULL ), f;
        snprintf( name, sizeof(name), "t%d.txt", id );
        f = create( name, GENERIC_READ | GENERIC_WRITE, 0, CREATE_ALWAYS, 0 );
        put( f, name );
        get( f, buf, sizeof(buf) );
        if (strcmp( buf, name )) bad++;
        CloseHandle( f );
        SetEvent( e );
        if (WaitForSingleObject( e, 0 )) bad++;
        CloseHandle( e );
        f = create( name, GENERIC_READ, 0, OPEN_EXISTING, FILE_FLAG_DELETE_ON_CLOSE );
        if (f == INVALID_HANDLE_VALUE) bad++;
        CloseHandle( f );
        if (exists( name )) bad++;
    }
    return bad;
}

static void case_threads( void )
{
    HANDLE th[4];
    DWORD code, bad = 0;
    int i;
    for (i = 0; i < 4; i++) th[i] = CreateThread( NULL, 0, worker, (void *)(ULONG_PTR)i, 0, NULL );
    WaitForMultipleObjects( 4, th, TRUE, INFINITE );
    for (i = 0; i < 4; i++)
    {
        GetExitCodeThread( th[i], &code );
        bad += code;
        CloseHandle( th[i] );
    }
    line( "threads: %lu bad results", bad );
}

/* many files: create, write, close, read back, delete (7-Zip's pattern) */
static void case_many( int count, BOOL timed )
{
    LARGE_INTEGER f, t0, t1, t2, t3;
    char name[32], buf[32];
    int i, bad = 0;
    HANDLE h;

    QueryPerformanceFrequency( &f );
    QueryPerformanceCounter( &t0 );
    for (i = 0; i < count; i++)
    {
        snprintf( name, sizeof(name), "m%05d.txt", i );
        h = create( name, GENERIC_WRITE, 0, CREATE_ALWAYS, 0 );
        put( h, name );
        CloseHandle( h );
    }
    QueryPerformanceCounter( &t1 );
    for (i = 0; i < count; i++)
    {
        snprintf( name, sizeof(name), "m%05d.txt", i );
        h = create( name, GENERIC_READ, FILE_SHARE_READ, OPEN_EXISTING, 0 );
        get( h, buf, sizeof(buf) );
        if (strcmp( buf, name )) bad++;
        CloseHandle( h );
    }
    QueryPerformanceCounter( &t2 );
    for (i = 0; i < count; i++)
    {
        char p[MAX_PATH];
        snprintf( name, sizeof(name), "m%05d.txt", i );
        path( p, name );
        if (!DeleteFileA( p )) bad++;
    }
    QueryPerformanceCounter( &t3 );
    if (!timed) line( "many: %d files, %d bad", count, bad );
    else
    {
        printf( "time create_write_close %.2f\n", (t1.QuadPart - t0.QuadPart) * 1e6 / f.QuadPart / count );
        printf( "time open_read_close %.2f\n", (t2.QuadPart - t1.QuadPart) * 1e6 / f.QuadPart / count );
        printf( "time delete %.2f\n", (t3.QuadPart - t2.QuadPart) * 1e6 / f.QuadPart / count );
    }
}

static void bench_close( int count )
{
    LARGE_INTEGER f, t0, t1;
    int i;
    HANDLE h = CreateEventA( NULL, TRUE, FALSE, NULL ), d;

    QueryPerformanceFrequency( &f );
    QueryPerformanceCounter( &t0 );
    for (i = 0; i < count; i++)
    {
        DuplicateHandle( GetCurrentProcess(), h, GetCurrentProcess(), &d, 0, FALSE, DUPLICATE_SAME_ACCESS );
        CloseHandle( d );
    }
    QueryPerformanceCounter( &t1 );
    printf( "time duplicate_close %.2f\n", (t1.QuadPart - t0.QuadPart) * 1e6 / f.QuadPart / count );
    CloseHandle( h );
}

int main( int argc, char **argv )
{
    int bench = 0;

    if (argc > 3 && !strcmp( argv[1], "child" )) return child( argc, argv );
    if (argc < 2) return 1;
    if (!(out = fopen( argv[1], "w" ))) return 1;
    if (argc > 2) bench = atoi( argv[2] );
    GetTempPathA( sizeof(dir), dir );
    strcat( dir, "vmmhandles" );
    CreateDirectoryA( dir, NULL );

    case_close_then_exclusive();
    case_double_close();
    case_reuse();
    case_protect();
    case_delete_on_close();
    case_disposition_two_handles();
    case_duplicate();
    case_pipe();
    case_directory();
    case_query();
    case_child( argv[0] );
    case_threads();
    case_many( 500, FALSE );
    line( "== end" );
    fclose( out );
    if (bench)
    {
        case_many( bench, TRUE );
        bench_close( bench );
    }
    RemoveDirectoryA( dir );
    return 0;
}
