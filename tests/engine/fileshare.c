/*
 * Engine probe `fileshare` (K4.3-wide, docs/designs/k4-file-io.md: files opened, renamed and linked
 * in the process). Opens of existing files and directories, renames and links to new names are done
 * in the process and registered with the wineserver; every outcome a program can observe must be
 * what the server's own paths give. scripts/engine-probes.py runs it with the family on, with
 * VMMATE_NT_OFF=local_open,local_link, with VMMATE_NT_FILE=0 and in verify mode; the result lines
 * must be identical on every PE side.
 *
 * Cases: share modes between opens of one process and of two processes (each order), delete access
 * and FILE_SHARE_DELETE, delete-on-close and a delete disposition with other opens, rename onto an
 * open and a closed file, rename to a new name (the handle's name follows), hard links, a file
 * position shared with a child through an inherited handle, directory opens and listings, 200
 * files held open at once (beyond the handle pool and the name slots), and two and three processes
 * opening one file in lockstep rounds with modes that exclude each other (stress).
 *
 * K4.6 (creations in the process, engine patch 0186): CREATE_NEW / CREATE_ALWAYS / OPEN_ALWAYS of new
 * names (the last error tells created from opened), a creation's share mode against later opens in
 * the process and in a child, read-only and hidden creations, creations whose name exists, new
 * directories (twice, then as a file), a new file's size and contents seen by a child, 300 new
 * files held open at once, and a child creating names the parent races to open. The probe also runs
 * with VMMATE_NT_OFF=local_create.
 *
 *   fileshare.exe <out-file> [bench]            result lines to <out-file>; stdout gets "time" lines
 *   fileshare.exe child <op> <path> [handle]    (internal) the second process of a case
 *   fileshare.exe child stress <path> <mapping> <role> <n>   (internal) a stress process
 */
#include <windows.h>
#include <winternl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifndef ARRAY_SIZE
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#endif

static FILE *out;
static int stress_child( const char *p, const char *map, int role, int n );
static char dir[MAX_PATH];
static char self[MAX_PATH];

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

static HANDLE open_( const char *name, DWORD access, DWORD share, DWORD disp, DWORD flags )
{
    char p[MAX_PATH];
    path( p, name );
    return CreateFileA( p, access, share, NULL, disp, flags, NULL );
}

/* "ok" or the error of an open (the handle stays open in *h when asked) */
static const char *try_open( const char *name, DWORD access, DWORD share, HANDLE *keep )
{
    static char buf[32];
    HANDLE h = open_( name, access, share, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS );
    if (h == INVALID_HANDLE_VALUE)
    {
        snprintf( buf, sizeof(buf), "error %lu", GetLastError() );
        return buf;
    }
    if (keep) *keep = h;
    else CloseHandle( h );
    return "ok";
}

static BOOL exists( const char *name )
{
    char p[MAX_PATH];
    path( p, name );
    return GetFileAttributesA( p ) != INVALID_FILE_ATTRIBUTES;
}

static void make( const char *name, const char *data )
{
    HANDLE h = open_( name, GENERIC_WRITE, 0, CREATE_ALWAYS, 0 );
    DWORD n;
    WriteFile( h, data, strlen( data ), &n, NULL );
    CloseHandle( h );
}

static void contents( const char *name, char *buf, DWORD cap )
{
    HANDLE h = open_( name, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, OPEN_EXISTING, 0 );
    DWORD n = 0;
    buf[0] = 0;
    if (h == INVALID_HANDLE_VALUE) return;
    ReadFile( h, buf, cap - 1, &n, NULL );
    buf[n] = 0;
    CloseHandle( h );
}

/* the child's exit code: 0 ok, else the error of its open */
static DWORD run_child( const char *op, const char *name, HANDLE inherit )
{
    char cmd[3 * MAX_PATH], p[MAX_PATH];
    STARTUPINFOA si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    DWORD code = 999;

    path( p, name );
    snprintf( cmd, sizeof(cmd), "\"%s\" child %s \"%s\" %lu", self, op, p, (unsigned long)(ULONG_PTR)inherit );
    if (!CreateProcessA( self, cmd, NULL, NULL, inherit != NULL, 0, NULL, NULL, &si, &pi )) return 998;
    WaitForSingleObject( pi.hProcess, 60000 );
    GetExitCodeProcess( pi.hProcess, &code );
    CloseHandle( pi.hProcess );
    CloseHandle( pi.hThread );
    return code;
}

