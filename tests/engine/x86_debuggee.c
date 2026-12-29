/* x86_debuggee.exe (x86_64 and i686): breakpoints under the x86 emulators.
 * - An emulated process started with DEBUG_PROCESS reaches its exit under a debugger that
 *   continues every event with DBG_CONTINUE (kernel32:process test_DebuggingFlag, ntdll:info's
 *   debuggee). The child also executes an INT3 of its own: DBG_CONTINUE resumes after it.
 *   Both used to loop forever: the loader's initial breakpoint (BRK #0xF000 in ARM64EC ntdll:
 *   macOS gives its SIGTRAP si_code 0, engine patches-arm64/0016) and an emulated INT3 (the
 *   context stayed at the INT3; i386 also raised again when the debugger continued).
 * - Without a debugger, an INT3's own exception handler sees the INT3's address both as the
 *   exception address and in the context (Windows, Wine on x86).
 * - Breakpoints the debugger writes into the child's running (translated) code: see
 *   remote_breakpoints (kernel32:debugger x86_64 looped there), through
 *   WriteProcessMemory (both a loop with a counter and the original loop without memory access),
 *   through a bare NtWriteVirtualMemory (injectors, trainers: no instruction-cache flush follows),
 *   with the threads mostly inside Sleep (in native code when the debugger writes: they return
 *   into the loop without entering the emulator), and as a remote patcher does it:
 *   VirtualProtectEx to writable, a bare write, VirtualProtectEx back (the protection changes
 *   reach the target's emulator through engine patch 0019's protection hook).
 * - WriteProcessMemory into this process's own translated code through a real handle to itself
 *   (hooking libraries): no deadlock (engine patch arm64/0019 suspended such a handle's process,
 *   the caller included), and the new code runs.
 * Prints "debuggee ok" (also on Rosetta, vmm7).
 *
 * Build: x86_64-w64-mingw32-clang -O1 x86_debuggee.c; i686-w64-mingw32-clang -O1 x86_debuggee.c
 */
#include <windows.h>
#include <stdio.h>
#include <string.h>

extern char bp_site[];
static int remote_breakpoints( int direct, int sleeping, int plain );
static int self_handle_write( void );
typedef LONG (WINAPI *nt_write_t)( HANDLE, void *, const void *, SIZE_T, SIZE_T * );
typedef LONG (WINAPI *nt_qip_t)( HANDLE, ULONG, void *, ULONG, ULONG * );

/* K5.9 (docs/designs/k5-sections.md §21.10): the child's code word (64-bit PEB + 0x34c). After a write
 * the emulator's write protection refused (retried with the view's protection re-applied: the page
 * stays writable while the emulator still counts it protected) it must never read clean again
 * (0x4b590000), or later bare writes there would skip the code check. 0 on engines without it. */
static ULONG code_word( HANDLE process )
{
    nt_qip_t qip = (nt_qip_t)GetProcAddress( GetModuleHandleA( "ntdll.dll" ), "NtQueryInformationProcess" );
    ULONG_PTR pbi[6] = { 0 };
    ULONG w = 0;
    if (qip( process, 0 /* ProcessBasicInformation */, pbi, sizeof(pbi), NULL ) || !pbi[1]) return 0;
#ifdef _WIN64
    ReadProcessMemory( process, (char *)pbi[1] + 0x34c, &w, sizeof(w), NULL );
#else
    {
        /* a 32-bit debugger sees the 32-bit PEB; the 64-bit one is 0x1000 below it on WoW64 */
        ReadProcessMemory( process, (char *)pbi[1] - 0x1000 + 0x34c, &w, sizeof(w), NULL );
    }
#endif
    return w;
}
static ULONG_PTR bp_addr, bp_ip;

static LONG WINAPI bp_handler( EXCEPTION_POINTERS *e )
{
    if (e->ExceptionRecord->ExceptionCode != STATUS_BREAKPOINT) return EXCEPTION_CONTINUE_SEARCH;
    bp_addr = (ULONG_PTR)e->ExceptionRecord->ExceptionAddress;
#ifdef _WIN64
    bp_ip = e->ContextRecord->Rip;
    e->ContextRecord->Rip = (ULONG_PTR)bp_site + 1;
#else
    bp_ip = e->ContextRecord->Eip;
    e->ContextRecord->Eip = (ULONG_PTR)bp_site + 1;
#endif
    return EXCEPTION_CONTINUE_EXECUTION;
}

