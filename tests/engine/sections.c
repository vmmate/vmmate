/*
 * Engine probe `sections` (own runtime K5, docs/designs/k5-sections.md, engine patches 0071, 0077).
 * Sections and image mapping served in the process must give exactly what Wine's own paths give:
 * scripts/engine-probes.py runs it with VMMATE_NT_SECTION=0 (Wine), on, and
 * VMMATE_NT_VERIFY=SECTION, and the result lines must be identical (64-bit and WoW64).
 *
 * K5.1: the committed pages of pagefile-backed SEC_RESERVE sections: commits through one view
 * seen by every view of the section (same process, at another offset, in a child process, after
 * a remap), region walks, invalid commits, a large reservation.
 * K5.3b: views registered through the queue are what the server answers about: mapped file names
 * (here and from a child), NtAreMappedFilesTheSame, names gone after an unmap.
 * K5.4b-e (patch 0081): unnamed image sections created in the process are the server's sections:
 * NtQuerySection, NtQueryObject, duplication, views, names, map addresses shared with a child, the
 * file held against writers, handles closed before and after the server has the object; named,
 * inheritable and write-shared ones keep the request.
 *
 * K5.4f (patch 0083): published sections (KnownDlls, \KernelObjects) opened in the process are the server's.
 * The session section (\KernelObjects\__wine_session) grows while processes run: a fresh child
 * creates enough windows and classes to grow it, finds every one of them again, then loads
 * comctl32 through a manifest that selects version 6 and creates version 6 controls (uxtheme:system
 * failed when the process mapped the session from an answer published before it grew).
 *
 *   sections.exe <out-file> [bench-n]   result lines to <out-file>; stdout gets "time <what> <us>"
 *   sections.exe child <name>           (internal: the cross-process case)
 *   sections.exe imgchild <dll> <base>  (internal: a child loads the same DLL file)
 *   sections.exe session <manifest>     (internal: the session case)
 */
#include <windows.h>
#include <winternl.h>
#include <commctrl.h>
#include <shlwapi.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifndef ARRAY_SIZE
#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))
#endif

static FILE *out;

static void line( const char *fmt, ... )
{
    va_list ap;
    va_start( ap, fmt );
    vfprintf( out, fmt, ap );
    va_end( ap );
    fputc( '\n', out );
    fflush( out );
}

static const char *state_name( DWORD s )
{
    switch (s)
    {
    case MEM_COMMIT: return "commit";
    case MEM_RESERVE: return "reserve";
    case MEM_FREE: return "free";
    }
    return "?";
}

/* one VirtualQuery, printed relative to the view */
static void q( const char *what, char *view, SIZE_T off )
{
    MEMORY_BASIC_INFORMATION mbi;
    SIZE_T n = VirtualQuery( view + off, &mbi, sizeof(mbi) );
    if (!n) { line( "%s +%#llx: query failed %lu", what, (unsigned long long)off, GetLastError() ); return; }
    line( "%s +%#llx: base +%#llx alloc %s size %#llx state %s protect %#lx type %#lx", what, (unsigned long long)off,
          (unsigned long long)((char *)mbi.BaseAddress - view), mbi.AllocationBase == view ? "view" : "other",
          (unsigned long long)mbi.RegionSize, state_name( mbi.State ), mbi.Protect, mbi.Type );
}

/* every region of the view: count, committed bytes, and a checksum of the (state, size) list */
static void walk( const char *what, char *view, SIZE_T size )
{
    MEMORY_BASIC_INFORMATION mbi;
    SIZE_T off = 0, committed = 0;
    unsigned int regions = 0, sum = 0;
    while (off < size)
    {
        if (!VirtualQuery( view + off, &mbi, sizeof(mbi) )) { line( "%s: query failed at +%#llx", what, (unsigned long long)off ); return; }
        regions++;
        if (mbi.State == MEM_COMMIT) committed += mbi.RegionSize;
        sum = sum * 31 + (unsigned int)(mbi.RegionSize >> 12) * 7 + (mbi.State == MEM_COMMIT);
        off += mbi.RegionSize;
    }
    line( "%s: %u regions, %#llx committed, sum %08x", what, regions, (unsigned long long)committed, sum );
}

static void commit( const char *what, char *view, SIZE_T off, SIZE_T size, DWORD prot )
{
    void *p = VirtualAlloc( view + off, size, MEM_COMMIT, prot );
    if (!what) return;  /* silent (loops) */
    if (p) line( "%s commit +%#llx %#llx: +%#llx", what, (unsigned long long)off, (unsigned long long)size,
                 (unsigned long long)((char *)p - view) );
    else line( "%s commit +%#llx %#llx: error %lu", what, (unsigned long long)off, (unsigned long long)size, GetLastError() );
}

#define SEC_SIZE (16 << 20)

static void case_views( void )
{
    HANDLE s = CreateFileMappingA( INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE | SEC_RESERVE, 0, SEC_SIZE, NULL );
    char *v1, *v2, *v3, *v4;
    if (!s) { line( "views: create failed %lu", GetLastError() ); return; }
    v1 = MapViewOfFile( s, FILE_MAP_WRITE, 0, 0, 0 );
    v2 = MapViewOfFile( s, FILE_MAP_READ, 0, 0, 0 );
    v3 = MapViewOfFile( s, FILE_MAP_WRITE, 0, 0x10000, 0x100000 );
    line( "views: mapped %d %d %d", v1 != NULL, v2 != NULL, v3 != NULL );
    if (!v1 || !v2 || !v3) return;
    q( "v1 fresh", v1, 0 );
    q( "v3 fresh", v3, 0 );
    commit( "v1", v1, 0x3000, 0x2000, PAGE_READWRITE );
    q( "v1", v1, 0 );
    q( "v1", v1, 0x3000 );
    q( "v1", v1, 0x4000 );
    q( "v1", v1, 0x5000 );
    q( "v2", v2, 0x3000 );
    commit( "v3", v3, 0x2000, 0x1000, PAGE_READWRITE );    /* section page 0x12000 */
    q( "v1 after v3", v1, 0x11000 );
    q( "v1 after v3", v1, 0x12000 );
    q( "v2 after v3", v2, 0x12000 );
    q( "v3", v3, 0x2000 );
    q( "v3 end", v3, 0xff000 );
    /* data is shared, the state too */
    strcpy( v1 + 0x3000, "hello through v1" );
    line( "v2 reads: %s", v2 + 0x3000 );
    /* adjacent and overlapping commits merge */
    commit( "v1", v1, 0x5000, 0x1000, PAGE_READWRITE );
    commit( "v1", v1, 0x1000, 0x3000, PAGE_READWRITE );
    q( "v1 merged", v1, 0x1000 );
    q( "v1 merged", v1, 0 );
    /* interleaved single pages, then the walk */
    for (int i = 0; i < 300; i++)
        commit( i % 50 ? NULL : "v1 single", v1, 0x200000 + (SIZE_T)i * 0x2000, 0x1000, PAGE_READWRITE );
    walk( "v1 walk", v1, SEC_SIZE );
    walk( "v2 walk", v2, SEC_SIZE );
    walk( "v3 walk", v3, 0x100000 );
    /* commits that are not allowed */
    commit( "v3 past end", v3, 0xff000, 0x2000, PAGE_READWRITE );
    commit( "v1 past section", v1, SEC_SIZE - 0x1000, 0x2000, PAGE_READWRITE );
    commit( "v1 exec", v1, 0x8000, 0x1000, PAGE_EXECUTE_READWRITE );
    q( "v1 after refused", v1, 0x8000 );
    /* a fresh view sees the section's state; an unmapped view's bitmap goes with it */
    UnmapViewOfFile( v2 );
    v4 = MapViewOfFile( s, FILE_MAP_READ, 0, 0x200000, 0x10000 );
    q( "v4", v4, 0 );
    q( "v4", v4, 0x1000 );
    walk( "v4 walk", v4, 0x10000 );
    /* the last view and the handle go; a new section starts empty */
    UnmapViewOfFile( v1 ); UnmapViewOfFile( v3 ); UnmapViewOfFile( v4 );
    CloseHandle( s );
    s = CreateFileMappingA( INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE | SEC_RESERVE, 0, SEC_SIZE, NULL );
    v1 = MapViewOfFile( s, FILE_MAP_WRITE, 0, 0, 0 );
    walk( "new section walk", v1, SEC_SIZE );
    UnmapViewOfFile( v1 );
    CloseHandle( s );
}