static int child( int argc, char **argv )
{
    const char *op = argv[2], *p = argv[3];
    HANDLE h;

    if (!strcmp( op, "write" ) || !strcmp( op, "read" ) || !strcmp( op, "readshare" ) || !strcmp( op, "delete" ))
    {
        DWORD access = !strcmp( op, "write" ) ? GENERIC_WRITE : !strcmp( op, "delete" ) ? DELETE : GENERIC_READ;
        DWORD share = !strcmp( op, "readshare" ) ? FILE_SHARE_READ : FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
        h = CreateFileA( p, access, share, NULL, OPEN_EXISTING, 0, NULL );
        if (h == INVALID_HANDLE_VALUE) return GetLastError();
        CloseHandle( h );
        return 0;
    }
    if (!strcmp( op, "append" ) && argc > 4)  /* write through the inherited handle at its position */
    {
        DWORD n;
        h = (HANDLE)(ULONG_PTR)strtoul( argv[4], NULL, 10 );
        return WriteFile( h, "def", 3, &n, NULL ) ? 0 : GetLastError();
    }
    if (!strcmp( op, "stress" ) && argc > 6) return stress_child( p, argv[4], atoi( argv[5] ), atoi( argv[6] ));
    if (!strcmp( op, "create" ))  /* a new file, kept 1 s with no sharing */
    {
        h = CreateFileA( p, GENERIC_WRITE, 0, NULL, CREATE_NEW, 0, NULL );
        if (h == INVALID_HANDLE_VALUE) return GetLastError();
        Sleep( 1000 );
        CloseHandle( h );
        return 0;
    }
    if (!strcmp( op, "size" ))  /* the size the child sees */
    {
        LARGE_INTEGER sz;
        h = CreateFileA( p, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL, OPEN_EXISTING, 0, NULL );
        if (h == INVALID_HANDLE_VALUE) return 1000 + GetLastError();
        if (!GetFileSizeEx( h, &sz )) sz.QuadPart = -1;
        CloseHandle( h );
        return (DWORD)sz.QuadPart;
    }
    if (!strcmp( op, "hold" ))  /* holds a read open (sharing read only) until the parent signals release */
    {
        HANDLE held, release;
        if (argc < 6) return 996;
        held = OpenEventA( EVENT_MODIFY_STATE, FALSE, argv[4] );
        release = OpenEventA( SYNCHRONIZE, FALSE, argv[5] );
        if (!held || !release)
        {
            DWORD err = GetLastError();
            if (held) CloseHandle( held );
            if (release) CloseHandle( release );
            return err ? err : 995;
        }
        h = CreateFileA( p, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL );
        if (h == INVALID_HANDLE_VALUE)
        {
            DWORD err = GetLastError();
            CloseHandle( held );
            CloseHandle( release );
            return err;
        }
        SetEvent( held );
        WaitForSingleObject( release, 60000 );
        CloseHandle( h );
        CloseHandle( held );
        CloseHandle( release );
        return 0;
    }
    return 997;
}

static void sharing_cases(void)
{
    static const struct { DWORD access, share; const char *what; } first[] =
    {
        { GENERIC_READ, FILE_SHARE_READ, "read/share-read" },
        { GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_DELETE, "read/share-read-delete" },
        { GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, "read/share-read-write" },
        { GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, "rw/share-all" },
        { DELETE, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, "delete/share-all" },
        { FILE_READ_ATTRIBUTES, 0, "attributes/share-none" },
        { GENERIC_READ, 0, "read/share-none" },
    };
    static const struct { DWORD access, share; const char *what; } second[] =
    {
        { GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, "read" },
        { GENERIC_READ, FILE_SHARE_READ, "read-excl-writers" },
        { GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, "write" },
        { DELETE, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, "delete" },
        { FILE_READ_ATTRIBUTES | SYNCHRONIZE, 0, "attributes" },
        { GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, "read-no-delete-share" },
    };
    unsigned int i, j;

    make( "s.txt", "share" );
    for (i = 0; i < ARRAY_SIZE(first); i++)
    {
        HANDLE h = NULL;
        const char *r = try_open( "s.txt", first[i].access, first[i].share, &h );
        char buf[1024];
        int n = snprintf( buf, sizeof(buf), "share %s: %s;", first[i].what, r );
        for (j = 0; j < ARRAY_SIZE(second); j++)
            n += snprintf( buf + n, sizeof(buf) - n, " %s %s,", second[j].what,
                           try_open( "s.txt", second[j].access, second[j].share, NULL ));
        line( "%s", buf );
        if (h) CloseHandle( h );
    }
    /* across processes, both orders */
    {
        HANDLE h = NULL;
        try_open( "s.txt", GENERIC_READ, FILE_SHARE_READ, &h );
        line( "xproc: parent read/share-read, child write %lu read %lu delete %lu", run_child( "write", "s.txt", NULL ),
              run_child( "read", "s.txt", NULL ), run_child( "delete", "s.txt", NULL ));
        CloseHandle( h );
        line( "xproc: after close, child write %lu", run_child( "write", "s.txt", NULL ));
    }
    {
        char cmd[3 * MAX_PATH], p[MAX_PATH], held_name[64], rel_name[64];
        STARTUPINFOA si = { sizeof(si) };
        PROCESS_INFORMATION pi;
        HANDLE held, release;
        DWORD pid = GetCurrentProcessId();
        path( p, "s.txt" );
        snprintf( held_name, sizeof(held_name), "fileshare-hold-held-%lu", pid );
        snprintf( rel_name, sizeof(rel_name), "fileshare-hold-release-%lu", pid );
        held = CreateEventA( NULL, FALSE, FALSE, held_name );
        release = CreateEventA( NULL, FALSE, FALSE, rel_name );
        snprintf( cmd, sizeof(cmd), "\"%s\" child hold \"%s\" %s %s", self, p, held_name, rel_name );
        if (held && release && CreateProcessA( self, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi ))
        {
            HANDLE wait_h[2] = { held, pi.hProcess };
            DWORD wr = WaitForMultipleObjects( 2, wait_h, FALSE, 60000 );
            if (wr == WAIT_OBJECT_0)
            {
                char w[32], r[32];
                snprintf( w, sizeof(w), "%s",
                          try_open( "s.txt", GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL ));
                snprintf( r, sizeof(r), "%s", try_open( "s.txt", GENERIC_READ, FILE_SHARE_READ, NULL ));
                line( "xproc: child holds read/share-read, parent write %s read %s", w, r );
                SetEvent( release );
                WaitForSingleObject( pi.hProcess, 60000 );
            }
            else if (wr == WAIT_OBJECT_0 + 1)
            {
                DWORD code = 999;
                GetExitCodeProcess( pi.hProcess, &code );
                line( "xproc: child holds read/share-read, child exited early %lu", code );
            }
            else
            {
                DWORD code = 999;
                SetEvent( release );
                WaitForSingleObject( pi.hProcess, 5000 );
                GetExitCodeProcess( pi.hProcess, &code );
                line( "xproc: child holds read/share-read, %s (child exit %lu)",
                      wr == WAIT_TIMEOUT ? "wait timed out" : "wait failed", code );
            }
            CloseHandle( pi.hProcess );
            CloseHandle( pi.hThread );
        }
        else
        {
            line( "xproc: child holds read/share-read, setup failed %lu", GetLastError() );
        }
        if (held) CloseHandle( held );
        if (release) CloseHandle( release );
    }
}