static void int3_site(void)
{
#ifdef _WIN64
    __asm__ volatile( ".globl bp_site\nbp_site: int3\n\tnop" ::: "memory" );
#else
    __asm__ volatile( ".globl _bp_site\n_bp_site: int3\n\tnop" ::: "memory" );
#endif
}

int main( int argc, char **argv )
{
    char cmd[MAX_PATH + 32];
    STARTUPINFOA si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    DEBUG_EVENT de;
    PVOID veh;
    int n, exceptions = 0, bad = 0;

    if (argc > 1 && !strcmp( argv[1], "child" ))
    {
        __asm__ volatile( "int3\n\tnop" ::: "memory" );  /* the debugger continues it */
        return 7;
    }
    if (argc > 1 && !strcmp( argv[1], "idle" ))
    {
        Sleep( 60000 );
        return 0;
    }

    veh = AddVectoredExceptionHandler( 1, bp_handler );
    int3_site();
    RemoveVectoredExceptionHandler( veh );
    if (bp_addr != (ULONG_PTR)bp_site || bp_ip != (ULONG_PTR)bp_site)
    {
        printf( "int3 handler: address site%+ld ip site%+ld (expected +0 +0)\n",
                (long)(bp_addr - (ULONG_PTR)bp_site), (long)(bp_ip - (ULONG_PTR)bp_site) );
        bad = 1;
    }

    sprintf( cmd, "\"%s\" child", argv[0] );
    if (!CreateProcessA( NULL, cmd, NULL, NULL, FALSE, DEBUG_PROCESS, NULL, NULL, &si, &pi ))
    {
        printf( "CreateProcess failed %lu\n", GetLastError() );
        return 1;
    }
    for (n = 0; n < 2000; n++)
    {
        if (!WaitForDebugEvent( &de, 10000 )) { printf( "no debug event in 10 s\n" ); return 1; }
        if (de.dwDebugEventCode == EXCEPTION_DEBUG_EVENT)
        {
            EXCEPTION_RECORD *rec = &de.u.Exception.ExceptionRecord;
            if (exceptions++ < 8)
                printf( "event %d: exception %08lx at %p first chance %lu\n", n, rec->ExceptionCode,
                        rec->ExceptionAddress, de.u.Exception.dwFirstChance );
        }
        ContinueDebugEvent( de.dwProcessId, de.dwThreadId, DBG_CONTINUE );
        if (de.dwDebugEventCode == EXIT_PROCESS_DEBUG_EVENT)
        {
            printf( "child exit code %lu after %d events (%d exceptions)\n", de.u.ExitProcess.dwExitCode,
                    n + 1, exceptions );
            if (de.u.ExitProcess.dwExitCode != 7 || exceptions != 2) bad = 1;
            CloseHandle( pi.hProcess );
            CloseHandle( pi.hThread );
            if (remote_breakpoints( 0, 0, 0 )) bad = 1;
            if (remote_breakpoints( 0, 0, 1 )) bad = 1;
            if (remote_breakpoints( 1, 0, 0 )) bad = 1;
            if (remote_breakpoints( 0, 1, 0 )) bad = 1;
            if (remote_breakpoints( 2, 0, 0 )) bad = 1;
            if (self_handle_write()) bad = 1;
            if (!bad) printf( "debuggee ok\n" );
            return bad;
        }
    }
    printf( "child still running after %d events (%d exceptions)\n", n, exceptions );
    TerminateProcess( pi.hProcess, 1 );
    return 1;
}

/* Breakpoints written into running code by the debugger (kernel32:debugger's loop test): the
 * child's threads spin in a loop (incrementing a counter on a separate page, or with `plain` the
 * original nop; nop; nop; jmp loop with no memory access); the debugger writes INT3 over the
 * second nop with WriteProcessMemory, each thread must report it at that address with its context
 * right after it; then RET replaces it and every thread returns and exits. */