/* SEC_COMMIT sections and file mappings have no committed bitmap: everything is committed */
static void case_commit_sections( void )
{
    HANDLE s = CreateFileMappingA( INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE, 0, 0x40000, NULL );
    char *v = MapViewOfFile( s, FILE_MAP_WRITE, 0, 0, 0 );
    q( "sec_commit", v, 0 );
    commit( "sec_commit", v, 0x1000, 0x1000, PAGE_READWRITE );
    walk( "sec_commit walk", v, 0x40000 );
    UnmapViewOfFile( v );
    CloseHandle( s );
}

/* a reservation much larger than what is committed (as .NET's executable memory) */
static void case_large( void )
{
    SIZE_T size = sizeof(void *) == 8 ? ((SIZE_T)1 << 33) : ((SIZE_T)256 << 20);
    HANDLE s = CreateFileMappingA( INVALID_HANDLE_VALUE, NULL, PAGE_EXECUTE_READWRITE | SEC_RESERVE,
                                   (DWORD)((unsigned long long)size >> 32), (DWORD)size, NULL );
    char *v;
    if (!s) { line( "large: create failed %lu", GetLastError() ); return; }
    v = MapViewOfFile( s, FILE_MAP_WRITE | FILE_MAP_EXECUTE, 0, 0, 0 );
    if (!v) { line( "large: map failed %lu", GetLastError() ); CloseHandle( s ); return; }
    q( "large fresh", v, 0 );
    commit( "large", v, size - 0x10000, 0x4000, PAGE_EXECUTE_READWRITE );
    commit( "large", v, 0x123000, 0x1000, PAGE_READWRITE );
    q( "large", v, 0 );
    q( "large", v, 0x123000 );
    q( "large", v, 0x124000 );
    q( "large", v, size - 0x10000 );
    walk( "large walk", v, size );
    UnmapViewOfFile( v );
    CloseHandle( s );
}

/* another process maps the same named section, sees our commits and commits more */
static void case_child( const char *self )
{
    static const char name[] = "Local\\vmmate-k5-sections";
    HANDLE s = CreateFileMappingA( INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE | SEC_RESERVE, 0, 0x400000, name );
    char *v = MapViewOfFile( s, FILE_MAP_WRITE, 0, 0, 0 );
    char cmd[MAX_PATH + 64];
    STARTUPINFOA si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    DWORD code = 99;
    commit( "parent", v, 0x10000, 0x3000, PAGE_READWRITE );
    strcpy( v + 0x10000, "from the parent" );
    snprintf( cmd, sizeof(cmd), "\"%s\" child %s", self, name );
    if (!CreateProcessA( NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi ))
    {
        line( "child: create failed %lu", GetLastError() );
        return;
    }
    WaitForSingleObject( pi.hProcess, 60000 );
    GetExitCodeProcess( pi.hProcess, &code );
    CloseHandle( pi.hProcess ); CloseHandle( pi.hThread );
    line( "child exit %lu", code );
    q( "parent after child", v, 0x20000 );
    q( "parent after child", v, 0x21000 );
    line( "parent reads: %s", v + 0x20000 );
    walk( "parent walk", v, 0x400000 );
    UnmapViewOfFile( v );
    CloseHandle( s );
}

/* K5.6b (engine patch 0205): a pagefile-backed section a parent put into its child with DuplicateHandle (the
 * child learns the value from a file); the child maps it, reads the parent's data, writes back, queries it.
 * Exit code: bit 0 map failed, bit 1 data wrong, bit 2 size wrong, bits 8-15 the attributes' top byte. */
static int recv_child( const char *path )
{
    typedef NTSTATUS (WINAPI *pNtQuerySection)( HANDLE, int, void *, SIZE_T, SIZE_T * );
    pNtQuerySection qs = (pNtQuerySection)GetProcAddress( GetModuleHandleA( "ntdll.dll" ), "NtQuerySection" );
    struct { void *base; ULONG attr; LARGE_INTEGER size; } basic;
    unsigned int value = 0;
    int i, r = 0;
    char *v;
    FILE *f = NULL;

    for (i = 0; i < 500 && !f; i++) if (!(f = fopen( path, "r" ))) Sleep( 10 );
    if (!f || fscanf( f, "%x", &value ) != 1) return 0xff;
    fclose( f );
    v = MapViewOfFile( ULongToHandle( value ), FILE_MAP_WRITE, 0, 0, 0 );
    if (!v) return 1;
    if (strcmp( v, "from the parent" )) r |= 2;
    strcpy( v + 0x8000, "from the child" );
    memset( &basic, 0, sizeof(basic) );
    qs( ULongToHandle( value ), 0, &basic, sizeof(basic), NULL );
    if (basic.size.QuadPart != 0x10000) r |= 4;
    UnmapViewOfFile( v );
    return r | (int)((basic.attr >> 24) << 8);
}

static void case_received( const char *self )
{
    char cmd[MAX_PATH + 64], path[MAX_PATH], tmp[MAX_PATH];
    STARTUPINFOA si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    HANDLE s, theirs = 0;
    DWORD code = 99;
    char *v;
    FILE *f;
    int round;

    GetTempPathA( MAX_PATH, path );
    strcat( path, "k5recv.txt" );
    sprintf( tmp, "%s.tmp", path );
    for (round = 0; round < 2; round++)
    {
        DeleteFileA( path );
        s = CreateFileMappingA( INVALID_HANDLE_VALUE, NULL, round ? PAGE_READONLY | SEC_COMMIT : PAGE_READWRITE,
                                0, 0x10000, NULL );
        v = round ? NULL : MapViewOfFile( s, FILE_MAP_WRITE, 0, 0, 0 );
        if (v) strcpy( v, "from the parent" );
        snprintf( cmd, sizeof(cmd), "\"%s\" recv %s", self, path );
        if (!CreateProcessA( NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi ))
        {
            line( "recv %d: create failed %lu", round, GetLastError() );
            return;
        }
        DuplicateHandle( GetCurrentProcess(), s, pi.hProcess, &theirs, 0, FALSE, DUPLICATE_SAME_ACCESS );
        if ((f = fopen( tmp, "w" )))
        {
            fprintf( f, "%x\n", HandleToULong( theirs ));
            fclose( f );
            MoveFileA( tmp, path );
        }
        WaitForSingleObject( pi.hProcess, 60000 );
        GetExitCodeProcess( pi.hProcess, &code );
        CloseHandle( pi.hProcess ); CloseHandle( pi.hThread );
        line( "recv %d: child exit %#lx, parent reads: %s", round, code, v ? v + 0x8000 : "-" );
        if (v) UnmapViewOfFile( v );
        CloseHandle( s );
    }
    DeleteFileA( path );
}

typedef NTSTATUS (WINAPI *pNtAreMappedFilesTheSame)( PVOID, PVOID );
typedef NTSTATUS (WINAPI *pNtQueryVirtualMemory)( HANDLE, PVOID, int, PVOID, SIZE_T, SIZE_T * );
typedef NTSTATUS (WINAPI *pNtMapViewOfSection)( HANDLE, HANDLE, PVOID *, ULONG_PTR, SIZE_T, LARGE_INTEGER *,
                                               SIZE_T *, ULONG, ULONG, ULONG );
typedef NTSTATUS (WINAPI *pNtUnmapViewOfSection)( HANDLE, PVOID );
typedef NTSTATUS (WINAPI *pNtCreateSection)( HANDLE *, ACCESS_MASK, void *, LARGE_INTEGER *, ULONG, ULONG, HANDLE );