static void delete_cases(void)
{
    HANDLE a, b;
    char p[MAX_PATH];
    FILE_DISPOSITION_INFO disp = { TRUE };

    make( "d1.txt", "x" );
    a = open_( "d1.txt", GENERIC_READ | DELETE, FILE_SHARE_READ | FILE_SHARE_DELETE, OPEN_EXISTING, FILE_FLAG_DELETE_ON_CLOSE );
    line( "delete-on-close open: %s", a == INVALID_HANDLE_VALUE ? "failed" : "ok" );
    line( "  second open read share-all: %s, read share-read-write: %s",
          try_open( "d1.txt", GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, &b ),
          try_open( "d1.txt", GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL ));
    CloseHandle( a );
    line( "  after the delete-on-close handle closed: exists %d", exists( "d1.txt" ));
    CloseHandle( b );
    line( "  after the last close: exists %d", exists( "d1.txt" ));

    make( "d2.txt", "x" );
    a = open_( "d2.txt", DELETE, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, OPEN_EXISTING, 0 );
    line( "disposition: set %d", SetFileInformationByHandle( a, FileDispositionInfo, &disp, sizeof(disp) ));
    line( "  open after it: %s", try_open( "d2.txt", GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL ));
    CloseHandle( a );
    line( "  after close: exists %d", exists( "d2.txt" ));

    make( "d3.txt", "x" );
    path( p, "d3.txt" );
    line( "DeleteFile: %d exists %d", DeleteFileA( p ), exists( "d3.txt" ));
    make( "d4.txt", "x" );
    a = open_( "d4.txt", GENERIC_READ, FILE_SHARE_READ, OPEN_EXISTING, 0 );
    path( p, "d4.txt" );
    line( "DeleteFile of a file open without delete sharing: %d error %lu", DeleteFileA( p ), GetLastError() );
    CloseHandle( a );
    DeleteFileA( p );
}

static void name_of( HANDLE h, char *buf, DWORD cap )
{
    char tmp[MAX_PATH * 2];
    DWORD n = GetFinalPathNameByHandleA( h, tmp, sizeof(tmp), FILE_NAME_NORMALIZED );
    const char *s;
    if (!n) { snprintf( buf, cap, "error %lu", GetLastError() ); return; }
    s = strrchr( tmp, '\\' );
    snprintf( buf, cap, "%s", s ? s + 1 : tmp );
}

static void rename_cases(void)
{
    char a[MAX_PATH], b[MAX_PATH], c[MAX_PATH], buf[64], name[MAX_PATH];
    HANDLE h, keep;
    union { FILE_RENAME_INFO info; char raw[sizeof(FILE_RENAME_INFO) + MAX_PATH * 2]; } ri;
    WCHAR wb[MAX_PATH];

    make( "r1.txt", "one" );
    make( "r2.txt", "two" );
    path( a, "r1.txt" );
    path( b, "r2.txt" );
    keep = open_( "r2.txt", GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, OPEN_EXISTING, 0 );
    line( "rename onto an open file: %d error %lu", MoveFileExA( a, b, MOVEFILE_REPLACE_EXISTING ), GetLastError() );
    CloseHandle( keep );
    line( "rename onto a closed file: %d", MoveFileExA( a, b, MOVEFILE_REPLACE_EXISTING ));
    contents( "r2.txt", buf, sizeof(buf) );
    line( "  r1 exists %d, r2 holds %s", exists( "r1.txt" ), buf );
    line( "rename onto an existing name without replace: %d error %lu", MoveFileExA( b, b, 0 ) || MoveFileA( b, b ),
          GetLastError() );

    /* through a handle, to a new name: the handle's name follows */
    path( c, "r3.txt" );
    h = open_( "r2.txt", DELETE | SYNCHRONIZE | FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
               OPEN_EXISTING, 0 );
    MultiByteToWideChar( CP_ACP, 0, c, -1, wb, MAX_PATH );
    memset( &ri, 0, sizeof(ri) );
    ri.info.ReplaceIfExists = FALSE;
    ri.info.FileNameLength = wcslen( wb ) * sizeof(WCHAR);
    memcpy( ri.info.FileName, wb, ri.info.FileNameLength );
    line( "rename by handle to a new name: %d", SetFileInformationByHandle( h, FileRenameInfo, &ri, sizeof(ri) ));
    name_of( h, name, sizeof(name) );
    line( "  the handle's name: %s; r2 exists %d r3 exists %d", name, exists( "r2.txt" ), exists( "r3.txt" ));
    line( "  rename by handle onto itself's old name again: %d", MoveFileA( c, b ));
    CloseHandle( h );
    contents( "r2.txt", buf, sizeof(buf) );
    line( "  r2 holds %s, r3 exists %d", buf, exists( "r3.txt" ));

    /* executables get their execute bits from the name (visible as the same attributes) */
    path( c, "r4.exe" );
    line( "rename to .exe: %d attributes %lx", MoveFileA( b, c ), GetFileAttributesA( c ) & ~FILE_ATTRIBUTE_ARCHIVE );
    path( b, "r5.txt" );
    line( "rename back to .txt: %d", MoveFileA( c, b ));

    /* a directory */
    path( a, "rd1" );
    path( b, "rd2" );
    CreateDirectoryA( a, NULL );
    make( "rd1\\in.txt", "in" );
    line( "rename a directory: %d", MoveFileA( a, b ));
    contents( "rd2\\in.txt", buf, sizeof(buf) );
    line( "  rd1 exists %d, rd2\\in.txt holds %s", exists( "rd1" ), buf );
}