static int remote_breakpoints( int direct, int sleeping, int plain )
{
    /* nop; nop; nop; jmp back (-8) */
    static const BYTE plain_code[] = { 0x90, 0x90, 0x90, 0xe9, 0xf8, 0xff, 0xff, 0xff };
    /* nop; nop; nop; lock add [ctr], 1; [Sleep(1);] jmp back to the first nop (the system DLLs
     * are at the same addresses in the child) */
    ULONG_PTR sleep = (ULONG_PTR)GetProcAddress( GetModuleHandleA( "kernel32.dll" ), "Sleep" );
    ULONG_PTR ctr_addr;
#ifdef _WIN64
    /* nop*3; mov rax, ctr; lock add dword ptr [rax], 1; jmp -> 0 */
    BYTE loop_code[] = { 0x90, 0x90, 0x90,
                         0x48, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0,
                         0xf0, 0x83, 0x00, 0x01,
                         0xe9, 0, 0, 0, 0 };
    /* nop*3; mov rax, ctr; lock add dword ptr [rax], 1; mov ecx, 1; mov rax, Sleep; sub rsp, 40; call rax; add rsp, 40; jmp -> 0 */
    BYTE sleep_code[] = { 0x90, 0x90, 0x90,
                          0x48, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0,
                          0xf0, 0x83, 0x00, 0x01,
                          0xb9, 1, 0, 0, 0,
                          0x48, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0,
                          0x48, 0x83, 0xec, 0x28, 0xff, 0xd0, 0x48, 0x83, 0xc4, 0x28,
                          0xe9, 0, 0, 0, 0 };
#else
    /* nop*3; mov eax, ctr; lock add dword ptr [eax], 1; jmp -> 0 */
    BYTE loop_code[] = { 0x90, 0x90, 0x90,
                         0xb8, 0, 0, 0, 0,
                         0xf0, 0x83, 0x00, 0x01,
                         0xe9, 0, 0, 0, 0 };
    /* nop*3; mov eax, ctr; lock add dword ptr [eax], 1; push 1; mov eax, Sleep; call eax; jmp -> 0 */
    BYTE sleep_code[] = { 0x90, 0x90, 0x90,
                          0xb8, 0, 0, 0, 0,
                          0xf0, 0x83, 0x00, 0x01,
                          0x6a, 0x01,
                          0xb8, 0, 0, 0, 0,
                          0xff, 0xd0,
                          0xe9, 0, 0, 0, 0 };
#endif
    LONG loop_back = -(LONG)sizeof(loop_code);
    LONG sleep_back = -(LONG)sizeof(sleep_code);
    nt_write_t nt_write = (nt_write_t)GetProcAddress( GetModuleHandleA( "ntdll.dll" ), "NtWriteVirtualMemory" );
    const char *label = direct == 2 ? " (VirtualProtectEx + NtWriteVirtualMemory)"
                      : direct ? " (NtWriteVirtualMemory)"
                      : sleeping ? " (threads in Sleep)"
                      : plain ? " (loop without memory access)" : "";
    char cmd[MAX_PATH + 32];
    STARTUPINFOA si = { sizeof(si) };
    PROCESS_INFORMATION pi;
    DEBUG_EVENT de;
    BYTE *mem, *ctr, byte;
    DWORD tids[4] = { 0 }, wait_start, start;
    ULONG count = 0, want_count = sleeping ? 200 : 100000;
    int threads = 4, init_bp = 0, created = 0, quiet = 0, exits = 0, bps = 0, bad = 0, n;

    GetModuleFileNameA( NULL, cmd, MAX_PATH );
    strcat( cmd, " idle" );
    if (!CreateProcessA( NULL, cmd, NULL, NULL, FALSE, DEBUG_PROCESS, NULL, NULL, &si, &pi )) return 1;
    mem = VirtualAllocEx( pi.hProcess, NULL, 0x1000, MEM_COMMIT, PAGE_EXECUTE_READWRITE );
    ctr = VirtualAllocEx( pi.hProcess, NULL, 0x1000, MEM_COMMIT, PAGE_READWRITE );
    if (!mem || !ctr)
    {
        printf( "remote breakpoints%s: VirtualAllocEx failed %lu\n", label, GetLastError() );
        TerminateProcess( pi.hProcess, 1 );
        CloseHandle( pi.hProcess );
        CloseHandle( pi.hThread );
        return 1;
    }
    ctr_addr = (ULONG_PTR)ctr;
#ifdef _WIN64
    memcpy( loop_code + 5, &ctr_addr, 8 );
    memcpy( sleep_code + 5, &ctr_addr, 8 );
    memcpy( sleep_code + 24, &sleep, 8 );
#else
    memcpy( loop_code + 4, &ctr_addr, 4 );
    memcpy( sleep_code + 4, &ctr_addr, 4 );
    memcpy( sleep_code + 15, &sleep, 4 );
#endif
    memcpy( loop_code + sizeof(loop_code) - 4, &loop_back, 4 );
    memcpy( sleep_code + sizeof(sleep_code) - 4, &sleep_back, 4 );
    if (plain) WriteProcessMemory( pi.hProcess, mem, plain_code, sizeof(plain_code), NULL );
    else if (sleeping) WriteProcessMemory( pi.hProcess, mem, sleep_code, sizeof(sleep_code), NULL );
    else WriteProcessMemory( pi.hProcess, mem, loop_code, sizeof(loop_code), NULL );
    if (direct == 2)
    {
        DWORD old;
        VirtualProtectEx( pi.hProcess, mem, 0x1000, PAGE_EXECUTE_READ, &old );
    }
    for (n = 0; n < threads; n++)
    {
        HANDLE th = CreateRemoteThread( pi.hProcess, NULL, 0, (void *)mem, NULL, 0, &tids[n] );
        if (th) CloseHandle( th );
    }
    /* wait until events drain (200 ms quiet) AND initial bp, all 4 remote threads, and the loop
     * running translated (counter on the separate page, or 5 quiet 200 ms timeouts in a row for
     * `plain`) are all observed */
    wait_start = GetTickCount();
    for (;;)
    {
        if (WaitForDebugEvent( &de, 200 ))
        {
            quiet = 0;
            if (de.dwDebugEventCode == EXCEPTION_DEBUG_EVENT &&
                de.u.Exception.ExceptionRecord.ExceptionCode == STATUS_BREAKPOINT)
                init_bp = 1;
            else if (de.dwDebugEventCode == CREATE_THREAD_DEBUG_EVENT)
            {
                for (n = 0; n < threads; n++)
                {
                    if (tids[n] && de.dwThreadId == tids[n])
                    {
                        tids[n] = 0;
                        created++;
                        break;
                    }
                }
            }
            ContinueDebugEvent( de.dwProcessId, de.dwThreadId, DBG_CONTINUE );
        }
        else if (plain)
        {
            if (init_bp && created == threads && ++quiet >= 5) break;
        }
        else
        {
            ULONG v = 0;
            if (ReadProcessMemory( pi.hProcess, ctr, &v, sizeof(v), NULL )) count = v;
            if (init_bp && created == threads && count > want_count) break;
        }
        if (GetTickCount() - wait_start >= 60000)
        {
            if (plain)
                printf( "remote breakpoints%s: ready timeout after 60 s (missing:%s%s%s; init_bp=%d created=%d/%d quiet=%d/5)\n",
                        label,
                        !init_bp ? " initial-bp" : "",
                        created < threads ? " create-thread" : "",
                        quiet < 5 ? " quiet-timeouts" : "",
                        init_bp, created, threads, quiet );
            else
                printf( "remote breakpoints%s: ready timeout after 60 s (missing:%s%s%s; init_bp=%d created=%d/%d count=%lu/%lu)\n",
                        label,
                        !init_bp ? " initial-bp" : "",
                        created < threads ? " create-thread" : "",
                        count <= want_count ? " loop-count" : "",
                        init_bp, created, threads, count, want_count );
            TerminateProcess( pi.hProcess, 1 );
            CloseHandle( pi.hProcess );
            CloseHandle( pi.hThread );
            return 1;
        }
    }
    start = GetTickCount();
    byte = 0xcc;
    if (direct == 2)
    {
        DWORD old;
        LONG st;
        VirtualProtectEx( pi.hProcess, mem, 0x1000, PAGE_EXECUTE_READWRITE, &old );
        st = nt_write( pi.hProcess, mem + 1, &byte, 1, NULL );
        VirtualProtectEx( pi.hProcess, mem, 0x1000, PAGE_EXECUTE_READ, &old );
        if (st) { printf( "patcher-style int3 write failed %08lx\n", st ); bad = 1; }
    }
    else if (direct)
    {
        LONG st = nt_write( pi.hProcess, mem + 1, &byte, 1, NULL );
        if (st) { printf( "NtWriteVirtualMemory int3 failed %08lx\n", st ); bad = 1; }
    }
    else if (!WriteProcessMemory( pi.hProcess, mem + 1, &byte, 1, NULL )) { printf( "write int3 failed %lu\n", GetLastError() ); bad = 1; }
    if (!direct && !sleeping && code_word( pi.hProcess ) == 0x4b590000)
    {
        printf( "code word clean after a retried write into translated code\n" );
        bad = 1;
    }
    while (exits < threads && GetTickCount() - start < 30000)
    {
        if (!WaitForDebugEvent( &de, 5000 )) break;
        if (de.dwDebugEventCode == EXCEPTION_DEBUG_EVENT)
        {
            EXCEPTION_RECORD *rec = &de.u.Exception.ExceptionRecord;
            HANDLE th = OpenThread( THREAD_ALL_ACCESS, FALSE, de.dwThreadId );
            CONTEXT ctx;
            ULONG_PTR ip;
            ctx.ContextFlags = CONTEXT_CONTROL;
            GetThreadContext( th, &ctx );
            CloseHandle( th );
#ifdef _WIN64
            ip = ctx.Rip;
#else
            ip = ctx.Eip;
#endif
            if (rec->ExceptionCode == STATUS_BREAKPOINT && (BYTE *)rec->ExceptionAddress != mem + 1)
            {
                if (bps < 4) printf( "remote int3: address mem%+ld ip mem%+ld (expected +1 +2)\n",
                                     (long)((BYTE *)rec->ExceptionAddress - mem), (long)((BYTE *)ip - mem) );
                bad = 1;
            }
            else if (rec->ExceptionCode == STATUS_BREAKPOINT && (BYTE *)ip != mem + 2)
            {
                if (bps < 4) printf( "remote int3: ip mem%+ld (expected +2)\n", (long)((BYTE *)ip - mem) );
                bad = 1;
            }
            if (rec->ExceptionCode == STATUS_BREAKPOINT && !bps++)
            {
                byte = 0xc3;
                if (direct == 2)
                {
                    DWORD old;
                    VirtualProtectEx( pi.hProcess, mem, 0x1000, PAGE_EXECUTE_READWRITE, &old );
                    nt_write( pi.hProcess, mem + 1, &byte, 1, NULL );
                    VirtualProtectEx( pi.hProcess, mem, 0x1000, PAGE_EXECUTE_READ, &old );
                }
                else if (direct) nt_write( pi.hProcess, mem + 1, &byte, 1, NULL );
                else WriteProcessMemory( pi.hProcess, mem + 1, &byte, 1, NULL );
            }
        }
        else if (de.dwDebugEventCode == EXIT_THREAD_DEBUG_EVENT) exits++;
        ContinueDebugEvent( de.dwProcessId, de.dwThreadId, DBG_CONTINUE );
        if (bps > 1000) break;
    }
    printf( "remote breakpoints%s: %d int3 events, %d of %d threads returned\n",
            label, bps, exits, threads );
    if (!bps || exits < threads) bad = 1;
    TerminateProcess( pi.hProcess, 0 );
    CloseHandle( pi.hProcess );
    CloseHandle( pi.hThread );
    return bad;
}