static void *nt( const char *name )
{
    return (void *)GetProcAddress( GetModuleHandleA( "ntdll" ), name );
}

/* the last path component of what the server says is mapped at addr in process */
static void mapped_name( const char *what, HANDLE process, void *addr )
{
    pNtQueryVirtualMemory qvm = nt( "NtQueryVirtualMemory" );
    char buf[1024];
    UNICODE_STRING *name = (UNICODE_STRING *)buf;
    NTSTATUS status = qvm( process, addr, 2 /* MemoryMappedFilenameInformation */, buf, sizeof(buf), NULL );
    const WCHAR *p;
    if (status) { line( "%s: name status %#lx", what, (unsigned long)status ); return; }
    p = name->Buffer + name->Length / sizeof(WCHAR);
    while (p > name->Buffer && p[-1] != '\\') p--;
    line( "%s: name %.*ls", what, (int)(name->Length / sizeof(WCHAR) - (p - name->Buffer)), p );
}

/* views the server is asked about: names (here and from a child), same-file checks, after unmap */
static void case_view_queries( const char *self )
{
    pNtAreMappedFilesTheSame same = nt( "NtAreMappedFilesTheSame" );
    pNtMapViewOfSection map = nt( "NtMapViewOfSection" );
    pNtUnmapViewOfSection unmap = nt( "NtUnmapViewOfSection" );
    pNtCreateSection create = nt( "NtCreateSection" );
    char path[MAX_PATH], cmd[MAX_PATH * 2];
    HANDLE f, s, ef, img = 0;
    char *v1, *v2;
    void *i1 = NULL;
    SIZE_T size = 0;
    DWORD n, code = 99;
    NTSTATUS st;
    STARTUPINFOA si = { sizeof(si) };
    PROCESS_INFORMATION pi;

    GetTempPathA( MAX_PATH, path );
    strcat( path, "k5-view-file.bin" );
    f = CreateFileA( path, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                     NULL, CREATE_ALWAYS, 0, NULL );
    WriteFile( f, path, MAX_PATH, &n, NULL );
    SetFilePointer( f, 0x20000, NULL, FILE_BEGIN );
    SetEndOfFile( f );
    s = CreateFileMappingA( f, NULL, PAGE_READWRITE, 0, 0, NULL );
    v1 = MapViewOfFile( s, FILE_MAP_READ, 0, 0, 0 );
    v2 = MapViewOfFile( s, FILE_MAP_WRITE, 0, 0x10000, 0x8000 );
    line( "file views: %d %d", v1 != NULL, v2 != NULL );
    mapped_name( "file view 1", GetCurrentProcess(), v1 );
    mapped_name( "file view 2", GetCurrentProcess(), v2 + 0x1000 );
    line( "same file views: %#lx", (unsigned long)same( v1, v2 ) );
    line( "same as exe: %#lx", (unsigned long)same( v1, GetModuleHandleA( NULL ) ) );
    CloseHandle( s );  /* the views keep the section */
    mapped_name( "file view after close", GetCurrentProcess(), v1 );

    /* an image section of our own exe */
    ef = CreateFileA( self, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_DELETE, NULL, OPEN_EXISTING, 0, NULL );
    st = create( &img, SECTION_MAP_READ | SECTION_QUERY, NULL, NULL, PAGE_READONLY, SEC_IMAGE, ef );
    line( "image section: %#lx", (unsigned long)st );
    CloseHandle( ef );
    st = map( img, GetCurrentProcess(), &i1, 0, 0, NULL, &size, 1, 0, PAGE_READONLY );
    line( "image view: %s", NT_SUCCESS( st ) ? "mapped" : "failed" );
    mapped_name( "image view", GetCurrentProcess(), i1 );
    line( "image same as exe: %#lx", (unsigned long)same( i1, GetModuleHandleA( NULL ) ) );
    CloseHandle( img );

    /* a child asks about our views through our process handle */
    snprintf( cmd, sizeof(cmd), "\"%s\" query %lu %p %p %p", self, GetCurrentProcessId(), v1, v2, i1 );
    if (CreateProcessA( NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi ))
    {
        WaitForSingleObject( pi.hProcess, 60000 );
        GetExitCodeProcess( pi.hProcess, &code );
        CloseHandle( pi.hProcess ); CloseHandle( pi.hThread );
    }
    line( "query child exit %lu", code );

    /* unmapped: the server forgets them */
    line( "unmap image: %#lx", (unsigned long)unmap( GetCurrentProcess(), i1 ) );
    UnmapViewOfFile( v2 );
    mapped_name( "image after unmap", GetCurrentProcess(), i1 );
    mapped_name( "file view 2 after unmap", GetCurrentProcess(), v2 + 0x1000 );
    mapped_name( "file view 1 still", GetCurrentProcess(), v1 );
    UnmapViewOfFile( v1 );
    mapped_name( "file view 1 after unmap", GetCurrentProcess(), v1 );
    CloseHandle( f );
    DeleteFileA( path );
}

/* SECTION_IMAGE_INFORMATION (not in every SDK's winternl.h) */
typedef struct
{
    void *TransferAddress;
    ULONG ZeroBits;
    SIZE_T MaximumStackSize;
    SIZE_T CommittedStackSize;
    ULONG SubSystemType;
    USHORT SubSystemMinorVersion;
    USHORT SubSystemMajorVersion;
    USHORT MajorOperatingSystemVersion;
    USHORT MinorOperatingSystemVersion;
    USHORT ImageCharacteristics;
    USHORT DllCharacteristics;
    USHORT Machine;
    BOOLEAN ImageContainsCode;
    UCHAR ImageFlags;
    ULONG LoaderFlags;
    ULONG ImageFileSize;
    ULONG CheckSum;
} K5_IMAGE_INFO;

typedef NTSTATUS (WINAPI *pNtQuerySection)( HANDLE, int, void *, SIZE_T, SIZE_T * );
typedef NTSTATUS (WINAPI *pNtQueryObject)( HANDLE, int, void *, ULONG, ULONG * );

/* what NtQuerySection and NtQueryObject say about a section, printed without addresses */
static void section_facts( const char *what, HANDLE s )
{
    pNtQuerySection qs = nt( "NtQuerySection" );
    pNtQueryObject qo = nt( "NtQueryObject" );
    struct { void *base; ULONG attr; LARGE_INTEGER size; } basic;
    K5_IMAGE_INFO img;
    char buf[512];
    PUBLIC_OBJECT_BASIC_INFORMATION ob;
    UNICODE_STRING *tn = (UNICODE_STRING *)buf;
    NTSTATUS st;

    memset( &basic, 0xcc, sizeof(basic) );
    st = qs( s, 0 /* SectionBasicInformation */, &basic, sizeof(basic), NULL );
    line( "%s: basic %#lx attr %#lx size %#llx", what, (unsigned long)st, basic.attr,
          (unsigned long long)basic.size.QuadPart );
    memset( &img, 0, sizeof(img) );
    st = qs( s, 1 /* SectionImageInformation */, &img, sizeof(img), NULL );
    line( "%s: image %#lx entry low %#llx zero %lu stack %#llx/%#llx subsys %lu %u.%u charact %#x dllcharact %#x "
          "machine %#x code %u flags %#x loader %#lx size %#lx checksum %#lx", what, (unsigned long)st,
          (unsigned long long)(ULONG_PTR)img.TransferAddress & 0xffff, img.ZeroBits,
          (unsigned long long)img.MaximumStackSize, (unsigned long long)img.CommittedStackSize,
          img.SubSystemType, img.SubSystemMajorVersion, img.SubSystemMinorVersion, img.ImageCharacteristics,
          img.DllCharacteristics, img.Machine, img.ImageContainsCode, img.ImageFlags, img.LoaderFlags,
          img.ImageFileSize, img.CheckSum );
    st = qo( s, 0 /* ObjectBasicInformation */, &ob, sizeof(ob), NULL );
    line( "%s: object %#lx access %#lx handles %lu attr %#lx", what, (unsigned long)st, ob.GrantedAccess,
          ob.HandleCount, ob.Attributes );
    st = qo( s, 2 /* ObjectTypeInformation */, buf, sizeof(buf), NULL );
    line( "%s: type %#lx %.*ls", what, (unsigned long)st, st ? 0 : (int)(tn->Length / sizeof(WCHAR)), tn->Buffer );
}