static void link_cases(void)
{
    char a[MAX_PATH], b[MAX_PATH], buf[64];
    HANDLE h;

    make( "l1.txt", "linked" );
    path( a, "l1.txt" );
    path( b, "l2.txt" );
    line( "hard link: %d", CreateHardLinkA( b, a, NULL ));
    contents( "l2.txt", buf, sizeof(buf) );
    line( "  l2 holds %s", buf );
    line( "hard link onto an existing name: %d error %lu", CreateHardLinkA( b, a, NULL ), GetLastError() );
    h = open_( "l2.txt", GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, OPEN_EXISTING, 0 );
    line( "  l1 open with l2 open for writing (same file, read share-read): %s",
          try_open( "l1.txt", GENERIC_READ, FILE_SHARE_READ, NULL ));
    CloseHandle( h );
    path( a, "rd2" );
    path( b, "rd3" );
    line( "hard link of a directory: %d", CreateHardLinkA( b, a, NULL ));
}

static void inherit_case(void)
{
    SECURITY_ATTRIBUTES sa = { sizeof(sa), NULL, TRUE };
    char p[MAX_PATH], buf[64];
    HANDLE h, dup;
    DWORD n, code;

    make( "i.txt", "" );
    h = open_( "i.txt", GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, OPEN_EXISTING, 0 );
    WriteFile( h, "abc", 3, &n, NULL );
    DuplicateHandle( GetCurrentProcess(), h, GetCurrentProcess(), &dup, 0, TRUE, DUPLICATE_SAME_ACCESS );
    code = run_child( "append", "i.txt", dup );
    CloseHandle( dup );
    WriteFile( h, "ghi", 3, &n, NULL );
    CloseHandle( h );
    contents( "i.txt", buf, sizeof(buf) );
    line( "inherited position: child %lu, file holds %s", code, buf );

    path( p, "i2.txt" );
    make( "i2.txt", "" );
    h = CreateFileA( p, GENERIC_WRITE, FILE_SHARE_READ, &sa, OPEN_EXISTING, 0, NULL );
    WriteFile( h, "12", 2, &n, NULL );
    code = run_child( "append", "i2.txt", h );
    CloseHandle( h );
    contents( "i2.txt", buf, sizeof(buf) );
    line( "inheritable open: child %lu, file holds %s", code, buf );
}

static void dir_case(void)
{
    WIN32_FIND_DATAA fd;
    char p[MAX_PATH];
    HANDLE f, d;
    int n = 0;

    snprintf( p, sizeof(p), "%s\\rd2\\*", dir );
    f = FindFirstFileA( p, &fd );
    if (f != INVALID_HANDLE_VALUE)
    {
        do n++; while (FindNextFileA( f, &fd ));
        FindClose( f );
    }
    line( "listing rd2: %d entries", n );
    d = open_( "rd2", FILE_LIST_DIRECTORY, FILE_SHARE_READ | FILE_SHARE_WRITE, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS );
    line( "directory open: %s; as a file: %s", d == INVALID_HANDLE_VALUE ? "failed" : "ok",
          try_open( "rd2", GENERIC_READ, FILE_SHARE_READ, NULL ));
    if (d != INVALID_HANDLE_VALUE) CloseHandle( d );
    line( "missing file: %s", try_open( "none.txt", GENERIC_READ, FILE_SHARE_READ, NULL ));
}

/* Stress (review 2026-10-17): processes open one file at the same moments, in lockstep rounds, with
 * modes that exclude each other. Role 0 and 2 read sharing read only, role 1 writes sharing read and
 * write: a writer and a reader never hold the file together, and in every round someone wins (the
 * server decides opens one at a time). Two readers either both win or both lose. */
#define STRESS_ROUNDS 400
struct stress
{
    volatile LONG arrived, phase, abort;
    volatile LONG won[STRESS_ROUNDS][3];
};

static BOOL stress_barrier( struct stress *s, LONG n )
{
    LONG my = s->phase;
    DWORD start = GetTickCount();
    if (InterlockedIncrement( &s->arrived ) == n)
    {
        s->arrived = 0;
        InterlockedIncrement( &s->phase );
        return TRUE;
    }
    while (s->phase == my)
    {
        if (s->abort || GetTickCount() - start > 20000)
        {
            s->abort = 1;
            return FALSE;
        }
        YieldProcessor();
        Sleep( 0 );
    }
    return TRUE;
}