/* WriteProcessMemory through a real handle to ourselves into code that has run (so it is
 * translated and its page write-protected by the emulator's self-modifying-code tracking):
 * returns, and the next call runs the new code. */
static int self_handle_write( void )
{
    static const BYTE ret1[] = { 0xb8, 0x01, 0x00, 0x00, 0x00, 0xc3 }; /* mov eax, 1; ret */
    BYTE *code = VirtualAlloc( NULL, 0x1000, MEM_RESERVE | MEM_COMMIT, PAGE_EXECUTE_READWRITE );
    HANDLE self = OpenProcess( PROCESS_ALL_ACCESS, FALSE, GetCurrentProcessId() );
    BYTE two = 2;
    int r1, r2, k, bad = 0;
    BOOL ok;

    memcpy( code, ret1, sizeof(ret1) );
    FlushInstructionCache( GetCurrentProcess(), code, sizeof(ret1) );
    for (k = 0, r1 = 0; k < 100; k++) r1 += ((int (*)(void))code)();
    ok = WriteProcessMemory( self, code + 1, &two, 1, NULL );
    FlushInstructionCache( self, code, sizeof(ret1) );
    r2 = ((int (*)(void))code)();
    printf( "self-handle write: %s, %d then %d\n", ok ? "written" : "failed", r1, r2 );
    if (!ok || r1 != 100 || r2 != 2) bad = 1;
    CloseHandle( self );
    return bad;
}