/* opens `path` as the loader does (or with another share mode) and creates an image section */
static NTSTATUS image_section( HANDLE *s, const char *path, DWORD share, OBJECT_ATTRIBUTES *attr, HANDLE *file )
{
    pNtCreateSection create = nt( "NtCreateSection" );
    HANDLE f = CreateFileA( path, GENERIC_READ, share, NULL, OPEN_EXISTING, 0, NULL );
    NTSTATUS st;
    *s = 0;
    if (f == INVALID_HANDLE_VALUE) return 0xdead;
    st = create( s, STANDARD_RIGHTS_REQUIRED | SECTION_QUERY | SECTION_MAP_READ | SECTION_MAP_EXECUTE, attr,
                 NULL, PAGE_EXECUTE_READ, SEC_IMAGE, f );
    if (file) *file = f;
    else CloseHandle( f );
    return st;
}

/* image sections of a file nothing else maps (a fresh copy of a DLL), as the loader makes them */
static void case_image_sections( const char *self )
{
    pNtMapViewOfSection map = nt( "NtMapViewOfSection" );
    pNtUnmapViewOfSection unmap = nt( "NtUnmapViewOfSection" );
    pNtAreMappedFilesTheSame same = nt( "NtAreMappedFilesTheSame" );
    pNtQuerySection qs = nt( "NtQuerySection" );
    char sys[MAX_PATH], src[MAX_PATH], path[MAX_PATH], path2[MAX_PATH], cmd[MAX_PATH * 2];
    HANDLE s1, s2, dup, f, sn, sh, sw;
    K5_IMAGE_INFO i1, i2;
    void *v1 = NULL, *v2 = NULL, *v3 = NULL;
    SIZE_T size;
    NTSTATUS st;
    DWORD code = 99;
    UNICODE_STRING name;
    OBJECT_ATTRIBUTES attr;
    STARTUPINFOA si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    HMODULE m;
    int i;

    GetSystemDirectoryA( sys, MAX_PATH );
    snprintf( src, sizeof(src), "%s\\version.dll", sys );
    GetTempPathA( MAX_PATH, path );
    strcpy( path2, path );
    strcat( path, "k5-img-a.dll" );
    strcat( path2, "k5-img-b.dll" );
    line( "copy: %d %d", CopyFileA( src, path, FALSE ), CopyFileA( src, path2, FALSE ) );

    st = image_section( &s1, path, FILE_SHARE_READ | FILE_SHARE_DELETE, NULL, &f );
    line( "loader section: %#lx", (unsigned long)st );
    section_facts( "s1", s1 );
    /* the file is held against writers while the section exists, even with the open closed */
    CloseHandle( f );
    f = CreateFileA( path, GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL,
                     OPEN_EXISTING, 0, NULL );
    line( "open for write while a section exists: %s %lu", f == INVALID_HANDLE_VALUE ? "refused" : "opened",
          f == INVALID_HANDLE_VALUE ? GetLastError() : 0 );
    if (f != INVALID_HANDLE_VALUE) CloseHandle( f );
    /* duplicated in process: the same object */
    line( "duplicate: %d", DuplicateHandle( GetCurrentProcess(), s1, GetCurrentProcess(), &dup, 0, FALSE,
                                            DUPLICATE_SAME_ACCESS ) );
    section_facts( "dup", dup );
    /* views of it: where and what the server says about them */
    size = 0;
    st = map( s1, GetCurrentProcess(), &v1, 0, 0, NULL, &size, 1, 0, PAGE_READONLY );
    line( "view 1: %#lx size %#llx", (unsigned long)st, (unsigned long long)size );
    mapped_name( "view 1", GetCurrentProcess(), v1 );
    size = 0;
    st = map( dup, GetCurrentProcess(), &v2, 0, 0, NULL, &size, 1, 0, PAGE_READONLY );
    line( "view 2 (dup): %#lx, %s", (unsigned long)st, v2 == v1 ? "same base" : "another base" );
    line( "views same file: %#lx", (unsigned long)same( v1, v2 ) );
    CloseHandle( dup );
    /* a second section of the same file: the same facts, the same map address */
    st = image_section( &s2, path, FILE_SHARE_READ | FILE_SHARE_DELETE, NULL, NULL );
    line( "second section: %#lx", (unsigned long)st );
    memset( &i1, 0, sizeof(i1) );
    memset( &i2, 0, sizeof(i2) );
    qs( s1, 1, &i1, sizeof(i1), NULL );
    qs( s2, 1, &i2, sizeof(i2), NULL );
    line( "second section facts equal: %d", !memcmp( &i1, &i2, sizeof(i1) ) );
    unmap( GetCurrentProcess(), v2 );
    CloseHandle( s1 );  /* the first view keeps the section */
    size = 0;
    st = map( s2, GetCurrentProcess(), &v3, 0, 0, NULL, &size, 1, 0, PAGE_READONLY );
    line( "view 3 (second section): %#lx", (unsigned long)st );
    mapped_name( "view 3", GetCurrentProcess(), v3 );
    /* a child loads the same file: at our first view's address (one map address per file) */
    snprintf( cmd, sizeof(cmd), "\"%s\" imgchild %s %p", self, path, v1 );
    if (CreateProcessA( NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi ))
    {
        WaitForSingleObject( pi.hProcess, 60000 );
        GetExitCodeProcess( pi.hProcess, &code );
        CloseHandle( pi.hProcess );
        CloseHandle( pi.hThread );
    }
    line( "image child exit %lu", code );
    unmap( GetCurrentProcess(), v3 );
    CloseHandle( s2 );
    unmap( GetCurrentProcess(), v1 );
    mapped_name( "view 1 after unmap", GetCurrentProcess(), v1 );
    /* nothing maps it any more: writable again */
    f = CreateFileA( path, GENERIC_WRITE, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL );
    line( "open for write after: %s", f == INVALID_HANDLE_VALUE ? "refused" : "opened" );
    if (f != INVALID_HANDLE_VALUE) CloseHandle( f );

    /* created and closed at once, many times (closes queued before the server has the object) */
    for (i = 0; i < 40; i++)
    {
        HANDLE s, f2;
        st = image_section( &s, path2, FILE_SHARE_READ | FILE_SHARE_DELETE, NULL, &f2 );
        if (st)
        {
            line( "loop %d: %#lx", i, (unsigned long)st );
            break;
        }
        CloseHandle( s );
        CloseHandle( f2 );
    }
    line( "create/close loop done" );
    f = CreateFileA( path2, GENERIC_WRITE, 0, NULL, OPEN_EXISTING, 0, NULL );
    line( "open for write after the loop: %s", f == INVALID_HANDLE_VALUE ? "refused" : "opened" );
    if (f != INVALID_HANDLE_VALUE) CloseHandle( f );

    /* what keeps the request: a name, inheritance, a file shared for writing */
    RtlInitUnicodeString( &name, L"\\BaseNamedObjects\\vmmate-k5-image" );
    InitializeObjectAttributes( &attr, &name, 0, NULL, NULL );
    st = image_section( &sn, path2, FILE_SHARE_READ | FILE_SHARE_DELETE, &attr, NULL );
    line( "named section: %#lx", (unsigned long)st );
    section_facts( "named", sn );
    InitializeObjectAttributes( &attr, NULL, OBJ_INHERIT, NULL, NULL );
    st = image_section( &sh, path2, FILE_SHARE_READ | FILE_SHARE_DELETE, &attr, NULL );
    line( "inheritable section: %#lx", (unsigned long)st );
    section_facts( "inheritable", sh );
    st = image_section( &sw, path2, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL, NULL );
    line( "write-shared section: %#lx", (unsigned long)st );
    section_facts( "write-shared", sw );
    CloseHandle( sn );
    CloseHandle( sh );
    CloseHandle( sw );

    /* the loader's own way */
    m = LoadLibraryA( path );
    line( "LoadLibrary: %s", m ? "loaded" : "failed" );
    if (m)
    {
        char got[MAX_PATH];
        const char *p;
        GetModuleFileNameA( m, got, MAX_PATH );
        p = strrchr( got, '\\' );
        line( "module name: %s", p ? p + 1 : got );
        mapped_name( "module", GetCurrentProcess(), m );
        FreeLibrary( m );
    }
    line( "delete: %d %d", DeleteFileA( path ), DeleteFileA( path2 ) );
}