static int stress_child( const char *p, const char *map, int role, int n )
{
    static const DWORD access[3] = { GENERIC_READ, GENERIC_WRITE, GENERIC_READ };
    static const DWORD share[3] = { FILE_SHARE_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, FILE_SHARE_READ };
    HANDLE m = OpenFileMappingA( FILE_MAP_ALL_ACCESS, FALSE, map );
    struct stress *s = m ? MapViewOfFile( m, FILE_MAP_ALL_ACCESS, 0, 0, sizeof(*s) ) : NULL;
    int r;

    if (!s || role < 0 || role > 2) return 996;
    for (r = 0; r < STRESS_ROUNDS; r++)
    {
        HANDLE h;
        if (!stress_barrier( s, n )) return 995;
        h = CreateFileA( p, access[role], share[role], NULL, OPEN_EXISTING, 0, NULL );
        s->won[r][role] = h != INVALID_HANDLE_VALUE;
        if (!stress_barrier( s, n )) return 995;  /* every open of the round attempted and held */
        if (h != INVALID_HANDLE_VALUE) CloseHandle( h );
        if (!stress_barrier( s, n )) return 995;
    }
    return 0;
}

static void stress_case( int n )
{
    char cmd[3 * MAX_PATH], p[MAX_PATH], map[64];
    PROCESS_INFORMATION pi[3];
    struct stress *s;
    HANDLE m;
    int i, r, started = 0, together = 0, nobody = 0, split = 0, writer = 0;
    DWORD code, codes = 0;

    make( "stress.txt", "stress" );
    path( p, "stress.txt" );
    snprintf( map, sizeof(map), "fileshare-stress-%lu-%d", GetCurrentProcessId(), n );
    m = CreateFileMappingA( INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE, 0, sizeof(*s), map );
    if (!m || !(s = MapViewOfFile( m, FILE_MAP_ALL_ACCESS, 0, 0, sizeof(*s) )))
    {
        line( "stress %d processes: no shared memory", n );
        return;
    }
    for (i = 0; i < n; i++)
    {
        STARTUPINFOA si = { sizeof(si) };
        snprintf( cmd, sizeof(cmd), "\"%s\" child stress \"%s\" %s %d %d", self, p, map, i, n );
        if (!CreateProcessA( self, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi[i] )) break;
        started++;
    }
    if (started < n) s->abort = 1;
    for (i = 0; i < started; i++)
    {
        WaitForSingleObject( pi[i].hProcess, 120000 );
        code = 999;
        GetExitCodeProcess( pi[i].hProcess, &code );
        codes |= code;
        CloseHandle( pi[i].hProcess );
        CloseHandle( pi[i].hThread );
    }
    for (r = 0; r < STRESS_ROUNDS; r++)
    {
        int w = s->won[r][1], rd = s->won[r][0] + (n > 2 ? s->won[r][2] : 0);
        together += w && rd;
        nobody += !w && !rd;
        split += n > 2 && s->won[r][0] != s->won[r][2];
        writer += w;
    }
    line( "stress %d processes, %d rounds: exit %lu, writer and reader together %d, nobody %d, readers split %d",
          n, STRESS_ROUNDS, codes, together, nobody, split );
    /* who wins a round is scheduling, not semantics: an exercise note on stdout, outside the compared lines
     * (one local run in ~700 had the writer win all 400 rounds) */
    if (writer == 0 || writer == STRESS_ROUNDS) printf( "stress %d processes: one side always won\n", n );
    UnmapViewOfFile( s );
    CloseHandle( m );
}

/* many files held open at once: more than the process's handle pool and name slots */
static void held_case(void)
{
    static HANDLE h[200];
    char name[32];
    int i, ok = 0, readable = 0;

    for (i = 0; i < 200; i++)
    {
        snprintf( name, sizeof(name), "held%d.txt", i );
        make( name, "held" );
    }
    for (i = 0; i < 200; i++)
    {
        snprintf( name, sizeof(name), "held%d.txt", i );
        h[i] = open_( name, GENERIC_READ, FILE_SHARE_READ, OPEN_EXISTING, 0 );
        ok += h[i] != INVALID_HANDLE_VALUE;
    }
    for (i = 0; i < 200; i++)
    {
        char b[8];
        DWORD n = 0;
        if (h[i] == INVALID_HANDLE_VALUE) continue;
        readable += ReadFile( h[i], b, sizeof(b), &n, NULL ) && n == 4;
        CloseHandle( h[i] );
    }
    line( "held at once: %d of 200 opened, %d read", ok, readable );
}

/* K4.6: creations */
static const char *err_of( HANDLE h )
{
    static char buf[32];
    if (h == INVALID_HANDLE_VALUE) snprintf( buf, sizeof(buf), "error %lu", GetLastError() );
    else snprintf( buf, sizeof(buf), "ok last %lu", GetLastError() );
    return buf;
}

