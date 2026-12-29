/* x64_smc.exe: x86-64 code that rewrites code it already ran, without FlushInstructionCache
 * (x86 needs none). This is what JIT compilers inside x64 programs do: KeePassXC's Qt regular
 * expressions run PCRE2's sljit code from a PAGE_EXECUTE_READWRITE chunk whose freed space is
 * reused for new code; the emulator kept running the old translation and jumped to 0x1 (lane C).
 * Covers: rewriting a function in place with plain x64 stores, with memcpy
 * (ARM64EC ucrtbase, so the write comes from native code), from another thread, reusing the
 * same bytes many times (sljit's allocator), and code next to data on the same page.
 * Also memory committed again over translated code (Wine applies the protection to the host
 * pages again, which lifted the emulator's write protection without a fault) and V8's reuse of a
 * pooled code page: MEM_RESET, MEM_COMMIT, new code (VSCodium/Node workers, emu-11).
 * emu-12: the same commit made by another process, a native arm64
 * one (x64_smc.exe of the probe build, run as `x64_smc.exe commit <pid> <addr> <flag>`), while
 * a second thread spins in generated code and rewrites the page as soon as the other process
 * sets its flag: no thread of ours passes a system call between the commit and the rewrite.
 * And full-range instruction-cache flushes (FlushInstructionCache with size 0: the emulator's
 * FlushInstructionCacheHeavy, whose size word has bit 63 set, which marks commits on the
 * emulator's flush call).
 * emu-12b: a race of a protection change with a rewrite: one thread VirtualProtects an RWX JIT
 * page over and over, then commits it again over and over (Wine applies the protection to its
 * host page again each time; a protection change also drops the page's translations, a commit
 * does not), another writes new code there in a tight loop, the main thread runs it: every
 * version must run (the engine's filter keeps the host page write-protected throughout; emu-12
 * re-protected it only after Wine's mprotect, and a write in between left the old translation
 * running). And kernel
 * writes over hot translated code and into a buffer on its host page: recv (synchronous and
 * overlapped), ReadFile from a pipe and a file, ReadProcessMemory through a real handle of this
 * process: the data arrives and the new code runs.
 *
 * Build: crates/vmmate-xtajit/build.sh tests (x86_64-w64-mingw32-clang -O2); scripts/engine-probes.py
 * builds x64_smc.exe (native arm64: the helper only), x64_smcx64.exe and x64_smc32.exe.
 */
#include <winsock2.h>
#include <windows.h>
#include <stdio.h>
#include <string.h>

/* `x64_smc.exe commit <pid> <addr> <flag>`: commit 16 KiB at <addr> of process <pid>
 * PAGE_EXECUTE_READWRITE (VirtualAllocEx: an APC in the target), then set the int at <flag>
 * there to 1 (a plain remote write into a data page). Exit 0 when both worked. */
static int commit_helper( int argc, char **argv )
{
    DWORD pid = strtoul( argv[2], NULL, 0 );
    void *addr = (void *)(ULONG_PTR)strtoull( argv[3], NULL, 0 );
    void *flag = (void *)(ULONG_PTR)strtoull( argv[4], NULL, 0 );
    LONG one = 1;
    SIZE_T done = 0;
    HANDLE h = OpenProcess( PROCESS_VM_OPERATION | PROCESS_VM_WRITE | PROCESS_VM_READ |
                            PROCESS_QUERY_INFORMATION, FALSE, pid );

    if (!h) return 3;
    if (VirtualAllocEx( h, addr, 0x4000, MEM_COMMIT, PAGE_EXECUTE_READWRITE ) != addr) return 4;
    if (!WriteProcessMemory( h, flag, &one, sizeof(one), &done ) || done != sizeof(one)) return 5;
    CloseHandle( h );
    return 0;
}

#if defined(__x86_64__) || defined(__i386__)

typedef int (*fn_t)(void);

static unsigned char *code;
static int failures;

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