/* the child of case_image_sections: loads the same DLL file; 0 when it lands where the parent's
 * first view is (one map address per file) */
static int image_child( const char *path, void *parent )
{
    HMODULE m = LoadLibraryA( path );
    if (!m) return 2;
    return m == parent ? 0 : 4;
}

/* K5.6a (engine patch 0205): unnamed read-only data sections of files made in the process
 * (crates/vmmate-nt/src/section/data.rs) are the server's: their answers, views, and Windows' rule that
 * a mapped file cannot be truncated or deleted, tried right after the creation (before any other
 * request), with the section and a view, with a view only, and after both are gone. */
static void truncations( const char *what, const char *path )
{
    HANDLE w = CreateFileA( path, GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL,
                            OPEN_EXISTING, 0, NULL );
    HANDLE t;
    BOOL ok;
    DWORD err = 0;

    if (w == INVALID_HANDLE_VALUE)
    {
        line( "%s: writer open failed %lu", what, GetLastError() );
        return;
    }
    SetFilePointer( w, 100, NULL, FILE_BEGIN );
    ok = SetEndOfFile( w );
    if (!ok) err = GetLastError();
    line( "%s: shrink %d %lu size %lu", what, ok, err, GetFileSize( w, NULL ) );
    CloseHandle( w );
    t = CreateFileA( path, GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL,
                     TRUNCATE_EXISTING, 0, NULL );
    line( "%s: truncating open %d %lu", what, t != INVALID_HANDLE_VALUE,
          t == INVALID_HANDLE_VALUE ? GetLastError() : 0 );
    if (t != INVALID_HANDLE_VALUE) CloseHandle( t );
    ok = DeleteFileA( path );
    line( "%s: delete %d %lu", what, ok, ok ? 0 : GetLastError() );
}

static void data_file( const char *path, DWORD size )
{
    HANDLE f = CreateFileA( path, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL );
    static unsigned char buf[4096];
    DWORD i, done;
    for (i = 0; i < size; i += sizeof(buf))
    {
        DWORD k, n = min( (DWORD)sizeof(buf), size - i );
        for (k = 0; k < n; k++) buf[k] = (unsigned char)((i + k) * 7);
        WriteFile( f, buf, n, &done, NULL );
    }
    CloseHandle( f );
}

static void case_data_sections( void )
{
    char path[MAX_PATH], path0[MAX_PATH], what[64];
    MEMORY_BASIC_INFORMATION mbi;
    HANDLE f, s, s2, w;
    unsigned char *v;
    DWORD i, bad;
    int round;

    GetTempPathA( MAX_PATH, path );
    strcpy( path0, path );
    strcat( path, "k5data.bin" );
    strcat( path0, "k5data0.bin" );

    for (round = 0; round < 3; round++)
    {
        data_file( path, 70000 + round );
        /* Firefox's font files: read, shared for reading and writing; the file handle closed at once */
        f = CreateFileA( path, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, OPEN_EXISTING, 0, NULL );
        s = CreateFileMappingA( f, NULL, PAGE_READONLY, 0, 0, NULL );
        line( "data %d: create %d %lu", round, s != NULL, s ? 0 : GetLastError() );
        CloseHandle( f );
        if (!s) continue;
        sprintf( what, "data %d section", round );
        if (round == 0) truncations( what, path );  /* the first request after the creation */
        section_facts( what, s );
        v = MapViewOfFile( s, FILE_MAP_READ, 0, 0, 0 );
        bad = 0;
        if (v) for (i = 0; i < 70000 + (DWORD)round; i++) bad += v[i] != (unsigned char)(i * 7);
        memset( &mbi, 0, sizeof(mbi) );
        if (v) VirtualQuery( v, &mbi, sizeof(mbi) );
        line( "data %d: view %d bad %lu region %#lx type %#lx protect %#lx", round, v != NULL, bad,
              (unsigned long)mbi.RegionSize, mbi.Type, mbi.Protect );
        if (round == 1) truncations( what, path );  /* section and view */
        CloseHandle( s );
        if (round >= 1)
        {
            sprintf( what, "data %d view", round );
            truncations( what, path );  /* the view alone keeps the mapping */
        }
        if (v) UnmapViewOfFile( v );
        sprintf( what, "data %d gone", round );
        truncations( what, path );
    }

    /* a writer of the file, a writable, named or sized section, an empty file: the request path */
    data_file( path, 5000 );
    w = CreateFileA( path, GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, OPEN_EXISTING, 0, NULL );
    f = CreateFileA( path, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, OPEN_EXISTING, 0, NULL );
    s = CreateFileMappingA( f, NULL, PAGE_READONLY, 0, 0, NULL );
    line( "data writer: create %d", s != NULL );
    if (s) section_facts( "data writer", s );
    s2 = CreateFileMappingA( f, NULL, PAGE_READWRITE, 0, 0, NULL );
    line( "data rw on a read handle: %d %lu", s2 != NULL, s2 ? 0 : GetLastError() );
    if (s2) CloseHandle( s2 );
    s2 = CreateFileMappingA( f, NULL, PAGE_READONLY, 0, 0, "k5data-named" );
    line( "data named: %d %lu", s2 != NULL, s2 ? 0 : GetLastError() );
    if (s2) section_facts( "data named", s2 );
    if (s2) CloseHandle( s2 );
    s2 = CreateFileMappingA( f, NULL, PAGE_READONLY, 0, 4000, NULL );
    line( "data sized: %d %lu", s2 != NULL, s2 ? 0 : GetLastError() );
    if (s2) section_facts( "data sized", s2 );
    if (s2) CloseHandle( s2 );
    if (s) CloseHandle( s );
    CloseHandle( f );
    CloseHandle( w );
    DeleteFileA( path );
    data_file( path0, 0 );
    f = CreateFileA( path0, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL );
    s = CreateFileMappingA( f, NULL, PAGE_READONLY, 0, 0, NULL );
    line( "data empty: %d %lu", s != NULL, s ? 0 : GetLastError() );
    if (s) CloseHandle( s );
    CloseHandle( f );
    DeleteFileA( path0 );
}

/* K5.6 review F1: a child overwrites the file (CREATE_ALWAYS with read and write access: K4.3's local
 * truncating open) and writes it back, over and over, while the parent makes data sections of it, maps
 * them and reads every byte. Windows refuses an overwrite of a mapped file (ERROR_USER_MAPPED_FILE): a
 * view must never lose its pages (a fault) or read other bytes. Exit code: overwrites done (capped). */
#define RACE_SIZE 70000
static int race_child( const char *path )
{
    HANDLE stop = OpenEventA( SYNCHRONIZE, FALSE, "k5race-stop" );
    static unsigned char buf[RACE_SIZE];
    DWORD i, done, n = 0;

    for (i = 0; i < RACE_SIZE; i++) buf[i] = (unsigned char)(i * 7);
    if (!stop) return 0xfff;
    while (WaitForSingleObject( stop, 0 ) == WAIT_TIMEOUT)
    {
        HANDLE h = CreateFileA( path, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL,
                                CREATE_ALWAYS, 0, NULL );
        if (h == INVALID_HANDLE_VALUE) continue;
        WriteFile( h, buf, RACE_SIZE, &done, NULL );
        CloseHandle( h );
        n++;
    }
    return n > 0xffe ? 0xffe : n;
}