/* K4.6 step 3: overwrites of existing files */
static void overwrite_cases(void)
{
    const DWORD all = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    char buf[64], p[MAX_PATH];
    HANDLE h, h2, m;
    DWORD n;
    void *view;
    int i, ok;

    /* CREATE_ALWAYS, TRUNCATE_EXISTING and CREATE_ALWAYS of a read-only file */
    h = open_( "o1.txt", GENERIC_WRITE, 0, CREATE_ALWAYS, 0 );
    WriteFile( h, "0123456789", 10, &n, NULL );
    CloseHandle( h );
    SetLastError( 0xdead );
    h = open_( "o1.txt", GENERIC_WRITE, FILE_SHARE_READ, CREATE_ALWAYS, 0 );
    line( "overwrite: CREATE_ALWAYS %s, size %lu, child read %lu write %lu", err_of( h ), GetFileSize( h, NULL ),
          run_child( "read", "o1.txt", NULL ), run_child( "write", "o1.txt", NULL ));
    WriteFile( h, "ab", 2, &n, NULL );
    CloseHandle( h );
    contents( "o1.txt", buf, sizeof(buf) );
    line( "overwrite: contents %s", buf );
    SetLastError( 0xdead );
    h = open_( "o1.txt", GENERIC_WRITE, 0, TRUNCATE_EXISTING, 0 );
    line( "overwrite: TRUNCATE_EXISTING %s, size %lu", err_of( h ), GetFileSize( h, NULL ));
    CloseHandle( h );
    SetLastError( 0xdead );
    h = open_( "o-missing.txt", GENERIC_WRITE, 0, TRUNCATE_EXISTING, 0 );
    line( "overwrite: TRUNCATE_EXISTING missing %s", err_of( h ));
    path( p, "o1.txt" );
    SetFileAttributesA( p, FILE_ATTRIBUTE_READONLY );
    SetLastError( 0xdead );
    h = open_( "o1.txt", GENERIC_WRITE, 0, CREATE_ALWAYS, 0 );
    line( "overwrite: read-only %s", err_of( h ));
    if (h != INVALID_HANDLE_VALUE) CloseHandle( h );
    SetFileAttributesA( p, FILE_ATTRIBUTE_NORMAL );
    /* held by another handle: a writer sharing writes, a reader sharing all, an unshared reader */
    h2 = open_( "o1.txt", GENERIC_WRITE, all, OPEN_EXISTING, 0 );
    WriteFile( h2, "xyz", 3, &n, NULL );
    SetLastError( 0xdead );
    h = open_( "o1.txt", GENERIC_WRITE, all, CREATE_ALWAYS, 0 );
    line( "overwrite: held by a writer %s, size %lu", err_of( h ), GetFileSize( h2, NULL ));
    if (h != INVALID_HANDLE_VALUE) CloseHandle( h );
    CloseHandle( h2 );
    h2 = open_( "o1.txt", GENERIC_READ, all, OPEN_EXISTING, 0 );
    SetLastError( 0xdead );
    h = open_( "o1.txt", GENERIC_WRITE, all, CREATE_ALWAYS, 0 );
    line( "overwrite: held by a reader %s", err_of( h ));
    if (h != INVALID_HANDLE_VALUE) CloseHandle( h );
    CloseHandle( h2 );
    h2 = open_( "o1.txt", GENERIC_READ, 0, OPEN_EXISTING, 0 );
    SetLastError( 0xdead );
    h = open_( "o1.txt", GENERIC_WRITE, all, CREATE_ALWAYS, 0 );
    line( "overwrite: held unshared %s", err_of( h ));
    if (h != INVALID_HANDLE_VALUE) CloseHandle( h );
    CloseHandle( h2 );
    /* mapped: Wine's USER_MAPPED_FILE, the view stays readable */
    h2 = open_( "o1.txt", GENERIC_READ | GENERIC_WRITE, all, CREATE_ALWAYS, 0 );
    WriteFile( h2, "mapped", 6, &n, NULL );
    m = CreateFileMappingA( h2, NULL, PAGE_READONLY, 0, 0, NULL );
    view = m ? MapViewOfFile( m, FILE_MAP_READ, 0, 0, 0 ) : NULL;
    CloseHandle( h2 );
    SetLastError( 0xdead );
    h = open_( "o1.txt", GENERIC_WRITE, all, CREATE_ALWAYS, 0 );
    line( "overwrite: mapped %s, view %.6s", err_of( h ), view ? (const char *)view : "(none)" );
    if (h != INVALID_HANDLE_VALUE) CloseHandle( h );
    if (view) UnmapViewOfFile( view );
    if (m) CloseHandle( m );
    SetLastError( 0xdead );
    h = open_( "o1.txt", GENERIC_WRITE, all, CREATE_ALWAYS, 0 );
    line( "overwrite: after unmap %s, size %lu", err_of( h ), GetFileSize( h, NULL ));
    if (h != INVALID_HANDLE_VALUE) CloseHandle( h );
    /* a directory, and FILE_SUPERSEDE through a loop of rewrites (an idle loop's settings file) */
    path( p, "od" );
    CreateDirectoryA( p, NULL );
    SetLastError( 0xdead );
    line( "overwrite: directory %s", err_of( h = open_( "od", GENERIC_WRITE, all, CREATE_ALWAYS, 0 )));
    if (h != INVALID_HANDLE_VALUE) CloseHandle( h );
    for (i = ok = 0; i < 100; i++)
    {
        char data[16];
        h = open_( "o2.txt", GENERIC_WRITE, FILE_SHARE_READ, CREATE_ALWAYS, 0 );
        if (h == INVALID_HANDLE_VALUE) continue;
        snprintf( data, sizeof(data), "rev %03d", i );
        ok += WriteFile( h, data, strlen( data ), &n, NULL ) && n == strlen( data );
        CloseHandle( h );
    }
    contents( "o2.txt", buf, sizeof(buf) );
    line( "overwrite: 100 rewrites %d, contents %s", ok, buf );
}