static DWORD WINAPI writer( void *arg )
{
    emit( code + 0x100, 0x7777 );
    return 0;
}

static volatile LONG *remote_flag;
static volatile int spinner_result;

/* Spins in generated code (no call, no system call) until the other process set the flag, then
 * rewrites code it ran before and runs it: only a write fault can tell the emulator. */
static DWORD WINAPI spinner( void *arg )
{
    unsigned long long n;
    spinner_result = ((fn_t)(code + 0x10400))();
    for (n = 0; n < 20000000000ull && !*remote_flag; n++) ;
    if (!*remote_flag) { spinner_result = -1; return 0; }
    emit( code + 0x10400, 0x32 );
    spinner_result = ((fn_t)(code + 0x10400))();
    return 0;
}

/* The commit made by another process (native arm64 x64_smc.exe beside this one). -1: no helper. */
static int remote_commit( void )
{
    char path[MAX_PATH], cmd[MAX_PATH + 128], *slash;
    STARTUPINFOA si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    DWORD code_exit = 99;
    HANDLE th;
    int ok;

    GetModuleFileNameA( NULL, path, sizeof(path) );
    if (!(slash = strrchr( path, '\\' ))) return -1;
    strcpy( slash + 1, "x64_smc.exe" );
    if (GetFileAttributesA( path ) == INVALID_FILE_ATTRIBUTES) return -1;
    remote_flag = VirtualAlloc( NULL, 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE );
    emit( code + 0x10400, 0x31 );
    ok = ((fn_t)(code + 0x10400))() == 0x31;
    th = CreateThread( NULL, 0, spinner, NULL, 0, NULL );
    while (spinner_result != 0x31) Sleep( 1 );         /* it ran the old code once */
    sprintf( cmd, "\"%s\" commit %lu %#llx %#llx", path, GetCurrentProcessId(), (unsigned long long)(ULONG_PTR)(code + 0x10000), (unsigned long long)(ULONG_PTR)remote_flag );
    if (!CreateProcessA( path, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi ))
    {
        *remote_flag = 1;
        WaitForSingleObject( th, INFINITE );
        printf( "remote commit: helper did not start (%lu)\n", GetLastError() );
        return 0;
    }
    WaitForSingleObject( pi.hProcess, INFINITE );
    GetExitCodeProcess( pi.hProcess, &code_exit );
    CloseHandle( pi.hProcess );
    CloseHandle( pi.hThread );
    if (code_exit) *remote_flag = 1;
    WaitForSingleObject( th, INFINITE );
    CloseHandle( th );
    if (code_exit) printf( "remote commit: helper exit %lu\n", code_exit );
    return ok && !code_exit && spinner_result == 0x32;
}

/* the protection race: the protector, the rewriter and the main thread's runs */
static volatile LONG race_stop, race_version, race_seen, race_ran;
static volatile LONG race_protects, race_commits;

/* VirtualProtect while the rewriter is at its first 1000 versions, then commits */
static DWORD WINAPI race_protector( void *arg )
{
    DWORD old;
    while (!race_stop)
    {
        if (race_version <= 1000)
        {
            VirtualProtect( code + 0x18000, 0x4000, PAGE_EXECUTE_READWRITE, &old );
            InterlockedIncrement( &race_protects );
        }
        else
        {
            VirtualAlloc( code + 0x18000, 0x4000, MEM_COMMIT, PAGE_EXECUTE_READWRITE );
            InterlockedIncrement( &race_commits );
        }
    }
    return 0;
}

/* writes version v, publishes it, waits until the main thread ran it (10 s at most: a stale translation runs forever) */
static DWORD WINAPI race_rewriter( void *arg )
{
    LONG v;
    DWORD t;
    for (v = 1; v <= 3000 && !race_stop; v++)
    {
        emit( code + 0x18400, 0x1000 + v );
        InterlockedExchange( &race_version, v );
        for (t = GetTickCount(); race_seen != v && GetTickCount() - t < 10000; ) ;
        if (race_seen != v) { printf( "protection race: version %ld never ran in 10 s (it ran %#lx; %ld protects, %ld commits)\n", v, race_ran, race_protects, race_commits ); return 1; }
    }
    return 0;
}