static void case_data_race( const char *self )
{
    typedef NTSTATUS (WINAPI *pNtQuerySection)( HANDLE, int, void *, SIZE_T, SIZE_T * );
    pNtQuerySection qs = nt( "NtQuerySection" );
    struct { void *base; ULONG attr; LARGE_INTEGER size; } basic;
    STARTUPINFOA si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    char path[MAX_PATH], cmd[2 * MAX_PATH + 32];
    HANDLE stop = CreateEventA( NULL, TRUE, FALSE, "k5race-stop" );
    DWORD code = 0, made = 0, faults = 0, bad = 0, i, k;
    DWORD start = GetTickCount();

    GetTempPathA( MAX_PATH, path );
    strcat( path, "k5race.bin" );
    data_file( path, RACE_SIZE );
    snprintf( cmd, sizeof(cmd), "\"%s\" race %s", self, path );
    if (!CreateProcessA( NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi ))
    {
        line( "data race: create failed %lu", GetLastError() );
        return;
    }
    for (i = 0; i < 1500 && GetTickCount() - start < 8000; i++)
    {
        HANDLE f = CreateFileA( path, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, OPEN_EXISTING, 0, NULL );
        HANDLE s = f == INVALID_HANDLE_VALUE ? NULL : CreateFileMappingA( f, NULL, PAGE_READONLY, 0, 0, NULL );
        unsigned char *v;
        if (f != INVALID_HANDLE_VALUE) CloseHandle( f );
        if (!s) continue;
        memset( &basic, 0, sizeof(basic) );
        qs( s, 0, &basic, sizeof(basic), NULL );
        v = MapViewOfFile( s, FILE_MAP_READ, 0, 0, 0 );
        if (v)
        {
            DWORD size = (DWORD)basic.size.QuadPart;
            made++;
            /* the file may be shorter than RACE_SIZE (a write back under way): the bytes it had */
            if (IsBadReadPtr( v, size )) faults++;
            else for (k = 0; k < size; k++) if (v[k] != (unsigned char)(k * 7)) { bad++; break; }
            UnmapViewOfFile( v );
        }
        CloseHandle( s );
    }
    SetEvent( stop );
    WaitForSingleObject( pi.hProcess, 60000 );
    GetExitCodeProcess( pi.hProcess, &code );
    CloseHandle( pi.hProcess ); CloseHandle( pi.hThread );
    CloseHandle( stop );
    fprintf( stderr, "data race: %lu views, %lu overwrites\n", made, code );
    line( "data race: faults %lu, bytes wrong %lu, views made %d, child %s", faults, bad, made > 0,
          code == 0xfff ? "without event" : "ok" );
    DeleteFileA( path );
}

typedef NTSTATUS (WINAPI *pNtOpenSection)( HANDLE *, ACCESS_MASK, OBJECT_ATTRIBUTES * );
typedef NTSTATUS (WINAPI *pNtOpenDirectoryObject)( HANDLE *, ACCESS_MASK, OBJECT_ATTRIBUTES * );

/* K5.4f: published sections opened in the process: KnownDlls by name relative to the directory, the
 * server's \KernelObjects sections by full name */
static void case_kobj( void )
{
    pNtOpenSection open = nt( "NtOpenSection" );
    pNtOpenDirectoryObject opendir = nt( "NtOpenDirectoryObject" );
    pNtMapViewOfSection map = nt( "NtMapViewOfSection" );
    pNtUnmapViewOfSection unmap = nt( "NtUnmapViewOfSection" );
    UNICODE_STRING name;
    OBJECT_ATTRIBUTES attr;
    HANDLE dir = 0, s, s2;
    NTSTATUS st;
    void *v;
    SIZE_T size;
    int i;
    static const WCHAR *dlls[] = { L"kernel32.dll", L"KERNEL32.DLL", L"user32.dll", L"no-such.dll" };

    RtlInitUnicodeString( &name, sizeof(void *) == 8 ? L"\\KnownDlls" : L"\\KnownDlls32" );
    InitializeObjectAttributes( &attr, &name, 0, NULL, NULL );
    st = opendir( &dir, 0x0003 /* DIRECTORY_QUERY | DIRECTORY_TRAVERSE */, &attr );
    line( "knowndlls directory: %#lx", (unsigned long)st );
    for (i = 0; i < 4; i++)
    {
        RtlInitUnicodeString( &name, dlls[i] );
        InitializeObjectAttributes( &attr, &name, OBJ_CASE_INSENSITIVE, dir, NULL );
        st = open( &s, MAXIMUM_ALLOWED, &attr );
        line( "known %ls: %#lx", dlls[i], (unsigned long)st );
        if (st) continue;
        section_facts( "known", s );
        v = NULL;
        size = 0;
        st = map( s, GetCurrentProcess(), &v, 0, 0, NULL, &size, 1, 0, PAGE_READONLY );
        line( "known view: %s", NT_SUCCESS( st ) ? "mapped" : "failed" );
        if (NT_SUCCESS( st ))
        {
            mapped_name( "known view", GetCurrentProcess(), v );
            unmap( GetCurrentProcess(), v );
        }
        CloseHandle( s );
    }
    /* case-sensitive with another case: not found */
    RtlInitUnicodeString( &name, L"KERNEL32.DLL" );
    InitializeObjectAttributes( &attr, &name, 0, dir, NULL );
    line( "known case-sensitive: %#lx", (unsigned long)open( &s, MAXIMUM_ALLOWED, &attr ) );
    /* an explicit access, twice (the second open is the published one) */
    RtlInitUnicodeString( &name, L"kernel32.dll" );
    InitializeObjectAttributes( &attr, &name, OBJ_CASE_INSENSITIVE, dir, NULL );
    st = open( &s, SECTION_QUERY | SECTION_MAP_READ, &attr );
    st |= open( &s2, SECTION_QUERY | SECTION_MAP_READ, &attr );
    line( "known explicit access: %#lx", (unsigned long)st );
    if (!st)
    {
        section_facts( "known explicit", s2 );
        CloseHandle( s );
        CloseHandle( s2 );
    }
    CloseHandle( dir );
    for (i = 0; i < 2; i++)
    {
        RtlInitUnicodeString( &name, L"\\KernelObjects\\__wine_user_shared_data" );
        InitializeObjectAttributes( &attr, &name, 0, NULL, NULL );
        st = open( &s, SECTION_MAP_READ | SECTION_QUERY, &attr );
        line( "user shared data %d: %#lx", i, (unsigned long)st );
        if (st) continue;
        v = NULL;
        size = 0;
        st = map( s, GetCurrentProcess(), &v, 0, 0, NULL, &size, 1, 0, PAGE_READONLY );
        line( "user shared data view: %#lx, NtMajorVersion %lu", (unsigned long)st,
              NT_SUCCESS( st ) ? ((ULONG *)v)[0x26c / 4] : 0 );
        if (NT_SUCCESS( st )) unmap( GetCurrentProcess(), v );
        CloseHandle( s );
    }
}

/* the child of case_view_queries: the parent's views by name, through its process handle */
static int query_child( DWORD pid, void *v1, void *v2, void *i1 )
{
    HANDLE p = OpenProcess( PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, FALSE, pid );
    pNtQueryVirtualMemory qvm = nt( "NtQueryVirtualMemory" );
    char buf[1024];
    int bad = 0;
    if (!p) return 2;
    if (qvm( p, v1, 2, buf, sizeof(buf), NULL )) bad |= 4;
    if (qvm( p, (char *)v2 + 0x1000, 2, buf, sizeof(buf), NULL )) bad |= 8;
    if (qvm( p, i1, 2, buf, sizeof(buf), NULL )) bad |= 16;
    CloseHandle( p );
    return bad;
}