static void create_cases(void)
{
    const DWORD all = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    char p[MAX_PATH], buf[64];
    HANDLE h, h2, many[300];
    DWORD n, attrs;
    int i, opened;

    /* dispositions of a new name, then of the existing one */
    SetLastError( 0xdead );
    h = open_( "c1.txt", GENERIC_WRITE, FILE_SHARE_READ, CREATE_NEW, 0 );
    line( "create: CREATE_NEW new %s", err_of( h ));
    line( "create: same process write %s, read %s", try_open( "c1.txt", GENERIC_WRITE, all, NULL ),
          try_open( "c1.txt", GENERIC_READ, all, NULL ));
    line( "create: child write %lu read %lu", run_child( "write", "c1.txt", NULL ), run_child( "read", "c1.txt", NULL ));
    WriteFile( h, "0123456789", 10, &n, NULL );
    line( "create: child sees size %lu", run_child( "size", "c1.txt", NULL ));
    CloseHandle( h );
    contents( "c1.txt", buf, sizeof(buf) );
    line( "create: contents %s", buf );
    SetLastError( 0xdead );
    h = open_( "c1.txt", GENERIC_WRITE, 0, CREATE_NEW, 0 );
    line( "create: CREATE_NEW existing %s", err_of( h ));
    if (h != INVALID_HANDLE_VALUE) CloseHandle( h );
    SetLastError( 0xdead );
    h = open_( "c2.txt", GENERIC_READ | GENERIC_WRITE, all, CREATE_ALWAYS, 0 );
    line( "create: CREATE_ALWAYS new %s", err_of( h ));
    CloseHandle( h );
    SetLastError( 0xdead );
    h = open_( "c2.txt", GENERIC_READ | GENERIC_WRITE, all, CREATE_ALWAYS, 0 );
    line( "create: CREATE_ALWAYS existing %s", err_of( h ));
    CloseHandle( h );
    SetLastError( 0xdead );
    h = open_( "c3.txt", GENERIC_READ, FILE_SHARE_READ, OPEN_ALWAYS, 0 );
    line( "create: OPEN_ALWAYS new %s, then write open %s", err_of( h ),
          try_open( "c3.txt", GENERIC_WRITE, all, NULL ));
    CloseHandle( h );
    SetLastError( 0xdead );
    h = open_( "c3.txt", GENERIC_READ, all, OPEN_ALWAYS, 0 );
    line( "create: OPEN_ALWAYS existing %s", err_of( h ));
    CloseHandle( h );
    /* a creation that conflicts with an open of the existing name */
    h = open_( "c3.txt", GENERIC_READ, 0, OPEN_EXISTING, 0 );
    SetLastError( 0xdead );
    h2 = open_( "c3.txt", GENERIC_WRITE, all, CREATE_ALWAYS, 0 );
    line( "create: CREATE_ALWAYS of a file held unshared %s", err_of( h2 ));
    if (h2 != INVALID_HANDLE_VALUE) CloseHandle( h2 );
    CloseHandle( h );

    /* attributes of new files */
    SetLastError( 0xdead );
    h = open_( "ro.txt", GENERIC_WRITE, 0, CREATE_NEW, FILE_ATTRIBUTE_READONLY );
    line( "create: read-only for writing %s, write %d", err_of( h ), WriteFile( h, "ro", 2, &n, NULL ));
    CloseHandle( h );
    /* CopyFile's destination of a read-only source (K4.6 review: a fallback after the name was made
       must still open it for writing) */
    SetLastError( 0xdead );
    h = open_( "ro2.txt", GENERIC_READ | GENERIC_WRITE | DELETE, 0, CREATE_ALWAYS, FILE_ATTRIBUTE_READONLY );
    line( "create: copy-like read-only %s, write %d", err_of( h ), WriteFile( h, "ro2", 3, &n, NULL ));
    CloseHandle( h );
    SetLastError( 0xdead );
    h = open_( "ro3.txt", GENERIC_READ, 0, CREATE_NEW, FILE_ATTRIBUTE_READONLY );
    line( "create: read-only for reading %s", err_of( h ));
    CloseHandle( h );
    path( p, "ro2.txt" );
    line( "create: copy-like attrs %#lx", GetFileAttributesA( p ) & 0x27 );
    SetFileAttributesA( p, FILE_ATTRIBUTE_NORMAL );
    path( p, "ro3.txt" );
    SetFileAttributesA( p, FILE_ATTRIBUTE_NORMAL );
    path( p, "ro.txt" );
    attrs = GetFileAttributesA( p );
    line( "create: read-only attrs %#lx, write open %s", attrs & 0x27, try_open( "ro.txt", GENERIC_WRITE, all, NULL ));
    SetFileAttributesA( p, FILE_ATTRIBUTE_NORMAL );
    h = open_( "hid.txt", GENERIC_WRITE, 0, CREATE_NEW, FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM );
    CloseHandle( h );
    path( p, "hid.txt" );
    line( "create: hidden attrs %#lx", GetFileAttributesA( p ) & 0x27 );
    h = open_( "run.exe", GENERIC_WRITE, 0, CREATE_NEW, 0 );
    CloseHandle( h );
    path( p, "run.exe" );
    line( "create: exe attrs %#lx", GetFileAttributesA( p ) & 0x27 );

    /* new directories */
    path( p, "cd" );
    line( "create: directory %d, again %d (%lu)", CreateDirectoryA( p, NULL ), CreateDirectoryA( p, NULL ),
          GetLastError() );
    line( "create: directory open %s, as a file %s", try_open( "cd", GENERIC_READ, all, NULL ),
          err_of( open_( "cd", GENERIC_WRITE, all, CREATE_NEW, 0 )));
    path( p, "cd\sub" );
    line( "create: subdirectory %d, a file in it %s", CreateDirectoryA( p, NULL ),
          err_of( h = open_( "cd\sub\f.txt", GENERIC_WRITE, 0, CREATE_NEW, 0 )));
    if (h != INVALID_HANDLE_VALUE) CloseHandle( h );
    path( p, "missing\f.txt" );
    SetLastError( 0xdead );
    h = CreateFileA( p, GENERIC_WRITE, 0, NULL, CREATE_NEW, 0, NULL );
    line( "create: in a missing directory %s", err_of( h ));

    /* many new files held open at once (beyond the handle pool and the name slots) */
    opened = 0;
    for (i = 0; i < ARRAY_SIZE(many); i++)
    {
        char name[32];
        snprintf( name, sizeof(name), "m%03d.txt", i );
        many[i] = open_( name, GENERIC_WRITE, FILE_SHARE_READ, CREATE_NEW, 0 );
        if (many[i] != INVALID_HANDLE_VALUE)
        {
            opened++;
            WriteFile( many[i], name, 4, &n, NULL );
        }
    }
    line( "create: %d of %d new files held", opened, (int)ARRAY_SIZE(many) );
    line( "create: held m007 child write %lu read %lu", run_child( "write", "m007.txt", NULL ),
          run_child( "read", "m007.txt", NULL ));
    for (i = 0; i < ARRAY_SIZE(many); i++) if (many[i] != INVALID_HANDLE_VALUE) CloseHandle( many[i] );
    contents( "m299.txt", buf, sizeof(buf) );
    line( "create: m299 contents %s", buf );

    /* a child creates a name (no sharing) while the parent opens it */
    {
        char cmd[3 * MAX_PATH];
        STARTUPINFOA si = { sizeof(si) };
        PROCESS_INFORMATION pi;
        DWORD code = 999, t0 = GetTickCount();
        const char *first = "none";

        path( p, "race.txt" );
        snprintf( cmd, sizeof(cmd), "\"%s\" child create \"%s\" 0", self, p );
        if (CreateProcessA( self, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi ))
        {
            /* until the child has made the name, then once more: the open must be refused while
             * the child holds it (no sharing) */
            while (GetTickCount() - t0 < 5000)
            {
                h = open_( "race.txt", GENERIC_READ, all, OPEN_EXISTING, 0 );
                if (h != INVALID_HANDLE_VALUE) { CloseHandle( h ); first = "opened"; break; }
                if (GetLastError() == ERROR_SHARING_VIOLATION) { first = "sharing violation"; break; }
            }
            WaitForSingleObject( pi.hProcess, 60000 );
            GetExitCodeProcess( pi.hProcess, &code );
            CloseHandle( pi.hProcess );
            CloseHandle( pi.hThread );
        }
        line( "create: racing open %s, child %lu, after %s", first, code,
              try_open( "race.txt", GENERIC_READ, all, NULL ));
    }
}

