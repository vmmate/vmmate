/*
 * Engine probe `fileio` (patch 0070, file I/O in the process, own runtime K4;
 * docs/designs/k4-file-io.md). Directory listings of directories this process opened itself are
 * cached in the process, and the hidden bit of FileBasicInformation comes from the descriptor's
 * cache. Every result must be what Wine's own paths give: scripts/engine-probes.py runs it with the
 * family on, VMMATE_NT_FILE=0, VMMATE_NT_OBJ=0 and VMMATE_NT_VERIFY=FILE; the result lines
 * must be identical (64-bit and WoW64).
 *
 *   fileio.exe <out-file>
 *   fileio.exe child <op> <dir>      (internal: another process changing the directory)
 *   fileio.exe console               (K4.2: console writes completed by the server at once; the
 *                                     harness compares what conhost wrote to stdout)
 *   fileio.exe conchild <n>          (internal: another process on the same console)
 */
#include <windows.h>
#include <winternl.h>
#include <tlhelp32.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

__declspec(dllimport) NTSTATUS WINAPI NtQueryDirectoryFile( HANDLE, HANDLE, PIO_APC_ROUTINE, void *, IO_STATUS_BLOCK *,
                                                          void *, ULONG, FILE_INFORMATION_CLASS, BOOLEAN,
                                                          UNICODE_STRING *, BOOLEAN );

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
    snprintf( buf, 2 * MAX_PATH, "%s\\%s", dir, name );
}

static void touch( const char *name )
{
    char p[2 * MAX_PATH];
    HANDLE h;
    path( p, name );
    h = CreateFileA( p, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL );
    CloseHandle( h );
}

static void del( const char *name )
{
    char p[2 * MAX_PATH];
    path( p, name );
    DeleteFileA( p );
}

/* the names a FindFirstFile pattern lists, sorted into one line */
static int cmp( const void *a, const void *b )
{
    return strcmp( *(char *const *)a, *(char *const *)b );
}

static void list( const char *what, const char *pattern )
{
    char p[2 * MAX_PATH], buf[4096] = "", *names[256];
    WIN32_FIND_DATAA fd;
    HANDLE h;
    int n = 0, i;

    path( p, pattern );
    if ((h = FindFirstFileA( p, &fd )) != INVALID_HANDLE_VALUE)
    {
        do if (n < 256) names[n++] = _strdup( fd.cFileName ); while (FindNextFileA( h, &fd ));
        FindClose( h );
    }
    qsort( names, n, sizeof(*names), cmp );
    for (i = 0; i < n; i++)
    {
        strncat( buf, names[i], sizeof(buf) - strlen(buf) - 2 );
        strcat( buf, " " );
        free( names[i] );
    }
    line( "%s: %d [%s] error %lu", what, n, buf, n ? 0 : GetLastError() );
}

static HANDLE open_dir( void )
{
    return CreateFileA( dir, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL,
                        OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, NULL );
}

/* one entry per call through the native interface; returns the name or "" at the end */
static NTSTATUS next( HANDLE h, char *name, BOOLEAN restart, const WCHAR *mask )
{
    BYTE buf[1024];
    FILE_DIRECTORY_INFORMATION *info = (void *)buf;
    IO_STATUS_BLOCK io;
    UNICODE_STRING m, *pm = NULL;
    NTSTATUS s;

    if (mask)
    {
        m.Buffer = (WCHAR *)mask;
        m.Length = m.MaximumLength = lstrlenW( mask ) * sizeof(WCHAR);
        pm = &m;
    }
    s = NtQueryDirectoryFile( h, NULL, NULL, NULL, &io, buf, sizeof(buf), FileDirectoryInformation, TRUE, pm, restart );
    name[0] = 0;
    if (!s) WideCharToMultiByte( CP_ACP, 0, info->FileName, info->FileNameLength / 2, name, 64, NULL, NULL ),
            name[info->FileNameLength / 2] = 0;
    return s;
}