static int child( const char *name )
{
    HANDLE s = OpenFileMappingA( FILE_MAP_WRITE, FALSE, name );
    char *v = s ? MapViewOfFile( s, FILE_MAP_WRITE, 0, 0, 0 ) : NULL;
    MEMORY_BASIC_INFORMATION mbi;
    int bad = 0;
    if (!v) return 2;
    /* the parent's commit, seen here */
    if (!VirtualQuery( v + 0x10000, &mbi, sizeof(mbi) ) || mbi.State != MEM_COMMIT || mbi.RegionSize != 0x3000) bad |= 4;
    if (!VirtualQuery( v, &mbi, sizeof(mbi) ) || mbi.State != MEM_RESERVE || mbi.RegionSize != 0x10000) bad |= 8;
    if (strcmp( v + 0x10000, "from the parent" )) bad |= 16;
    if (!VirtualAlloc( v + 0x20000, 0x1000, MEM_COMMIT, PAGE_READWRITE )) bad |= 32;
    strcpy( v + 0x20000, "from the child" );
    UnmapViewOfFile( v );
    CloseHandle( s );
    return bad;
}

static double now_us( void )
{
    LARGE_INTEGER c, f;
    QueryPerformanceCounter( &c );
    QueryPerformanceFrequency( &f );
    return (double)c.QuadPart * 1e6 / (double)f.QuadPart;
}

static void bench( int n )
{
    HANDLE s = CreateFileMappingA( INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE | SEC_RESERVE, 0, 64 << 20, NULL );
    char *v = MapViewOfFile( s, FILE_MAP_WRITE, 0, 0, 0 );
    MEMORY_BASIC_INFORMATION mbi;
    double t0, t1, t2;
    if (n > 8000) n = 8000;
    t0 = now_us();
    for (int i = 0; i < n; i++) VirtualAlloc( v + (SIZE_T)i * 0x2000, 0x1000, MEM_COMMIT, PAGE_READWRITE );
    t1 = now_us();
    for (int i = 0; i < n; i++) VirtualQuery( v + (SIZE_T)i * 0x2000 + 0x1000, &mbi, sizeof(mbi) );
    t2 = now_us();
    printf( "time commit %.2f\n", (t1 - t0) / n );
    printf( "time query %.2f\n", (t2 - t1) / n );
    UnmapViewOfFile( v );
    CloseHandle( s );

    /* K5.4e: an image section of an open DLL file, created and closed; then created, mapped,
     * unmapped and closed (the loader's steps after its open) */
    {
        pNtCreateSection create = nt( "NtCreateSection" );
        pNtMapViewOfSection map = nt( "NtMapViewOfSection" );
        pNtUnmapViewOfSection unmap = nt( "NtUnmapViewOfSection" );
        char sys[MAX_PATH], src[MAX_PATH], path[MAX_PATH];
        HANDLE f, img;
        int m = n / 10, i;
        GetSystemDirectoryA( sys, MAX_PATH );
        snprintf( src, sizeof(src), "%s\\version.dll", sys );
        GetTempPathA( MAX_PATH, path );
        strcat( path, "k5-img-bench.dll" );
        CopyFileA( src, path, FALSE );
        f = CreateFileA( path, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_DELETE, NULL, OPEN_EXISTING, 0, NULL );
        t0 = now_us();
        for (i = 0; i < m; i++)
        {
            create( &img, STANDARD_RIGHTS_REQUIRED | SECTION_QUERY | SECTION_MAP_READ | SECTION_MAP_EXECUTE, NULL,
                    NULL, PAGE_EXECUTE_READ, SEC_IMAGE, f );
            CloseHandle( img );
        }
        t1 = now_us();
        for (i = 0; i < m; i++)
        {
            void *base = NULL;
            SIZE_T size = 0;
            create( &img, STANDARD_RIGHTS_REQUIRED | SECTION_QUERY | SECTION_MAP_READ | SECTION_MAP_EXECUTE, NULL,
                    NULL, PAGE_EXECUTE_READ, SEC_IMAGE, f );
            map( img, GetCurrentProcess(), &base, 0, 0, NULL, &size, 1, 0, PAGE_READONLY );
            unmap( GetCurrentProcess(), base );
            CloseHandle( img );
        }
        t2 = now_us();
        CloseHandle( f );
        DeleteFileA( path );
        printf( "time image_create %.2f\n", (t1 - t0) / m );
        printf( "time image_map %.2f\n", (t2 - t1) / m );
    }
}

/* the child of case_session: windows and classes beyond the session section's first size, then
 * comctl32 through a manifest that selects version 6. Exit code: bit 0 every window and class found
 * again, bits 4-7 comctl32's major version, bit 8 a SysLink control, bit 9 a SysTreeView32 control. */
static int session_child( const char *manifest )
{
    typedef HRESULT (WINAPI *pDllGetVersion)( DLLVERSIONINFO * );
    typedef BOOL (WINAPI *pInitCommonControlsEx)( const INITCOMMONCONTROLSEX * );
    static HWND wins[1500];
    char name[32];
    WNDCLASSA wc = { 0 };
    ACTCTXA ctx = { sizeof(ctx) };
    DLLVERSIONINFO ver = { sizeof(ver) };
    INITCOMMONCONTROLSEX icc = { sizeof(icc), ICC_TREEVIEW_CLASSES | ICC_LINK_CLASS };
    ULONG_PTR cookie;
    HANDLE actctx;
    HMODULE comctl;
    pDllGetVersion getver;
    pInitCommonControlsEx init;
    int i, found = 1, code = 0;
    HWND w;

    wc.lpfnWndProc = DefWindowProcA;
    wc.hInstance = GetModuleHandleA( NULL );
    for (i = 0; i < 300; i++)
    {
        snprintf( name, sizeof(name), "vmm_session_%d", i );
        wc.lpszClassName = name;
        if (!RegisterClassA( &wc )) found = 0;
    }
    for (i = 0; i < ARRAY_SIZE(wins); i++)
    {
        snprintf( name, sizeof(name), "vmm_session_%d", i % 300 );
        wins[i] = CreateWindowA( name, "w", WS_POPUP, 0, 0, 10, 10, NULL, NULL, wc.hInstance, NULL );
    }
    for (i = 0; i < ARRAY_SIZE(wins); i++)
    {
        WNDCLASSA got;
        snprintf( name, sizeof(name), "vmm_session_%d", i % 300 );
        if (!wins[i] || !IsWindow( wins[i] ) || !GetClassInfoA( wc.hInstance, name, &got )) found = 0;
        else
        {
            char cls[32];
            if (!GetClassNameA( wins[i], cls, sizeof(cls) ) || strcmp( cls, name )) found = 0;
        }
    }
    code |= found;
    ctx.lpSource = manifest;
    actctx = CreateActCtxA( &ctx );
    if (actctx != INVALID_HANDLE_VALUE && ActivateActCtx( actctx, &cookie ) &&
        (comctl = LoadLibraryA( "comctl32.dll" )))
    {
        getver = (pDllGetVersion)GetProcAddress( comctl, "DllGetVersion" );
        init = (pInitCommonControlsEx)GetProcAddress( comctl, "InitCommonControlsEx" );
        if (getver && !getver( &ver )) code |= (ver.dwMajorVersion & 15) << 4;
        if (init) init( &icc );
        if ((w = CreateWindowA( "SysLink", "<a>x</a>", WS_POPUP, 0, 0, 50, 20, NULL, NULL, NULL, NULL )))
        {
            code |= 0x100;
            DestroyWindow( w );
        }
        if ((w = CreateWindowA( "SysTreeView32", "", WS_POPUP, 0, 0, 50, 20, NULL, NULL, NULL, NULL )))
        {
            code |= 0x200;
            DestroyWindow( w );
        }
    }
    for (i = 0; i < ARRAY_SIZE(wins); i++) if (wins[i]) DestroyWindow( wins[i] );
    return code;
}