static double now_us(void)
{
    LARGE_INTEGER c, f;
    QueryPerformanceCounter( &c );
    QueryPerformanceFrequency( &f );
    return c.QuadPart * 1e6 / f.QuadPart;
}

int main( int argc, char **argv )
{
    double t;
    int i, n = 0;

    GetModuleFileNameA( NULL, self, sizeof(self) );
    if (argc > 3 && !strcmp( argv[1], "child" )) return child( argc, argv );
    if (argc < 2) return 2;
    if (!(out = fopen( argv[1], "w" ))) return 3;
    GetCurrentDirectoryA( sizeof(dir), dir );
    strcat( dir, "\\fileshare.d" );
    CreateDirectoryA( dir, NULL );

    sharing_cases();
    delete_cases();
    rename_cases();
    link_cases();
    inherit_case();
    dir_case();
    held_case();
    stress_case( 2 );
    stress_case( 3 );
    create_cases();
    overwrite_cases();

    /* timing: an existing file opened, read and closed */
    if (argc > 2) n = atoi( argv[2] );
    make( "t.txt", "time" );
    t = now_us();
    for (i = 0; i < n; i++)
    {
        HANDLE h = open_( "t.txt", GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_DELETE, OPEN_EXISTING, 0 );
        char b[8];
        DWORD r;
        ReadFile( h, b, sizeof(b), &r, NULL );
        CloseHandle( h );
    }
    if (n) printf( "time open+read+close %.1f\n", (now_us() - t) / n );
    /* K4.6 timing: a new file created, written and closed (CreateDirectory's directory first) */
    if (n)
    {
        char p[MAX_PATH];
        path( p, "tc" );
        CreateDirectoryA( p, NULL );
        t = now_us();
        for (i = 0; i < n; i++)
        {
            char name[32], b[4096] = { 0 };
            DWORD w;
            HANDLE h;
            snprintf( name, sizeof(name), "tc\\%d.bin", i );
            h = open_( name, GENERIC_WRITE, FILE_SHARE_READ, CREATE_ALWAYS, 0 );
            WriteFile( h, b, sizeof(b), &w, NULL );
            CloseHandle( h );
        }
        printf( "time create+write+close %.1f\n", (now_us() - t) / n );
    }
    line( "== end" );
    fclose( out );
    return 0;
}