static int protection_race( void )
{
    HANDLE th[2];
    DWORD rc = 1, t = GetTickCount();
    LONG v;
    int r;

    emit( code + 0x18400, 0x1000 );
    if (((fn_t)(code + 0x18400))() != 0x1000) return 0;
    race_stop = 0; race_version = 0; race_seen = 0;
    th[0] = CreateThread( NULL, 0, race_protector, NULL, 0, NULL );
    th[1] = CreateThread( NULL, 0, race_rewriter, NULL, 0, NULL );
    while (WaitForSingleObject( th[1], 0 ) == WAIT_TIMEOUT && GetTickCount() - t < 60000)
    {
        v = race_version;
        r = ((fn_t)(code + 0x18400))();
        race_ran = r;
        if (v && r == 0x1000 + v) race_seen = v;
    }
    race_stop = 1;
    WaitForMultipleObjects( 2, th, TRUE, INFINITE );
    GetExitCodeThread( th[1], &rc );
    CloseHandle( th[0] );
    CloseHandle( th[1] );
    printf( "protection race: %ld versions, %ld protects, %ld commits\n", race_seen, race_protects, race_commits );
    return !rc && race_seen == 3000;
}

/* kernel writes (recv, overlapped recv, pipe and file ReadFile, ReadProcessMemory through a real
 * handle) of new code over translated hot code at +0x1c040, and of data into a buffer on the same
 * 16 KiB host page (+0x1d000): the data arrives and the new code runs */
static int kw_hot( int want )
{
    int k, r = 0;
    for (k = 0; k < 1000; k++) r = ((fn_t)(code + 0x1c040))();   /* hot: translated, page write-protected */
    return r == want;
}

static int kw_check( const char *what, int ok, int want )
{
    int r = ((fn_t)(code + 0x1c040))();
    if (!ok || r != want) printf( "kernel writes: %s: ok %d code %#x (want %#x)\n", what, ok, r, want );
    return ok && r == want;
}