static void case_session( const char *self )
{
    static const char manifest[] =
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n"
        "<assembly xmlns=\"urn:schemas-microsoft-com:asm.v1\" manifestVersion=\"1.0\">\n"
        "<assemblyIdentity type=\"win32\" name=\"vmmate.sections.probe\" version=\"1.0.0.0\" processorArchitecture=\"*\"/>\n"
        "<dependency><dependentAssembly>\n"
        "<assemblyIdentity type=\"win32\" name=\"microsoft.windows.common-controls\" version=\"6.0.0.0\"\n"
        " processorArchitecture=\"*\" publicKeyToken=\"6595b64144ccf1df\" language=\"*\"/>\n"
        "</dependentAssembly></dependency>\n"
        "</assembly>\n";
    char path[MAX_PATH], cmd[3 * MAX_PATH];
    STARTUPINFOA si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    DWORD code = 0xffff, n;
    HANDLE f;

    GetFullPathNameA( "sections-v6.manifest", sizeof(path), path, NULL );
    f = CreateFileA( path, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL );
    WriteFile( f, manifest, sizeof(manifest) - 1, &n, NULL );
    CloseHandle( f );
    snprintf( cmd, sizeof(cmd), "\"%s\" session \"%s\"", self, path );
    if (CreateProcessA( self, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi ))
    {
        WaitForSingleObject( pi.hProcess, 120000 );
        GetExitCodeProcess( pi.hProcess, &code );
        CloseHandle( pi.hProcess );
        CloseHandle( pi.hThread );
    }
    line( "session child: windows and classes found again %lu, comctl32 v%lu, SysLink %lu, SysTreeView32 %lu",
          code & 1, (code >> 4) & 15, (code >> 8) & 1, (code >> 9) & 1 );
    DeleteFileA( path );
}

/* K5.7/K5.8 (engine patch arm64ec/0016): another process's memory through handles of different rights. The child
 * sets the named event and waits for the parent's end event. A handle with all the control rights reads
 * and writes through the task's control port (a large copy too, past the locked size); a handle with
 * read + write but not the thread rights reads and writes through the server (no read port is handed
 * out since K5.8: a task's read port cannot be moved); a write-only handle writes through the server
 * and cannot read. The verify run checks the rights: the control port can start a thread
 * (xp-rights-ok / -bad), and the server refuses the control port to the read + write and the
 * write-only handles (xp-deny-ok / -bad, K5.9). */
static int xp_child( void )
{
    HANDLE ready = OpenEventA( EVENT_MODIFY_STATE, FALSE, "k5xp-ready" );
    HANDLE end = OpenEventA( SYNCHRONIZE, FALSE, "k5xp-end" );
    if (!ready || !end) return 0xff;
    SetEvent( ready );
    return WaitForSingleObject( end, 120000 ) == WAIT_OBJECT_0 ? 0 : 1;
}

static void xp_round( const char *what, HANDLE h, char *remote, SIZE_T size, unsigned char seed, HANDLE full )
{
    unsigned char *buf = malloc( size ), *back = malloc( size );
    SIZE_T done = 0, i, wrong = 0;
    BOOL w, r;
    DWORD werr, rerr;

    for (i = 0; i < size; i++) buf[i] = (unsigned char)(i * 13 + seed);
    w = WriteProcessMemory( h, remote, buf, size, &done );
    werr = w ? 0 : GetLastError();
    memset( back, 0, size );
    r = ReadProcessMemory( h, remote, back, size, NULL );
    rerr = r ? 0 : GetLastError();
    /* what the target holds, read through the full handle */
    if (!r) ReadProcessMemory( full, remote, back, size, NULL );
    for (i = 0; i < size; i++) wrong += back[i] != buf[i];
    line( "xproc %s %#lx: write %d (%lu, %lu bytes), read %d (%lu), bytes wrong %lu", what, (unsigned long)size,
          w, werr, (unsigned long)done, r, rerr, (unsigned long)wrong );
    free( buf ); free( back );
}

static void case_xproc( const char *self )
{
    HANDLE ready = CreateEventA( NULL, TRUE, FALSE, "k5xp-ready" );
    HANDLE end = CreateEventA( NULL, TRUE, FALSE, "k5xp-end" );
    STARTUPINFOA si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    char cmd[MAX_PATH + 32];
    HANDLE rw = NULL, wo = NULL;
    const SIZE_T big = 0x30000;
    DWORD code = 99, i;
    char *remote;

    snprintf( cmd, sizeof(cmd), "\"%s\" xpchild", self );
    if (!CreateProcessA( NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi ))
    {
        line( "xproc: create failed %lu", GetLastError() );
        return;
    }
    line( "xproc: child ready %d", WaitForSingleObject( ready, 60000 ) == WAIT_OBJECT_0 );
    remote = VirtualAllocEx( pi.hProcess, NULL, big, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE );
    line( "xproc: remote memory %d", remote != NULL );
    DuplicateHandle( GetCurrentProcess(), pi.hProcess, GetCurrentProcess(), &rw,
                     PROCESS_VM_READ | PROCESS_VM_WRITE | PROCESS_QUERY_LIMITED_INFORMATION, FALSE, 0 );
    DuplicateHandle( GetCurrentProcess(), pi.hProcess, GetCurrentProcess(), &wo,
                     PROCESS_VM_WRITE | PROCESS_VM_OPERATION, FALSE, 0 );
    if (remote)
    {
        /* a few rounds each: the first fetches the port */
        for (i = 0; i < 3; i++)
        {
            xp_round( "full", pi.hProcess, remote, 64, (unsigned char)i, pi.hProcess );
            xp_round( "read+write", rw, remote + 0x1000, 64, (unsigned char)(i + 40), pi.hProcess );
            xp_round( "write-only", wo, remote + 0x2000, 64, (unsigned char)(i + 80), pi.hProcess );
        }
        xp_round( "full", pi.hProcess, remote, big, 7, pi.hProcess );
        xp_round( "read+write", rw, remote, big, 9, pi.hProcess );
    }
    CloseHandle( rw ); CloseHandle( wo );
    SetEvent( end );
    WaitForSingleObject( pi.hProcess, 60000 );
    GetExitCodeProcess( pi.hProcess, &code );
    CloseHandle( pi.hProcess ); CloseHandle( pi.hThread );
    CloseHandle( ready ); CloseHandle( end );
    line( "xproc: child exit %lu", code );
}

int main( int argc, char **argv )
{
    if (argc >= 2 && !strcmp( argv[1], "xpchild" )) return xp_child();
    if (argc >= 3 && !strcmp( argv[1], "session" )) return session_child( argv[2] );
    if (argc >= 3 && !strcmp( argv[1], "child" )) return child( argv[2] );
    if (argc >= 3 && !strcmp( argv[1], "recv" )) return recv_child( argv[2] );
    if (argc >= 3 && !strcmp( argv[1], "race" )) return race_child( argv[2] );
    if (argc >= 4 && !strcmp( argv[1], "imgchild" ))
    {
        void *a;
        sscanf( argv[3], "%p", &a );
        return image_child( argv[2], a );
    }
    if (argc >= 6 && !strcmp( argv[1], "query" ))
    {
        void *a, *b, *c;
        sscanf( argv[3], "%p", &a ); sscanf( argv[4], "%p", &b ); sscanf( argv[5], "%p", &c );
        return query_child( (DWORD)strtoul( argv[2], NULL, 10 ), a, b, c );
    }
    if (argc < 2) { fprintf( stderr, "usage: sections.exe <out-file> [bench-n]\n" ); return 2; }
    if (argc >= 3)
    {
        out = fopen( argv[1], "w" );
        bench( atoi( argv[2] ) );
        return 0;
    }
    if (!(out = fopen( argv[1], "w" ))) return 3;
    line( "== sections (%d-bit)", (int)sizeof(void *) * 8 );
    case_views();
    case_commit_sections();
    case_large();
    case_child( argv[0] );
    case_received( argv[0] );
    case_view_queries( argv[0] );
    case_image_sections( argv[0] );
    case_data_sections();
    case_data_race( argv[0] );
    case_kobj();
    case_session( argv[0] );
    case_xproc( argv[0] );
    line( "== end" );
    fclose( out );
    return 0;
}