static void case_listing_changes( const char *self )
{
    char cmd[3 * MAX_PATH];
    STARTUPINFOA si = { sizeof(si) };
    PROCESS_INFORMATION pi;

    touch( "a.txt" );
    touch( "b.txt" );
    list( "two files", "*" );
    touch( "c.txt" );
    list( "after a create", "*" );
    del( "a.txt" );
    list( "after a delete", "*" );
    {
        char p[2 * MAX_PATH], q[2 * MAX_PATH];
        path( p, "b.txt" );
        path( q, "renamed.txt" );
        MoveFileA( p, q );
    }
    list( "after a rename", "*" );
    list( "a pattern", "*.txt" );
    list( "a missing name", "nothere.txt" );
    list( "one name", "c.txt" );
    snprintf( cmd, sizeof(cmd), "\"%s\" child create \"%s\"", self, dir );
    if (CreateProcessA( NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi ))
    {
        WaitForSingleObject( pi.hProcess, 30000 );
        CloseHandle( pi.hProcess );
        CloseHandle( pi.hThread );
    }
    list( "after another process created one", "*" );
}

/* a handle's listing is a snapshot from its first query; a duplicate shares the position */
static void case_handle_listing( void )
{
    HANDLE h = open_dir(), d = 0;
    char n1[64], n2[64], n3[64];
    NTSTATUS s1, s2, s3;
    int count = 0;

    s1 = next( h, n1, TRUE, NULL );
    touch( "late.txt" );  /* not in this handle's snapshot */
    DuplicateHandle( GetCurrentProcess(), h, GetCurrentProcess(), &d, 0, FALSE, DUPLICATE_SAME_ACCESS );
    s2 = next( d, n2, FALSE, NULL );
    s3 = next( h, n3, FALSE, NULL );
    line( "first entries: %08lx %s, through the duplicate %08lx %s, then %08lx %s, all different %d",
          s1, n1, s2, n2, s3, n3, strcmp( n1, n2 ) && strcmp( n2, n3 ) && strcmp( n1, n3 ));
    while (!next( h, n1, FALSE, NULL )) if (!strcmp( n1, "late.txt" )) count++;
    line( "late.txt in the old snapshot: %d", count );
    count = 0;
    if (!next( d, n1, TRUE, NULL ))
        do if (!strcmp( n1, "late.txt" )) count++; while (!next( d, n1, FALSE, NULL ));
    line( "after a restart: late.txt %d", count );
    s1 = next( d, n1, TRUE, L"c.txt" );
    s2 = next( d, n2, FALSE, NULL );
    line( "restart with a mask: %08lx %s, then %08lx", s1, n1, s2 );
    CloseHandle( h );
    s1 = next( d, n1, TRUE, NULL );
    line( "the duplicate after the original's close: %08lx", s1 );
    CloseHandle( d );
    del( "late.txt" );
}