static int kernel_writes( void )
{
    WSADATA wsa;
    SOCKET l, c, a;
    struct sockaddr_in sin;
    int len = sizeof(sin), ok = 1, n, v = 0x60;
    unsigned char src[6];
    char *buf = (char *)code + 0x1d000;
    WSABUF wb;
    DWORD got = 0, flags = 0;
    WSAOVERLAPPED ov;
    HANDLE rd, wr, self, f;
    SIZE_T done = 0;
    char path[MAX_PATH];
    static const char msg[] = "kernel write";

    emit( code + 0x1c040, v );
    if (!kw_hot( v ) || WSAStartup( MAKEWORD(2, 2), &wsa )) return 0;
    l = socket( AF_INET, SOCK_STREAM, IPPROTO_TCP );
    memset( &sin, 0, sizeof(sin) );
    sin.sin_family = AF_INET;
    sin.sin_addr.s_addr = htonl( INADDR_LOOPBACK );
    if (bind( l, (struct sockaddr *)&sin, sizeof(sin) ) || listen( l, 1 ) ||
        getsockname( l, (struct sockaddr *)&sin, &len )) { printf( "kernel writes: no socket (%d)\n", WSAGetLastError() ); return 0; }
    c = socket( AF_INET, SOCK_STREAM, IPPROTO_TCP );
    if (connect( c, (struct sockaddr *)&sin, sizeof(sin) ) || (a = accept( l, NULL, NULL )) == INVALID_SOCKET) return 0;

    /* synchronous recv: data beside the code, then new code over it */
    send( c, msg, sizeof(msg), 0 );
    Sleep( 20 );
    memset( buf, 0, 0x400 );
    kw_hot( v );
    n = recv( a, buf, sizeof(msg), MSG_WAITALL );
    ok &= kw_check( "recv beside code", n == sizeof(msg) && !memcmp( buf, msg, sizeof(msg) ), v );
    emit( src, ++v );
    send( c, (char *)src, 6, 0 );
    Sleep( 20 );
    kw_hot( v - 1 );
    n = recv( a, (char *)code + 0x1c040, 6, MSG_WAITALL );
    ok &= kw_check( "recv of new code", n == 6, v );

    /* overlapped recv, pending when the data comes (Wine's async receive) */
    memset( &ov, 0, sizeof(ov) );
    ov.hEvent = WSACreateEvent();
    emit( src, ++v );
    wb.buf = (char *)code + 0x1c040; wb.len = 6;
    if (WSARecv( a, &wb, 1, &got, &flags, &ov, NULL ) && WSAGetLastError() != WSA_IO_PENDING) { printf( "kernel writes: WSARecv %d\n", WSAGetLastError() ); ok = 0; }
    else
    {
        kw_hot( v - 1 );
        send( c, (char *)src, 6, 0 );
        ok &= kw_check( "overlapped recv of new code", WSAGetOverlappedResult( a, &ov, &got, TRUE, &flags ) && got == 6, v );
    }
    WSACloseEvent( ov.hEvent );
    closesocket( a ); closesocket( c ); closesocket( l );
    WSACleanup();

    /* ReadFile from a pipe */
    if (CreatePipe( &rd, &wr, NULL, 0 ))
    {
        emit( src, ++v );
        WriteFile( wr, src, 6, &got, NULL );
        kw_hot( v - 1 );
        ok &= kw_check( "pipe read of new code", ReadFile( rd, code + 0x1c040, 6, &got, NULL ) && got == 6, v );
        CloseHandle( rd ); CloseHandle( wr );
    }

    /* ReadFile from a file */
    GetTempPathA( sizeof(path), path );
    strcat( path, "x64_smc.bin" );
    f = CreateFileA( path, GENERIC_READ | GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, FILE_FLAG_DELETE_ON_CLOSE, NULL );
    if (f != INVALID_HANDLE_VALUE)
    {
        emit( src, ++v );
        WriteFile( f, src, 6, &got, NULL );
        SetFilePointer( f, 0, NULL, FILE_BEGIN );
        kw_hot( v - 1 );
        ok &= kw_check( "file read of new code", ReadFile( f, code + 0x1c040, 6, &got, NULL ) && got == 6, v );
        CloseHandle( f );
    }

    /* ReadProcessMemory through a real handle (not the pseudo handle: Wine copies that itself) */
    if ((self = OpenProcess( PROCESS_VM_READ, FALSE, GetCurrentProcessId() )))
    {
        emit( src, ++v );
        kw_hot( v - 1 );
        ok &= kw_check( "ReadProcessMemory of new code", ReadProcessMemory( self, src, code + 0x1c040, 6, &done ) && done == 6, v );
        CloseHandle( self );
    }

    emit( code + 0x1c040, ++v );
    ok &= kw_check( "rewrite after them", 1, v );
    return ok;
}