static void case_hidden( void )
{
    char p[2 * MAX_PATH];
    FILE_BASIC_INFO bi;
    HANDLE h;
    DWORD a1, a2;

    path( p, ".dotfile" );
    h = CreateFileA( p, GENERIC_READ | GENERIC_WRITE | FILE_WRITE_ATTRIBUTES, 0, NULL, CREATE_ALWAYS, 0, NULL );
    GetFileInformationByHandleEx( h, FileBasicInfo, &bi, sizeof(bi) );
    bi.FileAttributes = FILE_ATTRIBUTE_READONLY;
    SetFileInformationByHandle( h, FileBasicInfo, &bi, sizeof(bi) );
    CloseHandle( h );
    a1 = GetFileAttributesA( p );
    path( p, "plain.txt" );
    h = CreateFileA( p, GENERIC_READ | GENERIC_WRITE | FILE_WRITE_ATTRIBUTES, 0, NULL, CREATE_ALWAYS, 0, NULL );
    GetFileInformationByHandleEx( h, FileBasicInfo, &bi, sizeof(bi) );
    bi.FileAttributes = FILE_ATTRIBUTE_HIDDEN;
    SetFileInformationByHandle( h, FileBasicInfo, &bi, sizeof(bi) );
    CloseHandle( h );
    a2 = GetFileAttributesA( p );
    line( "attributes: dot file %lx, hidden plain %lx", a1, a2 );
    /* renamed to a dot name through the handle, then attributes set */
    h = CreateFileA( p, GENERIC_READ | GENERIC_WRITE | DELETE | FILE_WRITE_ATTRIBUTES, 0, NULL, OPEN_EXISTING, 0, NULL );
    {
        BYTE buf[sizeof(FILE_RENAME_INFO) + 64 * 2];
        FILE_RENAME_INFO *ri = (void *)buf;
        char q[2 * MAX_PATH];
        WCHAR wq[2 * MAX_PATH];
        path( q, ".renamed" );
        MultiByteToWideChar( CP_ACP, 0, q, -1, wq, 2 * MAX_PATH );
        memset( buf, 0, sizeof(buf) );
        ri->ReplaceIfExists = TRUE;
        ri->FileNameLength = lstrlenW( wq ) * 2;
        if (ri->FileNameLength <= 64 * 2) memcpy( ri->FileName, wq, ri->FileNameLength );
        line( "rename to a dot name: %d", ri->FileNameLength <= 64 * 2 &&
              SetFileInformationByHandle( h, FileRenameInfo, ri, sizeof(buf) ));
    }
    GetFileInformationByHandleEx( h, FileBasicInfo, &bi, sizeof(bi) );
    bi.FileAttributes = FILE_ATTRIBUTE_ARCHIVE;
    SetFileInformationByHandle( h, FileBasicInfo, &bi, sizeof(bi) );
    CloseHandle( h );
    path( p, ".renamed" );
    line( "after the rename: %lx", GetFileAttributesA( p ));
    SetFileAttributesA( p, FILE_ATTRIBUTE_NORMAL );
    DeleteFileA( p );
    path( p, ".dotfile" );
    SetFileAttributesA( p, FILE_ATTRIBUTE_NORMAL );
    DeleteFileA( p );
}

static void case_many( void )
{
    char name[32];
    int i, found = 0;
    for (i = 0; i < 300; i++)
    {
        snprintf( name, sizeof(name), "m%03d.txt", i );
        touch( name );
        {
            char p[2 * MAX_PATH];
            WIN32_FIND_DATAA fd;
            HANDLE h;
            path( p, name );
            if ((h = FindFirstFileA( p, &fd )) != INVALID_HANDLE_VALUE)
            {
                found += !strcmp( fd.cFileName, name );
                FindClose( h );
            }
        }
    }
    line( "300 creates each found right after: %d", found );
    for (i = 0; i < 300; i++)
    {
        snprintf( name, sizeof(name), "m%03d.txt", i );
        del( name );
    }
    list( "after deleting them", "m*.txt" );
}

/* ---- K4.2: console output. Every line must reach conhost in the order written, from this
 * process and from a child on the same console, before and after queries that conhost answers,
 * and up to this process's exit; joins must never split a character. ---- */
static HANDLE con = INVALID_HANDLE_VALUE;

/* the console's screen buffer: the inherited console, else a new one (the harness's stdout is a pipe) */
static int open_console( void )
{
    con = CreateFileW( L"CONOUT$", GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE,
                       NULL, OPEN_EXISTING, 0, NULL );
    if (con != INVALID_HANDLE_VALUE) return 1;
    if (!AllocConsole()) return 0;
    con = CreateFileW( L"CONOUT$", GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE,
                       NULL, OPEN_EXISTING, 0, NULL );
    return con != INVALID_HANDLE_VALUE ? 2 : 0;
}

static void wcon( const WCHAR *s )
{
    DWORD n;
    WriteConsoleW( con, s, (DWORD)wcslen( s ), &n, NULL );
}

static void wfile( const char *s, DWORD len )
{
    DWORD n;
    WriteFile( con, s, len, &n, NULL );
}

static int console_main( void )
{
    HANDLE so;
    CONSOLE_SCREEN_BUFFER_INFO info;
    STARTUPINFOA si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    char cmd[2 * MAX_PATH], buf[128];
    WCHAR wbuf[128];
    DWORD n, written = 0, mode = 0;
    int i, ok;

    int how = open_console();
    so = con;
    ok = GetConsoleMode( so, &mode );
    snprintf( buf, sizeof(buf), "console %d mode ok %d\n", how, ok );
    wfile( buf, (DWORD)strlen( buf ));
    for (i = 0; i < 300; i++)  /* 7-Zip's pattern: one short line per call */
    {
        swprintf( wbuf, 128, L"wc line %03d \x00e9\x00e8\n", i );
        wcon( wbuf );
    }
    /* a surrogate pair split over two writes, then a lone high surrogate before a newline */
    wcon( L"pair [\xd83d" ); wcon( L"\xde00]\n" );
    for (i = 0; i < 100; i++)
    {
        int len = snprintf( buf, sizeof(buf), "wf line %03d\n", i );
        ok = WriteFile( so, buf, len, &n, NULL );
        written += ok ? n : 0;
    }
    snprintf( buf, sizeof(buf), "wf written %lu\n", (unsigned long)written );
    wfile( buf, (DWORD)strlen( buf ));
    /* a UTF-8 character split over two WriteFile calls */
    SetConsoleOutputCP( CP_UTF8 );
    wfile( "utf8 caf\xc3", 9 ); wfile( "\xa9 ok\n", 5 );
    /* conhost answers queries in queue order: the cursor is after the text written just before */
    wcon( L"abc" );
    GetConsoleScreenBufferInfo( so, &info );
    snprintf( buf, sizeof(buf), " cursor x %d\n", info.dwCursorPosition.X );
    wfile( buf, (DWORD)strlen( buf ));
    /* the output mode: answered by the server once known, so every change must show at once */
    {
        DWORD m0 = 0, m1 = 0, m2 = 0, m3 = 0;
        int r0 = GetConsoleMode( so, &m0 ), r1, r2, r3;
        GetConsoleMode( so, &m1 );  /* the second ask may come from the server */
        SetConsoleMode( so, m0 & ~ENABLE_WRAP_AT_EOL_OUTPUT );
        r1 = GetConsoleMode( so, &m1 );
        SetConsoleMode( so, m0 );
        r2 = GetConsoleMode( so, &m2 );
        for (i = 0; i < 20; i++) { GetConsoleMode( so, &m3 ); swprintf( wbuf, 128, L"mode loop %02d %lx\n", i, m3 ); wcon( wbuf ); }
        r3 = GetConsoleMode( (HANDLE)0x1234, &m3 );  /* not a console */
        snprintf( buf, sizeof(buf), "modes %d %lx / %d %lx / %d %lx / bad %d %lu\n", r0, m0, r1, m1, r2, m2,
                  r3, GetLastError() );
        wfile( buf, (DWORD)strlen( buf ));
        /* a child changes the mode: the parent must see the child's value */
        snprintf( cmd, sizeof(cmd), "\"%s\" conmode", __argv[0] );
        if (CreateProcessA( NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi ))
        {
            WaitForSingleObject( pi.hProcess, INFINITE );
            CloseHandle( pi.hThread );
            CloseHandle( pi.hProcess );
        }
        GetConsoleMode( so, &m1 );
        snprintf( buf, sizeof(buf), "mode after child %lx\n", m1 );
        wfile( buf, (DWORD)strlen( buf ));
        SetConsoleMode( so, m0 );
        GetConsoleMode( so, &m1 );
        snprintf( buf, sizeof(buf), "mode restored %lx\n", m1 );
        wfile( buf, (DWORD)strlen( buf ));
    }
    /* K4.5: modes answered in the process are the buffer's, whatever the handle: a duplicate, a
     * second screen buffer with its own mode, a closed buffer's handle value reused by a new one */
    {
        HANDLE dup = NULL, sb2;
        DWORD md = 0, mb = 0, mb2 = 0, m1 = 0, mn = 0;

        DuplicateHandle( GetCurrentProcess(), so, GetCurrentProcess(), &dup, 0, FALSE, DUPLICATE_SAME_ACCESS );
        GetConsoleMode( dup, &md );
        GetConsoleMode( dup, &md );
        sb2 = CreateConsoleScreenBuffer( GENERIC_READ | GENERIC_WRITE, 0, NULL, CONSOLE_TEXTMODE_BUFFER, NULL );
        GetConsoleMode( sb2, &mb );
        GetConsoleMode( sb2, &mb );
        SetConsoleMode( sb2, mb ^ ENABLE_WRAP_AT_EOL_OUTPUT );
        GetConsoleMode( sb2, &mb2 );
        GetConsoleMode( sb2, &mb2 );
        GetConsoleMode( so, &m1 );
        CloseHandle( sb2 );
        CloseHandle( dup );
        sb2 = CreateConsoleScreenBuffer( GENERIC_READ | GENERIC_WRITE, 0, NULL, CONSOLE_TEXTMODE_BUFFER, NULL );
        GetConsoleMode( sb2, &mn );
        GetConsoleMode( sb2, &mn );
        CloseHandle( sb2 );
        snprintf( buf, sizeof(buf), "dup %lx, second buffer %lx then %lx, first %lx, new buffer %lx\n",
                  md, mb, mb2, m1, mn );
        wfile( buf, (DWORD)strlen( buf ));
        /* the standard output handle (a console output object: the active buffer's mode), before and
         * after the active buffer's mode changes through another handle */
        {
            HANDLE std = GetStdHandle( STD_OUTPUT_HANDLE );
            DWORD s0 = 0, s1 = 0, s2 = 0, a0 = 0;
            int r = GetConsoleMode( std, &s0 );
            GetConsoleMode( std, &s0 );
            GetConsoleMode( so, &a0 );
            SetConsoleMode( so, a0 ^ ENABLE_WRAP_AT_EOL_OUTPUT );
            GetConsoleMode( std, &s1 );
            GetConsoleMode( std, &s1 );
            SetConsoleMode( so, a0 );
            GetConsoleMode( std, &s2 );
            GetConsoleMode( std, &s2 );
            snprintf( buf, sizeof(buf), "std %d %lx, changed %lx, back %lx\n", r, s0, s1, s2 );
            wfile( buf, (DWORD)strlen( buf ));
        }
    }
    /* K4.5 review: a child with a console of its own whose conhost goes away */
    {
        char res[MAX_PATH], line_buf[512];
        FILE *rf;
        GetTempPathA( sizeof(res), res );
        strcat( res, "vmmconkill.txt" );
        DeleteFileA( res );
        snprintf( cmd, sizeof(cmd), "\"%s\" conkill \"%s\"", __argv[0], res );
        if (CreateProcessA( NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi ))
        {
            WaitForSingleObject( pi.hProcess, 60000 );
            CloseHandle( pi.hThread );
            CloseHandle( pi.hProcess );
        }
        if ((rf = fopen( res, "r" )))
        {
            while (fgets( line_buf, sizeof(line_buf), rf )) wfile( line_buf, (DWORD)strlen( line_buf ));
            fclose( rf );
        }
        else wfile( "conkill: no result\n", 19 );
        DeleteFileA( res );
        /* a child on this console leaves it, this process stays */
        snprintf( cmd, sizeof(cmd), "\"%s\" confree \"%s\"", __argv[0], res );
        if (CreateProcessA( NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi ))
        {
            WaitForSingleObject( pi.hProcess, 60000 );
            CloseHandle( pi.hThread );
            CloseHandle( pi.hProcess );
        }
        if ((rf = fopen( res, "r" )))
        {
            while (fgets( line_buf, sizeof(line_buf), rf )) wfile( line_buf, (DWORD)strlen( line_buf ));
            fclose( rf );
        }
        else wfile( "confree: no result\n", 19 );
        DeleteFileA( res );
    }
    for (i = 0; i < 50; i++) { swprintf( wbuf, 128, L"before child %02d\n", i ); wcon( wbuf ); }
    snprintf( cmd, sizeof(cmd), "\"%s\" conchild 40", __argv[0] );
    if (CreateProcessA( NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi ))
    {
        WaitForSingleObject( pi.hProcess, INFINITE );
        CloseHandle( pi.hThread );
        CloseHandle( pi.hProcess );
    }
    for (i = 0; i < 50; i++) { swprintf( wbuf, 128, L"after child %02d\n", i ); wcon( wbuf ); }
    wfile( "writefile line\n", 15 );
    for (i = 0; i < 1500; i++)  /* then exit at once: everything written must still appear */
    {
        swprintf( wbuf, 128, L"tail %03d\n", i );
        wcon( wbuf );
    }
    wcon( L"== end\n" );
    return 0;
}