int main( int argc, char **argv )
{
    volatile int *data;
    unsigned char tmp[6];
    int i, ok;
    HANDLE th;

    if (argc == 5 && !strcmp( argv[1], "commit" )) return commit_helper( argc, argv );
    setvbuf( stdout, NULL, _IONBF, 0 );
    code = VirtualAlloc( NULL, 0x20000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE );

    emit( code, 1 );
    ok = ((fn_t)code)() == 1;
    emit( code, 2 );                                   /* plain x64 stores */
    check( ok && ((fn_t)code)() == 2, "rewrite with x64 stores" );

    emit( tmp, 3 );
    memcpy( code, tmp, sizeof(tmp) );                  /* ucrtbase (ARM64EC) memcpy */
    check( ((fn_t)code)() == 3, "rewrite with native memcpy" );

    emit( code + 0x100, 0x6666 );
    ok = ((fn_t)(code + 0x100))() == 0x6666;
    th = CreateThread( NULL, 0, writer, NULL, 0, NULL );
    WaitForSingleObject( th, INFINITE );
    CloseHandle( th );
    check( ok && ((fn_t)(code + 0x100))() == 0x7777, "rewrite from another thread" );

    for (i = 0, ok = 1; i < 200; i++)                  /* sljit-style reuse */
    {
        emit( code + 0x200, i );
        if (((fn_t)(code + 0x200))() != i) ok = 0;
    }
    check( ok, "200 rewrites of the same bytes" );

    data = (volatile int *)(code + 0x800);             /* data next to code on one page */
    emit( code + 0x300, 0x55 );
    for (i = 0, ok = 1; i < 100; i++)
    {
        *data = i;
        if (((fn_t)(code + 0x300))() != 0x55 || *data != i) ok = 0;
    }
    check( ok, "code and written data on one page" );

    emit( code + 0x4400, 0x11 );                       /* a commit of committed memory */
    ok = ((fn_t)(code + 0x4400))() == 0x11;
    VirtualAlloc( code + 0x4000, 0x4000, MEM_COMMIT, PAGE_EXECUTE_READWRITE );
    emit( code + 0x4400, 0x12 );
    check( ok && ((fn_t)(code + 0x4400))() == 0x12, "rewrite after a commit of the same pages" );

    emit( code + 0x8400, 0x21 );                       /* V8's pooled code page */
    ok = ((fn_t)(code + 0x8400))() == 0x21;
    VirtualAlloc( code + 0x8000, 0x8000, MEM_RESET, PAGE_NOACCESS );
    VirtualAlloc( code + 0x8000, 0x8000, MEM_COMMIT, PAGE_EXECUTE_READWRITE );
    for (i = 0; i < 0x40; i += 8) emit( code + 0x8400 + i, 0x22 + i );
    check( ok && ((fn_t)(code + 0x8400))() == 0x22, "rewrite after MEM_RESET and a commit" );

    switch (remote_commit())
    {
    case -1: printf( "rewrite from a spinning thread after another process's commit: skipped (no x64_smc.exe helper)\n" ); break;
    default: check( spinner_result == 0x32, "rewrite from a spinning thread after another process's commit" );
    }

    emit( code + 0x14400, 0x41 );                       /* full-range flushes (size word bit 63) */
    ok = ((fn_t)(code + 0x14400))() == 0x41;
    FlushInstructionCache( GetCurrentProcess(), NULL, 0 );
    FlushInstructionCache( GetCurrentProcess(), code, 0 );
    emit( code + 0x14400, 0x42 );
    FlushInstructionCache( GetCurrentProcess(), NULL, 0 );
    ok = ok && ((fn_t)(code + 0x14400))() == 0x42;
    for (i = 0; i < 50; i++)
    {
        emit( code + 0x14400, 0x100 + i );
        FlushInstructionCache( GetCurrentProcess(), code + 0x14000, 0 );
        if (((fn_t)(code + 0x14400))() != 0x100 + i) ok = 0;
    }
    check( ok, "rewrites with full-range instruction-cache flushes" );

    check( protection_race(), "rewrites racing VirtualProtect and commits of the page from another thread" );
    check( kernel_writes(), "recv, pipe and file reads and ReadProcessMemory of new code over hot code" );

    printf( "x64 smc: %s\n", failures ? "FAILED" : "OK" );
    return failures;
}

#else  /* native arm64 build: the other process of the remote commit case only */

int main( int argc, char **argv )
{
    if (argc == 5 && !strcmp( argv[1], "commit" )) return commit_helper( argc, argv );
    printf( "x64 smc: OK (native build: helper only)\n" );
    return 0;
}

#endif