/* K4.5 review: a console of its own, left so that its conhost exits. Modes asked before and after, on the
 * standard output (a console output object), CONOUT$ and a second screen buffer, and across a
 * change of active buffer; the results go to a file (this console has no reader). */
static int conkill_main( const char *res )
{
    FILE *f = fopen( res, "w" );
    HANDLE so, std, sb, snap;
    DWORD m, a = 0, b = 0, c = 0, d = 0, e = 0;
    PROCESSENTRY32 pe = { sizeof(pe) };
    int killed = 0, r1, r2, r3;

    if (!f) return 1;
    FreeConsole();
    AllocConsole();
    so = CreateFileA( "CONOUT$", GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL,
                      OPEN_EXISTING, 0, NULL );
    std = GetStdHandle( STD_OUTPUT_HANDLE );
    sb = CreateConsoleScreenBuffer( GENERIC_READ | GENERIC_WRITE, 0, NULL, CONSOLE_TEXTMODE_BUFFER, NULL );
    GetConsoleMode( so, &a ); GetConsoleMode( so, &a );
    GetConsoleMode( std, &b ); GetConsoleMode( std, &b );
    GetConsoleMode( sb, &c ); GetConsoleMode( sb, &c );
    SetConsoleMode( sb, c ^ ENABLE_WRAP_AT_EOL_OUTPUT );
    SetConsoleActiveScreenBuffer( sb );
    GetConsoleMode( std, &d ); GetConsoleMode( std, &d );
    SetConsoleActiveScreenBuffer( so );
    GetConsoleMode( std, &e ); GetConsoleMode( std, &e );
    fprintf( f, "own console: conout %lx, std %lx, second %lx, std with second active %lx, back %lx\n",
             a, b, c, d, e );
    fflush( f );
    /* the process leaves its console, the only one attached to it: conhost exits and the console
     * goes, the handles stay (killing conhost would end this process with it) */
    FreeConsole();
    snap = CreateToolhelp32Snapshot( TH32CS_SNAPPROCESS, 0 );
    if (snap != INVALID_HANDLE_VALUE && Process32First( snap, &pe ))
    {
        do
        {
            HANDLE p;
            if (pe.th32ParentProcessID != GetCurrentProcessId() || _stricmp( pe.szExeFile, "conhost.exe" )) continue;
            if ((p = OpenProcess( SYNCHRONIZE, FALSE, pe.th32ProcessID )))
            {
                killed += WaitForSingleObject( p, 10000 ) == WAIT_OBJECT_0;
                CloseHandle( p );
            }
        } while (Process32Next( snap, &pe ));
        CloseHandle( snap );
    }
    Sleep( 200 );
    m = 0;
    r1 = GetConsoleMode( std, &m );
    /* whether conhost was still found depends on timing: not printed */
    fprintf( f, "console left: std %d err %lu", r1, r1 ? 0 : GetLastError() );
    r2 = GetConsoleMode( so, &m );
    fprintf( f, ", conout %d err %lu", r2, r2 ? 0 : GetLastError() );
    r3 = GetConsoleMode( sb, &m );
    fprintf( f, ", second %d err %lu\n", r3, r3 ? 0 : GetLastError() );
    fclose( f );
    return 0;
}

/* K4.5 follow-up: on the parent's console, then FreeConsole while the parent stays attached: the
 * standard output (a console output object: the caller's console, now none) fails, a screen buffer
 * handle (the buffer is still the console's) still answers */
static int confree_main( const char *res )
{
    FILE *f = fopen( res, "w" );
    HANDLE so, std;
    DWORD a = 0, b = 0, m = 0;
    int r1, r2;

    if (!f) return 1;
    so = CreateFileA( "CONOUT$", GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL,
                      OPEN_EXISTING, 0, NULL );
    std = GetStdHandle( STD_OUTPUT_HANDLE );
    GetConsoleMode( std, &a ); GetConsoleMode( std, &a );
    GetConsoleMode( so, &b ); GetConsoleMode( so, &b );
    FreeConsole();
    r1 = GetConsoleMode( std, &m );
    fprintf( f, "child left the shared console: before std %lx conout %lx; after std %d err %lu", a, b, r1,
             r1 ? 0 : GetLastError() );
    m = 0;
    r2 = GetConsoleMode( so, &m );
    GetConsoleMode( so, &m );
    fprintf( f, ", conout %d %lx\n", r2, m );
    fclose( f );
    return 0;
}

int main( int argc, char **argv )
{
    if (argc > 1 && !strcmp( argv[1], "console" )) return console_main();
    if (argc > 2 && !strcmp( argv[1], "conkill" )) return conkill_main( argv[2] );
    if (argc > 2 && !strcmp( argv[1], "confree" )) return confree_main( argv[2] );
    if (argc > 1 && !strcmp( argv[1], "conmode" ))
    {
        DWORD m = 0;
        open_console();
        GetConsoleMode( con, &m );
        SetConsoleMode( con, m ^ ENABLE_WRAP_AT_EOL_OUTPUT );
        return 0;
    }
    if (argc > 2 && !strcmp( argv[1], "conchild" ))
    {
        WCHAR wbuf[64];
        int i, n = atoi( argv[2] );
        open_console();
        for (i = 0; i < n; i++) { swprintf( wbuf, 64, L"child %02d\n", i ); wcon( wbuf ); }
        return 0;
    }
    if (argc > 3 && !strcmp( argv[1], "child" ))
    {
        strncpy( dir, argv[3], sizeof(dir) - 1 );
        touch( "from-child.txt" );
        return 0;
    }
    if (argc < 2 || !(out = fopen( argv[1], "w" ))) return 1;
    GetTempPathA( sizeof(dir), dir );
    strcat( dir, "vmmfileio" );
    CreateDirectoryA( dir, NULL );

    case_listing_changes( argv[0] );
    case_handle_listing();
    case_hidden();
    case_many();
    {
        char p[2 * MAX_PATH];
        const char *rest[] = { "c.txt", "renamed.txt", "from-child.txt" };
        int i;
        for (i = 0; i < 3; i++) { path( p, rest[i] ); DeleteFileA( p ); }
    }
    line( "rmdir: %d", RemoveDirectoryA( dir ));
    line( "== end" );
    fclose( out );
    return 0;
}
