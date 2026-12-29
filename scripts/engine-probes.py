#!/usr/bin/env python3 -I
"""Engine probes: small PE programs (tests/engine/*.c, built with mingw-w64) that check engine
patches directly, run with the engine's own `wine` in a fresh vmmate environment.

  gs_teb.exe                    %gs:0x8 stays the macOS TSD for plain processes (exit 1)
  gs_teb.exe msys-2.0.dll       ... and is the TEB's StackBase once MSYS2 loads (patch 0006)
  gs_teb.exe Qt6Core.dll        ... and once Qt 6 loads (patch 0009; Qt reads the thread id at %gs:0x48)
  gs_suspend.exe [msys-2.0.dll] suspend/get+set context/resume a spinning thread 200x
  stack_guard_push.exe OFF      a push sequence running into a stack guard page grows the stack
                                (0x8/0x40: fault at a group boundary; 0x10/0x28: KNOWN Rosetta 2
                                hang, the MSYS2 fork-child freeze; reported, not counted)
  ntmem.exe                     patch 0014: 1 TiB reserve/commit/guard/decommit/release
                                regions, and this FileAlignment-0x200 image's sections read back
                                as linked and stay private per process; then a shared layout of it
                                must exist in <prefix>/.vmmate-images (checked on the Mac side)
                                and MEM_LARGE_PAGES fails with ERROR_PRIVILEGE_NOT_HELD (lane 0275)
  faces.exe                     patch 0018: every face GDI enumerates (names, charset,
                                type, flags, weight, signature, file) is the same with the
                                controller's host font face cache (VMMATE_FONT_FACES) and
                                without it (skipped, not passed, when there is no cache)
  regfonts (faces.exe)          patches 0020/0021: the registry font snapshot is recorded
                                in a steady session and used by the next one's first and later GUI
                                processes with the same faces and font keys as Wine's own pass;
                                malformed snapshots are ignored, a font key change drops it
  tzcache (tz.exe, tz32.exe)    patches 0023/0024: the time zone record is used by every
                                later process (64-bit and WoW64) with exactly Wine's result and
                                names (VMMATE_TZ_CACHE=0 = Wine's code); a steady session writes no
                                hive; a change under Time Zones, in the matched zone or of the host
                                zone (TZ) is seen at once; malformed records are ignored; run in a
                                real zone 3+ days from a change, and nothing recorded within a day
                                of a daylight-saving boundary (POSIX TZ rules 6 h / 3 days away)
  spawn (spawn.exe, spawn32.exe) patches 0027, 0043/0045: processes created from
                                Windows (handed to a pre-started loader, or posix_spawned by the
                                creator with VMMATE_SPARES=0; 0027's intermediate with
                                VMMATE_SPAWN_DIRECT=0) get the same environment, directory,
                                arguments, handles, stdout pipe, process group/session and standard
                                descriptors as with Wine's double fork (VMMATE_SPAWN_FORK=1);
                                spare/direct children are the creator's (ppid) and reaped (no
                                zombie), the others launchd's; they keep the sandbox
  reloc (reloc.exe, reloc32.exe) patch 0044: a DLL's relocated pages are saved once per
                                image and address and mapped by later processes: every page of the
                                image identical with Wine's relocation (64-bit and WoW64)
  theme (theme.exe, theme32.exe) patch 0028: every theme class/part/state value, the theme's
                                system values and the applied system metrics are the same with the
                                theme parsed on first use as parsed at load (VMMATE_UXTHEME_EAGER=1)

  volinfo (volinfo.exe, volinfo32.exe) patch 0033: volume answers reused per drive for 2 s
                                are exactly mountmgr's (VMMATE_VOLCACHE=0 = a round trip per call)
  fontindex (fontenum.exe, fontenum32.exe, faces.exe) patch 0041: every enumeration answer
                                (every charset x pitch, every family and full name) and every face's
                                text/outline metrics byte-identical with the controller's font index
                                (VMMATE_FONT_INDEX) and without it, 64-bit and WoW64; Wine's registry font
                                snapshot is a hit with it; damaged indexes refused as a whole or harmless
  scrollpaint (scrollpaint.exe, scrollpaint32.exe) patch 0042: an unchanged scroll bar is not
                                repainted; pixels and scroll state after every step identical to Wine's
                                repaint (VMMATE_SCROLL_REPAINT=1) except an app's overdraw, which stays
  vfs (vfs.exe, vfs32.exe)      patches 0036/0037 (VFS phase 1): every listing, attribute, open, final
                                path, volume serial and lookup answer about a generated tree (case,
                                Unicode, short names, links, long paths, reserved names; creates,
                                renames and deletes followed by lookups) is byte-identical to Wine's
                                code (VMMATE_VFS=0 for client and server), 64-bit and WoW64
  reparse0 (reparse0.exe, reparse032.exe) patch 0066: ReparsePointTag is 0 for plain files and
                                directories in FileIdExtdDirectoryInformation / FileIdExtdBothDirectoryInformation
                                listings (after other values were left on the stack) and in
                                FileAttributeTagInformation, with the VFS and VMMATE_VFS=0, 64-bit and WoW64
  imgtail (imgtail.exe, ...)    patches-arm64/0023: image section tails cleared only
                                where file data may lie; every byte of generated images (raw data ending
                                mid-page, non-zero file bytes after it; 4 KiB and 64 KiB section
                                alignment, a last section mmapped at the view's end) reads as linked, in
                                three views, with copy-on-write and shared-section writes, with 4 KiB
                                and 16 KiB guest pages and with Wine's full clear (VMMATE_IMAGE_CLEAR_ALL=1)
  stdinwake (stdinwake.exe, ...) patches-arm64/0023: a synchronous read of a host pipe is an idle wait for
                                the clock tick; every chunk fed 3 s / 1 s apart arrives in order and the tick
                                count advanced like the performance counter across each read
  regstress (regstress.exe, regstress32.exe) patch 0046 (vmmate-server phase 2): seeded sequences of
                                every registry operation (creates, sets, deletes, renames, duplicates,
                                notifications) log the same on the native server and on Wine's registry
                                (VMMATE_REGSERVER=0), 64-bit and WoW64; threads + a child process writing
                                while others wait on notifications: no error, no hang
  timeres (timeres.exe, timeres32.exe) patches 0047/0048: Windows' timer-resolution rules
                                (NtQuery/NtSetTimerResolution, timeBeginPeriod/timeEndPeriod counted per
                                period) and select()/WSAPoll 1 ms timeouts ending on the 15.625 ms tick
                                (~1 ms after timeBeginPeriod(1); exact with VMMATE_TIMER_COALESCE=0),
                                64-bit and WoW64
  regread (regread.exe, regread32.exe) patch 0040 (vmmate-server registry mirror): every key of the
                                registry read through every class and buffer size, and reads after
                                writes/deletes/renames/closes/duplicates/notifications, are exactly
                                the server's (VMMATE_REGFAST=0 = every read on the server), 64-bit
                                and WoW64; the mirror must answer most of the reads
  wmread (wmread.exe, wmread32.exe) patch 0049 (the user mirror, window manager phase 1): window
                                properties by name/atom (case folding, "#n" names, a freed atom's number
                                reused), EnumPropsEx, other threads' and processes' windows, hook chains
                                (WH_CALLWNDPROC/RET, GETMESSAGE, CBT thread and global, a hook removing itself
                                or the next one while it runs, nested chains, another thread's hook, WinEvent
                                and low-level hooks) and the window state after create/destroy/move/resize/
                                reparent/show/hide/focus/capture/key/queue steps: byte-identical with the
                                mirror, with every read on the server (VMMATE_USERFAST=0) and with every
                                answered read checked against the server (VMMATE_USERFAST_VERIFY=1: no
                                difference), 64-bit and WoW64; the mirror must answer reads and chains
  wmstress (wmstress.exe, wmstress32.exe) patch 0061 (update regions in the client): two threads move,
                                raise, show, hide, invalidate, validate, paint, create and destroy their
                                windows and read and invalidate each other's (one owns children of the other's
                                window) for VMMATE_WMSTRESS_SECS (default 20) seconds, with every predicted
                                and answered read checked against the server (VMMATE_USERFAST_VERIFY=1 and 2):
                                no difference other threads' changes do not explain (those are counted as
                                races), no kept get_update_region the server answered differently without them,
                                nothing left invalid after both threads stop, plus a "hang" control that must
                                report a barrier deadlock and exit 3, 64-bit and WoW64
  x86faults (x86faults_x64.exe, x86faults_x86.exe): guest memory faults through every emulator path
                                (generated code, LSE atomics, the interpreter helper, string ops, x87/SSE
                                operands, a jump/call to unmapped memory) reach a vectored handler at the
                                faulting instruction's EIP/RIP; guard pages fault once (tests/engine/x86_faults.c)
  ndllperf (ndllbench32.exe, ndllcrt32.exe) native-dlls.md: every bound i386 export (locks,
                                Interlocked*, GetLastError, TLS, SetLastError, QueryPerformanceCounter, SLists,
                                the heap, CRT mem*/str*/printf at small/medium/
                                large sizes) with bindings on is not slower than with them off (15 % + 0.6 ns),
                                ndll_bench's functional checks pass in both modes, and ndll_crt's corpus of
                                CRT results is identical in both modes
  x86atomics (x86atomics_x64.exe, x86atomics_x86.exe): LOCK XADD/CMPXCHG/INC/ADD/SUB/OR, XCHG
                                spin locks, a misaligned (split) LOCK CMPXCHG, critical sections and SRW
                                locks from four threads give exact totals (tests/engine/x86_atomics.c)
  x86smc (x86smc_x64.exe, x86smc_x86.exe): code rewritten after it ran (in place, memcpy, another
                                thread, reused bytes, code next to data), memory committed again over translated
                                code and V8's MEM_RESET + MEM_COMMIT of a pooled code page run the new code
                                (tests/engine/x64_smc.c, "x64 smc: OK")
  x86suspend (x86suspend_x64.exe, x86suspend_x86.exe): Suspend/Get/SetThreadContext of a thread
                                spinning in emulated code: every context at an instruction of the loop with its
                                invariant intact, a SetThreadContext moving RIP redirects it (tests/engine/x86_suspend.c)
  lsusholds (lsusholds_x64.exe, lsusholds_x86.exe) suspend/resume holds smoke probe (native arm64): 64 threads spinning
                                in emulated code suspended/queried/resumed for 300 rounds in clean server default
                                (which also runs --routes for high-index >= 16384 alias and cross-process OpenThread;
                                only server default runs --routes), ON+OFF kill control, and explicit
                                VMMATE_NT_ON=suspfast diagnostic under --only lsusholds with VMMATE_X86_STATS=1 proof
                                (tests/engine/lsus_holds.c)
  debuggee (debuggee_x64.exe, debuggee_x86.exe): a DEBUG_PROCESS child under a debugger that continues
                                every event (the loader's initial breakpoint, then the child's own INT3) exits
                                with 7 after two breakpoint events, an INT3's own handler sees the INT3 as the
                                exception address and in the context, and remote breakpoints written into running
                                translated code (counter loop, loop without memory access, bare NtWriteVirtualMemory,
                                Sleep loop, VirtualProtectEx patcher) are hit and return (tests/engine/x86_debuggee.c;
                                the native engine used to raise the breakpoint forever: engine patches-arm64/0016 + emulator)
  suspack (suspack.exe, suspackx64.exe, suspack32.exe): with VMMATE_NT_SUSPEND_WAIT=1 SuspendThread returns
                                only once the target stopped (spinning, calling, blocked and cross-process
                                THREAD_SUSPEND_RESUME-only targets do not move after it, no GetThreadContext), within
                                half the budget and with no "returning anyway" on stderr; self, nested, mutual,
                                terminate, third-party resume and death-during-the-wait cases never hang; the unset
                                arm is printed for the A/B (NOT DISCRIMINATING, a failure, when an emulated side moved
                                0 there too); killed and exit maxima under half the budget; in a 1 ms budget arm the
                                probe holds the target's process (SIGSTOP), so every wait runs out on every side; sigsync (WINEMSYNC=0 and =1): the wait
                                handle can neither be signalled nor abort the server. Fails on engines without the
                                suspend-wait patch
  suspwait (suspwait.exe, suspwaitx64.exe, suspwait32.exe) F-new-ffx: the main thread suspends, reads the
                                context of and resumes 4 workers that keep leaving and entering untimed waits,
                                for VMMATE_SUSPWAIT_SECS (20) s: every GetThreadContext must return (a lost
                                SIGUSR1 at an emulated thread's native call left Firefox's UI thread waiting)
  instsetup (instsetup.exe, instsetupx64.exe, instsetup32.exe): VMMATE_HOST_MACHINE=x64 makes x86/x64
                                code on ARM64 read AMD64 from IsWow64Process2, FOLDERID_UserProgramFilesCommon resolves,
                                powershell.exe answers "is it running?" process queries from the real process list
                                and exits 0 for other commands, EnumeratePropertyDescriptions gives an empty list
                                (engine patches 0189-0191, 0193)
  svcstart (svcstart_x64.exe, svcstart_x86.exe, on arm64 also the native svcstart.exe): an installer's
                                service round trip (OpenSCManager, CreateService with the probe as an own-process
                                service, StartService, QueryServiceStatus until RUNNING, ControlService(STOP) until
                                STOPPED, DeleteService) as an x64 and an i386 process on every engine (emulated on
                                the native WoW64 one): every step must succeed within 120 s (the Firefox installer's
                                maintenanceservice.exe hung in its first RPC call there)
  evrecycle (evrecycle.exe, evrecycle32.exe) patch 0051 (recycled unnamed events): fresh events of both
                                types and initial states, signaled-then-closed, double close, inheritable,
                                named, duplicated and flag-changed events, WaitForMultipleObjects, a
                                Delphi-app-style create/wait/close loop, two threads doing it, and events closed
                                while a pending read or a WSAEventSelect still holds them (the next event must
                                stay unsignaled, patch 0087): identical
                                with recycling and without (VMMATE_EVENT_RECYCLE=0), 64-bit and WoW64; the
                                recycling run must recycle
  fsnotify (fsnotify.exe) patch 0082: ReadDirectoryChangesW on a completion port over a subtree (libuv's
                                watcher) and FindFirstChangeNotification: create, write, rename, mkdir,
                                a file in the new subdirectory and a delete each come back with Windows'
                                action and name; prints the latencies
  hostpipe (hostpipe.exe) patch 0086 (host pipes): stdin a Unix pipe whose writer stays open; a
                                zero-length ReadFile ends promptly under CancelSynchronousIo
                                (ERROR_OPERATION_ABORTED; libuv's uv_read_stop, node's stdin.pause()),
                                CancelSynchronousIo with nothing pending is ERROR_NOT_FOUND, data ends the wait,
                                and a Winsock socket is never answered as a pipe end
  httpfull (httpfull.exe) patch 0085 (http.sys): a request that fills http.sys' 8 KiB receive buffer
                                exactly, with a second request pipelined behind it, while the application holds
                                the first: both are received and answered
  ifchange (ifchange.exe) patch 0123: SIO_ADDRESS_LIST_CHANGE under the network namespace and inside
                                the controller's sandbox (no PF_ROUTE): pending, cancelled by closesocket, WSAEWOULDBLOCK
                                when non-blocking; each PE side outside the sandbox with the namespace, sandboxed with
                                it, and sandboxed without it (VMMATE_NETNS=0 controller: the EPERM fallback)
  mcast6 (mcast6.exe)           engine patch 0160: IPV6_ADD_MEMBERSHIP / IPV6_DROP_MEMBERSHIP (and
                                IP_ADD_MEMBERSHIP) succeed on a dual-stack UDP socket in the loopback namespace
                                (before: WSAEOPNOTSUPP 10045, macOS names them IPV6_JOIN_GROUP / IPV6_LEAVE_GROUP);
                                each PE side unsandboxed with VMMATE_NETNS=1 and through the controller's sandboxed
                                `run`, never on host sockets (a join would send an MLD report on the Mac's network)
  vfwenum (vfwenum.exe): Video for Windows enumerates and opens every installed decoder
                                (ICInfo/ICOpen, ICLocate for IV50, cvid, MSVC, I420) and does not abort, through the
                                controller's sandboxed `run` (the environment then has vmmate's winegstreamer.dll
                                forwarder, which ir50_32.dll binds to)
  tckeyenv (tckeyenv.exe)       x86-emulator.md 10.16: the x86 translation-cache secret (VMMATE_X86_TC_KEY) is
                                not in a Windows program's environment (GetEnvironmentVariable, the block), every
                                PE side; a control variable is (SKIP on an engine without the filter)
  hostleak (hostleak.exe)       privacy: no Mac host name, interface name or address, or DNS server
                                (every route: names, adapters, IP and route tables, address lists, gethostbyname),
                                in the probe environment and, as hostleak-confined, in a fresh environment of every
                                services profile (lean, wine, rust; no fallback), unconfined and through the
                                controller's sandboxed `run`
  capdev (capdev.exe)           privacy (design 1.4): no capture device without the microphone grant (only on an engine
                                with the capture gate); with the render gate (engine patch 0155) also no render device
                                that has input streams on the Mac, and none at all while the Mac's default output device
                                has input streams (an output unit on such a device makes coreaudiod ask macOS for the
                                Microphone). Enumeration only, never a stream, so it cannot reach TCC on any engine
  audioinit (audioinit.exe)     engine patch 0153: opening the default render endpoint never hangs (each
                                AudioUnit call bounded at 2 s; with the screen unlocked it must succeed); an engine
                                built with the test hook also runs the late probe/open/close/never-returns paths.
                                Skipped while the Mac's default output device has input streams (no unit may be made)
                                reaches a Windows program with the namespace and the environment's own name
  sendbuf (sendbuf.exe) patch 0090: ws2_32:sock's test_send_buffering on its own, 20 rounds: a non-blocking
                                50 MB send queues its remainder, the sending thread cancels, shuts down, closes and
                                exits; the peer must get every byte (the remainder's completion APC was lost with the
                                thread: 421,232 bytes and EOF, or WSAEWOULDBLOCK forever)
  sendexit (sendexit.exe) patch 0090: the main thread with two pending send remainders calls ExitThread while a
                                worker waits for it or drains both peers at once (every byte must arrive, the
                                wineserver must not hang), and a process with two pending
                                remainders exits at once (it must end, and the wineserver must still answer)
  msyncmap (msyncmap.exe) patch 0069: 40,000 named events (server objects, 40 msync shm pages) at once,
                                then signals, waits and new objects: with every page mapped (failed 0),
                                again with VMMATE_MSYNC_POISON_STACK=1 (lane hangs: an uninitialised map hint
                                failed whole pages; failed 0), with VMMATE_MSYNC_START_IDX=200000 (
                                ntdll's 128-slot initial page table capped record indexes at 131,072; a record
                                past it faulted every wait on it, CreateProcess 998; failed 0)
                                and with VMMATE_MSYNC_FAIL_MAP=7 in the wineserver (every 7th new page
                                fails: some creates fail with ERROR_NOT_ENOUGH_MEMORY, the server lives on)
  exitsignal (exitsignal.exe, exitsignalx64.exe, exitsignal32.exe; tests/engine/exitsignal.c) avoid signalling
                                a process that is exiting: exit codes, TerminateProcess on busy, suspended, self
                                and debugged children, overlapped I/O in ExitProcess detach, ExitThread with a
                                live sibling thread, and SuspendThread/ResumeThread on a live child. These cases
                                only guard against regressions (they pass without patch arm64ec/0097 too), so the
                                probe also fails when the wineserver was built without that patch
  exitstress (exitstress.exe, exitstressx64.exe, exitstress32.exe) patch 0068 (early K6): a child whose threads wait on
                                K3 and server objects, sleep, sleep alertably, own a mutex and keep
                                calling ExitThread while the main thread calls ExitProcess, run
                                VMMATE_EXITSTRESS_RUNS times (default 100): every child exits with its
                                code in time, no new crash report in ~/Library/Logs/DiagnosticReports
  apcinit (apcinitx64.exe, apcinit32.exe) map sections into starting children: none dies, no map hangs
  x64_smc (x64_smc.exe, x64_smcx64.exe, x64_smc32.exe) the x86 emulator's self-modifying-code tracking
                                (F-389b): code rewritten in place
                                with x64 stores, native memcpy, from another thread, many times, next to data;
                                after a commit of the same pages, after MEM_RESET + commit (V8's pooled code
                                pages), after another process's commit (VirtualAllocEx from the native arm64
                                x64_smc.exe, while a thread spinning in generated code rewrites the page; engine
                                lane patch emu-12's host hook), with full-range FlushInstructionCache calls, while
                                another thread VirtualProtects the page in a loop (emu-12b's filter), and with
                                recv / overlapped recv / pipe ReadFile / ReadProcessMemory into the code's host page.
                                Every line "ok", exit 0 (the native x64_smc.exe only serves as the helper)
  livectx (livectxx64.exe, livectx32.exe) Get/SetThreadContext of a running x86 thread report the IP set
  fundv (fundprobe_x64.exe, fundprobe_x86.exe; tests/engine/fundprobe.c): the Windows/x86 vs macOS
                                fundamentals matrix (litmus SB/MP/LB/IRIW, LOCK atomicity at any alignment,
                                page size and granularity, faults, MXCSR/x87 modes, timers, file locks). Every FVCHK
                                FAIL whose key (or <side>:key) is in FUNDV_KNOWN counts as KNOWN; opt-in (--only fundv)
  x87cw (x87cwx64.exe, x87cw32.exe) GetThreadContext reports a running x86 thread's x87 control word
  x87mf (x87mfx64.exe, x87mf32.exe; tests/engine/x87_mf.c): an inexact fldl/fsqrt/fstpl raises nothing
                                under the default control word 0x27f on a fresh thread, after an exception the
                                thread continued from and after Get/SetThreadContext, and exactly one
                                STATUS_FLOAT_INEXACT_RESULT with the precision mask cleared (Wukong)
  fpx (fpxx64.exe, fpx32.exe; fpx.exe on an x86-64 engine; tests/engine/fpx_engine.c) (audit D4 M6):
                                unmasked x86 floating-point exceptions as a Windows program sees them (what an old
                                Delphi run-time does: _controlfp_s unmasks invalid, zero-divide and overflow; #XM from SSE,
                                #MF from x87), x64 and i386: the exception record (code, address, parameters), the CONTEXT
                                (MXCSR, x87 status/control, FIP, ST0, TOP), continuing after the handler clears the flags,
                                and the masked and precision/denormal-masked cases. Runs with VMMATE_X86_FP_EXCEPTIONS=1
                                twice per side: default (MXCSR.DE is a documented approximation of generated code, so only
                                "FAIL unmasked3.sse.denormal.mxcsr_sticky_flags got 0x0 want 0x2" is XFAIL; any other FAIL
                                or XDIFF is FAIL) and VMMATE_X86_EXACT_DE=1 (everything must pass, no exception allowed)
  suspstart (suspstart.exe, suspstartx64.exe, suspstart32.exe; suspstartec.exe only as a child) games-steam.md finding 1:
                                Steam's way of starting a game. Each parent side creates every child side
                                suspended, round-trips its context (Get/SetThreadContext, Wow64 for i386) and
                                resumes it: every child exits 0; an x64 thread's reported start state has the
                                return address and home space below StackBase, RSP = 8 mod 16, and it also
                                starts when an injector moves RIP to a `jmp` stub (x64 and ARM64EC children; tests/engine/suspstart.c)
  lowimage (lowimagex64.exe, native arm64 engines) K7e (docs/designs/k7e-two-stage-loader.md): an x64 program
                                linked at 0x100000000 without relocations (Free Pascal / Lazarus: PeaZip) runs at
                                its base with VMMATE_NT_ON=low_image (the stage-2 loader); without the switch it
                                cannot start (c0000018), reported as INFO, not counted
  fpcunwind (fpcunwind.exe on x86_64 engines, fpcunwindx64.exe on ARM64EC) lane ecunwind (patches-arm64ec 0027):
                                a Free Pascal style local unwind, RtlUnwindEx(frame, label, NULL, 0x5a5a, ctx) with
                                the CONTEXT 0x50 bytes past its own frame (fpc_local_unwind): the target frame's
                                locals, rbx, saved rbp and return address survive, the target's unwind handler
                                runs once with EXCEPTION_TARGET_UNWIND, rax = 0x5a5a; a write
                                into those bytes by an intermediate frame's unwind handler survives (RtlUnwindEx
                                copies back only the unwound registers); "fpcunwind: OK", exit 0
  lifeterm (lifebench.exe, lifebenchx64.exe, lifebench32.exe; tests/engine/lifebench.c) K8a lifetime: thread
                                create/exit and TerminateThread of threads created suspended, every result
                                checked (no CreateThread failure, exit codes); no "nested exception on signal
                                stack" (SIGQUIT before the thread's syscall frame took the user-mode abort through
                                NULL) and at most 30 host threads left once the loop is done (a thread killed
                                before the server read its init_thread waited for its reply for ever); K8b
                                review: heldseq/heldx (suspend/resume counts of a thread created suspended
                                through a second handle or from another process before its first resume; a
                                thread left suspended fails its wait); termnow (F2: a thread killed right after
                                NtCreateThreadEx never runs its entry; K8c: one killed inside an ntdll unix lock,
                                fd_cache_mutex in its start, no longer leaves it held: the next NtClose hung, ref1
                                too; "zombies 0" and the run must end); K8d: flkill (a thread whose system call
                                faulted on its buffer inside dir_mutex still dies on TerminateThread and the lock
                                is free: k8c2 kept it running, ref1 hung the next listing), exitlock (ExitProcess
                                of a child whose threads hold ntdll locks or have kills deferred: ends with its code);
                                Rustkill (a thread killed inside vmmate-nt's dispatcher lock, widened by
                                VMMATE_TEST_LOCK_SLEEP_US=100, no longer leaves it held: the next SetEvent/wait
                                of another thread completes)
  lifestall (lifebench*.exe, as lifeterm) K8a: every TerminateThread victim stalls 2 s after queueing its TEB
                                (VMMATE_TEST_ABORT_STALL_MS, a stand-in for a slow pthread_exit): 200 term ops
                                finish within 60 s (the TEB reaper skips a victim whose host thread still runs
                                instead of joining it, which held every later CreateThread for the stall); then
                                `lifebench badstart`: a thread with start address 1 killed before it ran, the
                                main thread's ExitThread ends the process (exit 0 within 60 s; a smoke check: the
                                old start == 1 mark only skipped ntdll's thread count, and the wineserver still
                                ends a process whose last thread is gone)
  k3sync (k3sync.exe, k3sync32.exe) patch 0064 (own runtime K3, docs/designs/k3-sync.md): events,
                                semaphores, mutexes (abandonment), wait-any/all, mixed waits with server
                                objects, handles (duplicate, protect), overlapped I/O on a local event,
                                APCs and alertable waits, waitable timers (periodic, with an APC), the
                                threadpool: result lines identical with vmmate-nt's objects, with
                                VMMATE_NT_SYNC=0 and with VMMATE_NT=0; the counters show K3 served the
                                calls; "time ..." lines are the benchmarks of each mode, 64-bit and WoW64
  faultrules (faultrules.exe, ...x64, ...32) own runtime K6 (docs/designs/k6-threads-signals.md, patch arm64ec
                                0014): access-violation kinds and addresses, guard pages, write watches, and on
                                aarch64 execute faults, W^X flips, BRK immediates and mrs CurrentEL give the same
                                result lines with Wine's fault rules, vmmate-nt's (VMMATE_NT_FAULT=1) and both
                                compared (verify: 0 "fault rule mismatch" lines); "time" lines per fault path
  ntdisp (ntdisp.exe, ntdisp32.exe) patch 0059 (the vmmate-nt dispatcher, own runtime K1): the system
                                calls vmmate-nt serves in Rust (NtQueryPerformanceCounter, NtQuerySystemTime,
                                NtYieldExecution) give identical results (statuses incl. faults on bad
                                pointers, frequency, monotonicity, threads) served by Rust, by Wine
                                (VMMATE_NT=0), through the Rust entry's forced fallback, verified against
                                Wine (0 differences), counting every call (counters match the calls) and
                                traced (records present); prints ns per call per mode (fall-through cost)
  handles (handles.exe, handles32.exe) patch 0065 (the handle table, own runtime K2): closes queued in process
                                and descriptors sent with opens give identical results to Wine's paths
                                (VMMATE_NT_OBJ=0): close then exclusive reopen, double/bogus closes, value
                                reuse, protect-from-close, delete-on-close, a delete pending on another handle,
                                duplicates (also close-source with less access), pipe EOF, directories,
                                NtQueryObject, inheritance, a handle closed from another process and its value
                                reused, threads, 500 files; also with closes off, the push off and in verify
                                mode (0 differences); the default run must queue closes and receive descriptors;
                                prints us per file operation and per duplicate+close, Wine vs K2
  fileio (fileio.exe, fileio32.exe) patch 0070 (file I/O in the process, K4): directory listings of
                                own directories kept in the process and the hidden bit from the descriptor
                                cache give Wine's results: listings after creates, deletes, renames and another
                                process's create, per-handle snapshots shared by duplicates, restart with a
                                mask, hidden/dot files incl. a rename through the handle, 300 create+find;
                                run in default state (in-process file group off, counters 0), with
                                VMMATE_NT_ON=file_inproc (k4, K2 off, verify, and all eight names off by name)
                                and with VMMATE_NT_FILE=0
  sections (sections.exe, sectionsx64.exe, sections32.exe) patches 0071/0077 (sections in the process, K5):
                                SEC_RESERVE sections' committed pages kept in a bitmap shared through the
                                section's file give Wine's answers: commits through one view seen by every
                                view (another offset, a child process, after a remap), region walks, refused
                                commits, an 8 GiB reservation; with the SECTION family on, off, the local
                                answers off (the server answers from the bitmap) and in verify mode.
                                Lane patch 0002 (K5.6a): unnamed read-only data sections of files made in
                                the process (no truncation or delete of a mapped file).
                                Patch 0081 (K5.4b-e): unnamed image sections of files opened without writers
                                are created in the process (queried, duplicated, mapped, named, at one map
                                address with a child, the file held against writers, created and closed in a
                                loop); verify mode compares every whole answer with the server's
  uhandles (uhandles.exe, uhandlesx64.exe, uhandles32.exe) patch 0110: icon handles from a per-process pool,
                                kept frees of user handles, GetCursor from shared memory: destroyed icons, menus and
                                accelerator tables invalid at once in the thread, another thread and another process;
                                2,000 icons in bulk, 4 threads making icons at once, GetCursor after SetCursor; with
                                the pool and the kept requests on and off
  dirapc (dirapc.exe, dirapcx64.exe, dirapc32.exe) patch 0128: a child lists its own directory in a
                                loop while its parent maps and unmaps a view into it 3,000 times (system APCs
                                that close a handle): no deadlock, run in default state (listing cache off) and
                                with VMMATE_NT_ON=file_inproc (patch 0070's dir_mutex held)
  kapcstress (kapcstress.exe, kapcstressx64.exe, kapcstress32.exe) K6e (engine patch arm64ec/0023): a parent maps views into, and
                                allocates memory in, a child whose threads are all busy in host-allocating system calls,
                                and suspends them in turn, for 15 s with the census switches (+syscall, request log) that
                                make each call format with snprintf: system APCs never run on top of an interrupted
                                malloc/free/snprintf (the old engine aborted: recursive os_unfair_lock)
  kapcinject (kapcinject.exe, kapcinjectx64.exe, kapcinject32.exe) K6f (engine patch arm64ec/0023): an injector's remote
                                calls on a suspended target (created suspended; then its only thread suspended at
                                random points in host-allocating system calls): VirtualAllocEx, Write/ReadProcessMemory,
                                VirtualProtectEx, a mapped view, DuplicateHandle, CreateRemoteThread before ResumeThread
                                are all answered (K6e's hold alone left them waiting for the resume: a hang)
  kapcunix (kapcunix.exe, kapcunixx64.exe, kapcunix32.exe) K6h (engine patch arm64ec/0023): remote calls (VirtualAllocEx,
                                VirtualQueryEx, a mapped view, CreateRemoteThread, ...) into a child whose first thread
                                blocks for good while its second makes short system calls, as is and with
                                VMMATE_NT_KAPC=all (the first thread defers and its wait stands for a unix library's):
                                another thread answers (before K6h the APCs waited on the blocked thread: a hang);
                                K6i: also with the child's first thread winmm's MIDI notify thread, blocked in
                                winecoreaudio.so's pthread_cond_wait (a real unix-library wait); every call within 1 s
  wmtrims (wmtrims.exe, wmtrimsx64.exe, wmtrims32.exe) patch 0129: RegisterClassEx of a class the process
                                has (same scope) and GetLayeredWindowAttributes of a window without WS_EX_LAYERED are
                                refused as the server refuses them; layered attributes after the style is set and dropped
  winlist (winlist.exe, winlistx64.exe, winlist32.exe) engine patch 0259: NtUserBuildHwndList and
                                FindWindowEx from a window not yet in the Z order (WM_NCCREATE) answer; the wineserver
                                spun forever on them before (d3d-under-Wine hang); SetWindowPos after such a
                                window keeps the parent's children list whole
  uhfull (uhfull.exe, uhfullx64.exe, uhfull32.exe) engine patch arm64ec 0063: a full USER
                                handle table (filled with menus) fails CreateWindowEx with ERROR_NOT_ENOUGH_MEMORY; the
                                wineserver keeps answering (it died at the first failing window before), and after the
                                menus are freed a window, UnregisterClass of an empty class and a child process work
  npipe (npipe.exe, npipex64.exe, npipe32.exe) NPIPE (patches-arm64ec 0069): stream, records, peek, flush, close,
                                cancel, overlapped and child-stdout pipes answer as Wine's server path, with the ring and
                                with VMMATE_NPIPE_INPROC=0; prints each side's ping-pong round trip and stream rate
  iocpfile (iocpfile.exe, iocpfilex64.exe, iocpfile32.exe) U4 and cring: overlapped regular-file reads
                                and writes on a completion port (small and pool-sized, many threads,
                                GetQueuedCompletionStatusEx, FIFO against posted markers, dup and closed
                                handles) pass by default, with VMMATE_NT_OFF=io_post and =cring; io.post_local
                                > 0 by default and 0 with either off
  cancelio (cancelio.exe, canceliox64.exe, cancelio32.exe) patch 0092: NtCancelIoFile / CancelIo runs no
                                user APC (returns success, the request's IOSB already cancelled, its
                                completion only in a later alertable wait; 100 cancels, NtCancelIoFileEx as a guard) and a path
                                through a file is STATUS_OBJECT_PATH_NOT_FOUND for opens, queries and
                                creates in any spelling (a missing name in a directory stays NAME_NOT_FOUND)

  sleeppace (sleeppace.exe, sleeppacex64.exe, sleeppace32.exe) perf-v1: Sleep(n) within n..n+2 ms and
                                timeGetTime in 1 ms steps after timeBeginPeriod(1) (games' frame limiters)
  yieldlat (yieldlat.exe, yieldlatx64.exe, yieldlat32.exe): SwitchToThread and Sleep(0) return at once
                                (p50 < 10 us) when no other thread of the process is ready; counted with
                                VMMATE_NT_YIELD_PARK=0, the default arm known-open (strict with
                                VMMATE_YIELDLAT_STRICT=1); not counted at load >= 4
  pecores (pecores.exe, pecoresx64.exe, pecores32.exe) (VMMATE_NT_ON=pecores): per-core
                                EfficiencyClass (hw.perflevel counts), one L2 per cluster, CPU sets agree, a
                                fast-CPU-set thread runs on P cores; switched off: every class 0 (Wine's tables);
                                pecores-qos: HIGHEST out-works NORMAL, and a slow CPU set still lowers a HIGHEST
                                thread (legacy arm VMMATE_NT_OFF=peprio: it cannot)
  hitcache (hitcache.exe, hitcachex64.exe, hitcache32.exe) (VMMATE_NT_ON=msgq,hitcache): the
                                thread's own SetWindowPos/ShowWindow/SetWindowLong and Z-order changes are seen by
                                its next WindowFromPoint, another thread's window and its destruction too; off, on and
                                verify (VMMATE_NT_VERIFY=hitcache: no difference logged), and the cache serves the bench
  msgqattach (msgqattach.exe, msgqattachx64.exe, msgqattach32.exe; hitcache*.exe, afdprobe*.exe) the
                                check.sh gate: on the engine's defaults (no VMMATE_NT_ON/OFF) posts between two threads
                                land in the process (msgq.post > 0, no msgq.post_noarea), hit tests come from the hit-test
                                cache (hit.hit > 0) and empty non-blocking receives are answered in the process
                                (afd.fast_eagain > 0)
  msgqshared (msgqattach.exe ...) a server started with VMMATE_NT_OFF=msgq, alone or with VMMATE_NT_ON=msgq (diff-fuzz's
                                old oracle arm), takes every post (msgq.post 0): OFF is an absolute kill on the server
  cputopo (cputopo.exe, cputopox64.exe, cputopo32.exe) (VMMATE_CPU_TOPO=trace / 0): GLPI classes and L2
                                clusters, CPU sets agree, CPUID hybrid bit and leaf 0x1A per CPU (x86 sides), E-core
                                affinity and EcoQoS set on workers by their creator lower a HIGHEST group below
                                NORMAL (off: they cannot); stderr keeps ntdll's per-thread QoS log
  dmpath (dmpath.exe, dmpathx64.exe, dmpath32.exe) engine patch 0198 (perf-v1 lane patch 0002): 40 DirectMusic audio paths
                                created and released in < 400 ms (they share the synth port), 40 alternating
                                mono/stereo ones too, and AddPort(NULL) after AssignPChannelBlock gives
                                PChannels 0-15 back to a default port

Usage: scripts/engine-probes.py --selftest   (the tzcache probe's zone choice and DST rules, no engine)
       VMMATE_WINE_APP=<Wine.app> scripts/engine-probes.py [--base NAME] [--only gs_teb,faces,regfonts,tzcache,spawn,reloc,theme,volinfo,vfs,fontindex,scrollpaint,timeres,regread,regstress,wmread,...]
       (default base: win64-ref1; VMMATE_GATE_ENGINE and VMMATE_GATE_BASE name another engine and base
       under ~/.vmmate, for a gate whose engine is not installed as the reference engine yet)
Exit 0 only if every probe not marked known-open gave its expected result. The environment is always destroyed.
"""
import calendar
import contextlib
import json
import os
import plistlib
import re
import select
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import compat  # noqa: E402
import unitrun  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SRC = os.path.join(ROOT, "tests", "engine")
# The controller's home (its font caches live there): VMMATE_HOME or ~/.vmmate.
VMM_HOME = os.path.expanduser(os.environ.get("VMMATE_HOME") or "~/.vmmate")
CC = "x86_64-w64-mingw32-gcc"
# The engine's PE sides, set from its manifest by main(): (file suffix, compiler, extra flags).
# A Rosetta engine runs 64-bit ("") and WoW64 ("32") probes. A native arm64 engine ("arch":
# "arm64", docs/designs/arm64-wine.md) runs aarch64 probes ("", the pinned llvm-mingw), plus the
# emulated x86-64 ("x64", ARM64EC engines) and WoW64 i386 ("32") builds when its pe_archs has
# arm64ec / i386: the same mingw-w64 gcc binaries as on the Rosetta engines (llvm-mingw's
# clang when gcc is missing), so every engine patch is probed through each side.
ARCH = "x86_64"
PE_ARCHS = ()  # the engine manifest's pe_archs (set_arch)
SIDES = [("", "x86_64-w64-mingw32-gcc", []), ("32", "i686-w64-mingw32-gcc", [])]
BITS = tuple(sfx for sfx, _, _ in SIDES)
OUT = ""  # the build directory (build() sets it)
# 64K sections like Wine's own modules: one 16K host page of a 4K-aligned image cannot be both
# writable and executable.
A64_LDFLAGS = ["-Wl,--section-alignment,0x10000", "-D_WIN32_WINNT=0x0a00"]  # + mingw-w64 gcc's default Windows version


def variants(base):
    """The probe executables built for this engine, one per PE side: base (the engine's own
    64-bit architecture), basex64 (emulated x86-64 on native arm64) and base32 (WoW64)."""
    return [base + b for b in BITS]


def mingw_gcc(name):
    """A mingw-w64 gcc by name: PATH first, then Homebrew's prefix (the queue runner's PATH has no
    /opt/homebrew/bin, so the x64 and i386 sides fell back to clang and volinfo.c stopped the build)."""
    return shutil.which(name) or shutil.which(name, path="/opt/homebrew/bin")


def set_arch(arch, pe_archs=()):
    global ARCH, BITS, CC, PE_ARCHS, SIDES
    ARCH = arch
    PE_ARCHS = tuple(pe_archs)
    if arch == "arm64":
        tc = subprocess.run([os.path.join(ROOT, "engine", "install-llvm-mingw.sh"), "--verify"],
                            capture_output=True, text=True)
        if tc.returncode:
            sys.exit(tc.stderr.strip())
        mingw = tc.stdout.strip()
        CC = os.path.join(mingw, "aarch64-w64-mingw32-clang")
        SIDES = [("", CC, A64_LDFLAGS)]
        for want, sfx, gcc, clang in (("arm64ec", "x64", "x86_64-w64-mingw32-gcc", "x86_64-w64-mingw32-clang"),
                                      ("i386", "32", "i686-w64-mingw32-gcc", "i686-w64-mingw32-clang")):
            if want in pe_archs:
                cc = mingw_gcc(gcc)
                # llvm-mingw's clang defaults to an older Windows version than mingw-w64 gcc (FILE_ID_INFO and
                # friends need 0x0a00), so the fallback gets gcc's default explicitly
                SIDES.append((sfx, cc, []) if cc else (sfx, os.path.join(mingw, clang), ["-D_WIN32_WINNT=0x0a00"]))
        BITS = tuple(sfx for sfx, _, _ in SIDES)


def cc(compiler, *args):
    """One compile for the engine's own 64-bit architecture (CC)."""
    extra = A64_LDFLAGS if ARCH == "arm64" else []
    subprocess.run([compiler, *args, *extra], check=True)


def cc_sides(name, src, *args, flags=("-O1",)):
    """<name><suffix>.exe from tests/engine/<src> for every PE side of the engine."""
    for sfx, compiler, extra in SIDES:
        subprocess.run([compiler, *flags, "-o", os.path.join(OUT, f"{name}{sfx}.exe"), os.path.join(SRC, src),
                        *args, *extra], check=True)

# (exe, args, expected exit code, known-open reason or None)
ROSETTA_FUSED_FAULT = "known-open: Rosetta 2 cannot deliver a fault inside a fused push group"
PROBES = [
    ("gs_teb.exe", [], 1, None),
    ("gs_teb.exe", ["C:\\msys-2.0.dll"], 0, None),
    ("gs_teb.exe", ["C:\\Qt6Core.dll"], 0, None),
    ("gs_suspend.exe", [], 0, None),
    ("gs_suspend.exe", ["C:\\msys-2.0.dll"], 0, None),
    ("stack_guard_push.exe", ["0x8"], 0, None),
    ("stack_guard_push.exe", ["0x40"], 0, None),
    ("stack_guard_push.exe", ["0x10"], 0, ROSETTA_FUSED_FAULT),
    ("stack_guard_push.exe", ["0x28"], 0, ROSETTA_FUSED_FAULT),
    ("ntmem.exe", [], 0, None),
]
PROBES_ARM64 = [
    ("arm64_hello.exe", [], 0, None),
    ("arm64_x18.exe", [], 0, None),
    ("ntmem.exe", [], 0, None),
]
TIMEOUT = {"stack_guard_push.exe": 30}
# Every name --only takes: the PE probes above (exe without .exe) and each probe main() runs on "<name>" in only.
# An unknown name exits 2 before anything starts; scripts/test-engine-probes.py keeps this list equal to main().
ONLY_NAMES = frozenset({e.removesuffix(".exe") for e, *_ in PROBES + PROBES_ARM64}) | frozenset((
    "apcinit", "audioinit", "cancelio", "capdev", "cputopo", "cvwakeall", "debuggee", "dirapc", "dmpath",
    "evrecycle", "exitsignal", "exitstress", "faces", "faithful", "fundv", "faultrules", "fileio", "fileshare", "fontindex", "fpcunwind", "fpx",
    "fsnotify", "handles", "hitcache", "hostleak", "hostleak-confined", "hostleak-egress", "hostpipe", "httpfull",
    "ifchange", "imgtail", "instsetup", "iocpfile", "k3sync", "kapcinject", "kapcstress", "kapcunix", "lifestall", "lifeterm",
    "livectx", "lowimage", "lsusholds", "mcast6", "msgqattach", "msgqshared", "msyncmap", "ndllperf", "npipe", "ntdisp", "ntmem",
    "pecores", "regfonts", "regread", "regstress", "reloc", "reparse0", "scrollpaint", "sections", "sendbuf",
    "sendexit", "sleeppace", "spawn", "stdinwake", "suspack", "suspstart", "suspwait", "svcstart", "tckeyenv", "theme",
    "timeres", "tpidle", "tppost", "tzcache", "uhandles", "uhfull", "vfs", "vfwenum", "volinfo", "winlist", "wmread", "wmstress", "wmtrims",
    "x64_smc", "x86atomics", "x86faults", "x86smc", "x86suspend", "x87cw", "x87mf", "yieldlat"
))
OPT_IN_NAMES = frozenset(("tpidle", "tppost", "faithful", "fundv"))
ROW_TAGS = ("PASS", "FAIL", "XFAIL", "XPASS", "SKIP")
ROW_RE = re.compile(r"^(PASS|FAIL|XFAIL|XPASS|SKIP)(?:\s+(.*))?$")


def default_probes(arch=None):
    """The probe names selected when --only is not given."""
    arch = ARCH if arch is None else arch
    table = PROBES_ARM64 if arch == "arm64" else PROBES
    other = PROBES if arch == "arm64" else PROBES_ARM64
    table_names = list(dict.fromkeys(e.removesuffix(".exe") for e, *_ in table))
    other_only = {e.removesuffix(".exe") for e, *_ in other} - set(table_names)
    return table_names + sorted(ONLY_NAMES - set(table_names) - other_only - OPT_IN_NAMES)


def lacks(line):
    """A feature left no trace: FAIL on arm64 (every native engine builds the whole series)
    unless VMMATE_PROBES_OLD_ENGINE=1, SKIP on x86_64 or with that variable set."""
    if ARCH == "arm64" and os.environ.get("VMMATE_PROBES_OLD_ENGINE") != "1":
        print(f"FAIL  {line} (VMMATE_PROBES_OLD_ENGINE=1 skips it on an older engine)")
        return 1
    print(f"SKIP  {line}")
    return 0


def unbuilt(probe, exe):
    """A probe executable that was not built fails instead of skipping."""
    print(f"FAIL  {probe} {exe}.exe: not built")
    return 1


class RunSummary:
    """Counts PASS/FAIL/XFAIL/XPASS/SKIP rows printed on stdout, per probe and overall."""

    def __init__(self, selected, only=False):
        self.selected = list(dict.fromkeys(selected))
        self.only = bool(only)
        self.counts = {t: 0 for t in ROW_TAGS}
        self.skipped = []
        self._by_probe = {p: {t: 0 for t in ROW_TAGS} for p in self.selected}
        self._current = None
        self._buf = ""

    def record_line(self, line):
        m = ROW_RE.match(line.rstrip("\r"))
        if not m:
            return
        tag, rest = m.group(1), (m.group(2) or "").strip()
        self.counts[tag] += 1
        if tag == "SKIP":
            self.skipped.append(rest)
        if self._current is not None:
            self._by_probe.setdefault(self._current, {t: 0 for t in ROW_TAGS})[tag] += 1

    def _flush_buf(self):
        if self._buf:
            self.record_line(self._buf)
            self._buf = ""

    @contextlib.contextmanager
    def capture(self):
        orig = sys.stdout
        summary = self

        class _Tee:
            def write(self, s):
                n = orig.write(s)
                summary._buf += s
                while "\n" in summary._buf:
                    line, summary._buf = summary._buf.split("\n", 1)
                    summary.record_line(line)
                return n

            def flush(self):
                orig.flush()

            def __getattr__(self, name):
                return getattr(orig, name)

        sys.stdout = _Tee()
        try:
            yield self
        finally:
            self._flush_buf()
            sys.stdout = orig

    @contextlib.contextmanager
    def probe(self, name):
        self._flush_buf()
        prev = self._current
        self._current = name
        try:
            yield
        finally:
            self._flush_buf()
            self._current = prev

    def no_result(self):
        return [p for p in self.selected if sum(self._by_probe.get(p, {}).values()) == 0]

    def skip_only(self):
        out = []
        for p in self.selected:
            c = self._by_probe.get(p, {})
            if c.get("SKIP", 0) > 0 and sum(c.get(t, 0) for t in ("PASS", "FAIL", "XFAIL", "XPASS")) == 0:
                out.append(p)
        return out

    def exit_code(self, failures=0):
        if failures or self.counts["FAIL"] or self.no_result():
            return 1
        if self.only and self.skip_only():
            return 3
        return 0

    def print_report(self, incomplete=False, file=None):
        out = sys.stdout if file is None else file
        c = self.counts
        tail = " (INCOMPLETE)" if incomplete else ""
        print(
            f"engine-probes: {c['PASS']} PASS, {c['FAIL']} FAIL, {c['XFAIL']} XFAIL, "
            f"{c['XPASS']} XPASS, {c['SKIP']} SKIP{tail}",
            file=out,
        )
        for text in self.skipped:
            print(f"skipped: {text}", file=out)
        missing = self.no_result()
        if missing:
            print("no result: " + ", ".join(missing), file=out)


def build(out):
    global OUT
    OUT = out
    if ARCH == "arm64":
        # %gs/x86 probes have no arm64 meaning; the arm64 ones need no C runtime (kernel32 only).
        cc(CC, "-O1", "-o", os.path.join(out, "ntmem.exe"), os.path.join(SRC, "ntmem.c"))
        for name in ("arm64_hello", "arm64_x18"):
            cc(CC, "-O2", "-nostdlib", "-Wl,-e,entry", "-o", os.path.join(out, name + ".exe"),
               os.path.join(SRC, name + ".c"), "-lkernel32")
    else:
        for name in ("gs_teb", "gs_suspend", "stack_guard_push", "ntmem"):
            cc(CC, "-O1", "-o", os.path.join(out, name + ".exe"), os.path.join(SRC, name + ".c"))
    cc(CC, "-O1", "-o", os.path.join(out, "faces.exe"), os.path.join(SRC, "faces.c"), "-lgdi32")
    cc_sides("tz", "tz.c")
    cc_sides("spawn", "spawn.c")
    cc_sides("volinfo", "volinfo.c", "-lntdll")
    cc_sides("vfs", "vfs.c", "-lntdll", flags=("-municode", "-O1"))
    cc_sides("timeres", "timeres.c", "-lws2_32", "-lwinmm", "-lntdll")
    cc_sides("sleeppace", "sleeppace.c", "-lwinmm")
    cc_sides("yieldlat", "yieldlat.c")
    cc_sides("pecores", "pecores.c")
    cc_sides("hitcache", "hitcache.c", "-luser32")
    cc_sides("msgqattach", "msgqattach.c", "-luser32")
    # afdprobe: one side's compile error must cost only the afdfast check (msgqattach reports "afdprobe did not build"),
    # never every probe of this run
    for sfx, compiler, extra in SIDES:
        r = subprocess.run([compiler, "-O2", "-o", os.path.join(OUT, f"afdprobe{sfx}.exe"), os.path.join(SRC, "afdprobe.c"),
                            "-lws2_32", *extra], capture_output=True, text=True)
        if r.returncode:
            print(f"WARN  afdprobe{sfx}.exe did not build: {r.stderr.strip()[-300:]}")
    cc_sides("cputopo", "cputopo.c")
    cc_sides("dmpath", "dmpath.c", "-lole32", "-ldxguid", "-luuid")
    cc_sides("regread", "regread.c", "-lntdll", "-ladvapi32", flags=("-O1", "-municode"))
    cc_sides("regstress", "regstress.c", "-lntdll", "-ladvapi32", flags=("-O1", "-municode"))
    cc_sides("theme", "theme.c", "-luxtheme", "-lgdi32")
    cc_sides("fontenum", "fontenum.c", "-lgdi32")
    cc_sides("scrollpaint", "scrollpaint.c", "-lgdi32", "-luser32")
    for dll in ("msys-2.0.dll", "Qt6Core.dll") if ARCH != "arm64" else ():
        cc(CC, "-shared", "-o", os.path.join(out, dll), os.path.join(SRC, "msys_standin.c"))
    # reloc: a DLL with 40k relocations over ~80 (64-bit) / ~40 (32-bit) pages, built here
    with open(os.path.join(out, "relocbig.c"), "w") as f:
        n = 20000
        f.write("#include <windows.h>\nint v[64];\n")
        f.write("void *const ro[%d] = {%s};\n" % (n, ",".join("&v[%d]" % (i % 64) for i in range(n))))
        f.write("void *rw[%d] = {%s};\n" % (n, ",".join("&v[%d]" % ((i * 7) % 64) for i in range(n))))
        f.write("BOOL WINAPI DllMain(HINSTANCE h, DWORD r, void *p) { return TRUE; }\n")
        f.write("__declspec(dllexport) void *relocbig_get(int i) { return i & 1 ? ro[i] : rw[i]; }\n")
    cc_sides("evrecycle", "evrecycle.c", "-lws2_32")
    cc_sides("reparse0", "reparse0.c")
    cc_sides("imgtail", "imgtail.c", "-lntdll")
    cc_sides("stdinwake", "stdinwake.c")
    cc_sides("msyncmap", "msyncmap.c")
    cc_sides("fsnotify", "fsnotify.c")
    cc_sides("hostpipe", "hostpipe.c", "-lws2_32")
    cc_sides("httpfull", "httpfull.c", "-lws2_32")
    cc_sides("sendbuf", "sendbuf.c", "-lws2_32")
    cc_sides("hostleak", "hostleak.c", "-lws2_32", "-liphlpapi")
    cc_sides("tckeyenv", "tckeyenv.c")
    cc_sides("capdev", "capdev.c", "-lole32", "-lwinmm", "-luuid")
    cc_sides("audioinit", "audioinit.c", "-lole32", "-luuid")
    cc_sides("ifchange", "ifchange.c", "-lws2_32")
    cc_sides("mcast6", "mcast6.c", "-lws2_32")
    cc_sides("vfwenum", "vfwenum.c", "-lmsvfw32")
    cc_sides("sendexit", "sendexit.c", "-lws2_32")
    cc_sides("exitsignal", "exitsignal.c")
    cc_sides("exitstress", "exitstress.c")
    cc_sides("ndllbench", "ndll_bench.c", flags=("-O2",))
    cc_sides("ndllcrt", "ndll_crt.c", flags=("-O2", "-Wno-format"))
    cc_sides("k3sync", "k3sync.c", "-lws2_32")
    cc_sides("faultrules", "faultrules.c", "-lntdll")
    cc_sides("x87cw", "x87_cw_context.c")
    # fpx (X86-ABI-3): x86 inline assembly, so only the x86-64 and i386 sides (the native arm64 side is skipped); the
    # i386 side needs -msse2 for the SSE cases
    for sfx, compiler, extra in SIDES:
        arch = os.path.basename(compiler).split("-")[0]
        if arch in ("x86_64", "i686"):
            subprocess.run([compiler, "-O1", *(("-msse2",) if arch == "i686" else ()), "-o",
                            os.path.join(OUT, f"fpx{sfx}.exe"), os.path.join(SRC, "fpx_engine.c"), *extra], check=True)
    # x87mf: x86 inline assembly, so only the x86-64 and i386 sides
    for sfx, compiler, extra in SIDES:
        if os.path.basename(compiler).split("-")[0] in ("x86_64", "i686"):
            subprocess.run([compiler, "-O1", "-o", os.path.join(OUT, f"x87mf{sfx}.exe"), os.path.join(SRC, "x87_mf.c"),
                            *extra], check=True)
            # x87uw (G1 X87-CTX): C++ for a catch's RtlUnwindEx; static, so no libstdc++/libc++ DLL is needed
            cxx = re.sub(r"(gcc|clang)$", lambda m: "g++" if m.group(1) == "gcc" else "clang++", compiler)
            if shutil.which(cxx) or os.path.exists(cxx):
                subprocess.run([cxx, "-O1", "-static", "-o", os.path.join(OUT, f"x87uw{sfx}.exe"),
                                os.path.join(SRC, "x87_unwind.cpp"), *extra], check=True)
    cc_sides("livectx", "live_context.c")
    cc_sides("suspstart", "suspstart.c")
    # fpcunwind (lane ecunwind): x86-64 assembly, so only the x86-64 sides (the engine's own on Rosetta
    # engines, the emulated "x64" side on ARM64EC engines)
    for sfx, compiler, extra in SIDES:
        if os.path.basename(compiler).startswith("x86_64-"):
            subprocess.run([compiler, "-O1", "-o", os.path.join(OUT, f"fpcunwind{sfx}.exe"),
                            os.path.join(SRC, "fpcunwind.c"), *extra], check=True)
    # lowimage (K7e): x64 only (an arm64 PE cannot drop its relocations: lld refuses /dynamicbase:no)
    gcc = mingw_gcc("x86_64-w64-mingw32-gcc")
    if ARCH == "arm64" and "arm64ec" in PE_ARCHS and gcc:
        subprocess.run([gcc, "-O1", "-o", os.path.join(out, "lowimagex64.exe"),
                        os.path.join(SRC, "lowimage.c"), "-Wl,--image-base,0x100000000", "-Wl,--disable-dynamicbase",
                        "-Wl,--disable-reloc-section"], check=True)
    cc_sides("lifebench", "lifebench.c", flags=("-O1",))
    if ARCH == "arm64" and "arm64ec" in PE_ARCHS:  # and an ARM64EC child (the pinned llvm-mingw; only a child)
        subprocess.run([CC.replace("aarch64-w64-mingw32-clang", "arm64ec-w64-mingw32-clang"), "-O1",
                        "-o", os.path.join(out, "suspstartec.exe"), os.path.join(SRC, "suspstart.c"), *A64_LDFLAGS],
                       check=True)
    cc_sides("apcinit", "apc_init.c")
    cc_sides("x64_smc", "x64_smc.c", "-lws2_32")
    cc_sides("ntdisp", "ntdisp.c", "-lntdll", flags=("-O2",))
    cc_sides("handles", "handles.c", "-lntdll")
    cc_sides("fileio", "fileio.c", "-lntdll")
    cc_sides("fileshare", "fileshare.c", "-lntdll")
    cc_sides("cancelio", "cancelio.c", "-lntdll")
    cc_sides("iocpfile", "iocpfile.c")
    cc_sides("npipe", "npipe.c", "-lntdll")
    cc_sides("dirapc", "dirapc.c", "-lntdll")
    cc_sides("kapcstress", "kapcstress.c", "-lntdll")
    cc_sides("kapcinject", "kapcinject.c", "-lntdll")
    cc_sides("kapcunix", "kapcunix.c", "-lntdll", "-lwinmm")
    cc_sides("uhandles", "uhandles.c", "-luser32", "-lgdi32", "-limm32")
    cc_sides("wmtrims", "wmtrims.c", "-luser32")
    cc_sides("winlist", "winlist.c", "-luser32")
    cc_sides("uhfull", "uhfull.c", "-luser32")
    cc_sides("sections", "sections.c", "-lntdll", "-luser32")
    cc_sides("wmread", "wmread.c", "-luser32", "-lgdi32")
    # svcstart: x64 and i386 builds on every engine (the native WoW64 engine emulates both), plus
    # this engine's own 64-bit architecture
    if ARCH == "arm64":
        cc(CC, "-O1", "-municode", "-o", os.path.join(out, "svcstart.exe"), os.path.join(SRC, "svcstart.c"), "-ladvapi32")
    for gcc, exe in (("x86_64-w64-mingw32-gcc", "svcstart_x64.exe"), ("i686-w64-mingw32-gcc", "svcstart_x86.exe")):
        gcc = mingw_gcc(gcc)
        if gcc:
            subprocess.run([gcc, "-O1", "-municode", "-o", os.path.join(out, exe), os.path.join(SRC, "svcstart.c"),
                            "-ladvapi32"], check=True)
    # suspwait: every PE side (x64 and i386 emulated on the native WoW64 engine)
    cc_sides("suspwait", "suspwait.c")
    # suspack: SuspendThread returns once the target stopped (every PE side)
    cc_sides("suspack", "suspack.c")
    # instsetup: what installers ask the system (host machine, UserProgramFilesCommon, powershell)
    cc_sides("instsetup", "instsetup.c", "-lshell32", "-lole32", "-lpropsys")
    cc_sides("cvwakeall", "cvwakeall.c")
    cc_sides("tpidle", "tpidle.c")
    cc_sides("tppost", "tppost.c")
    # debuggee / x86faults / x86atomics: x64 and i386 builds on every engine (emulated on the
    # native WoW64 one)
    for name, src in (("debuggee", "x86_debuggee.c"), ("x86faults", "x86_faults.c"), ("x86atomics", "x86_atomics.c"),
                      ("x86suspend", "x86_suspend.c"), ("lsusholds", "lsus_holds.c"), ("x86smc", "x64_smc.c")):
        for gcc, arch in (("x86_64-w64-mingw32-gcc", "x64"), ("i686-w64-mingw32-gcc", "x86")):
            gcc = mingw_gcc(gcc)
            if gcc:
                subprocess.run([gcc, "-O1", "-o", os.path.join(out, f"{name}_{arch}.exe"), os.path.join(SRC, src),
                                "-lws2_32"], check=True)
    # faithful (x86-faithful lane, x86-avx.md §9 M5): x64 and i386 builds on every engine
    for gcc, arch in (("x86_64-w64-mingw32-gcc", "x64"), ("i686-w64-mingw32-gcc", "x86")):
        gcc = mingw_gcc(gcc)
        if gcc:
            subprocess.run([gcc, "-O1", "-o", os.path.join(out, f"faithful_{arch}.exe"),
                            os.path.join(ROOT, "tests", "probes", "faithful", "faithful.c")], check=True)
    # fundv: llvm-mingw clang only (fundprobe.c's __try/__finally unwind check needs -fms-extensions)
    tc = subprocess.run([os.path.join(ROOT, "engine", "install-llvm-mingw.sh"), "--verify"], capture_output=True, text=True)
    if not tc.returncode:
        for clang, arch, fl in (("x86_64-w64-mingw32-clang", "x64", ("-fms-extensions", "-fasync-exceptions")),
                                ("i686-w64-mingw32-clang", "x86", ("-msse2", "-mfpmath=sse"))):
            subprocess.run([os.path.join(tc.stdout.strip(), clang), "-O2", "-ffp-contract=off", *fl, "-o",
                            os.path.join(out, f"fundprobe_{arch}.exe"), os.path.join(SRC, "fundprobe.c"), "-ladvapi32",
                            "-lwinmm", "-luser32"], check=True)
    cc_sides("wmstress", "wmstress.c", "-luser32", "-lgdi32")
    cc_sides("reloc", "reloc.c", "-lntdll")
    for sfx, compiler, extra in SIDES:
        subprocess.run([compiler, "-O1", "-shared", "-o", os.path.join(out, f"relocbig{sfx}.dll"),
                        os.path.join(out, "relocbig.c"), *extra], check=True)


def face_cache():
    """The controller's newest host font face cache (made by env_create's spawner), if any."""
    d = os.path.join(VMM_HOME, "cache", "font-faces")
    files = [os.path.join(d, f) for f in os.listdir(d) if f.endswith(".faces")] if os.path.isdir(d) else []
    return max(files, key=os.path.getmtime) if files else None


def faces_probe(wine, run_env, drive_c):
    """faces.exe with and without the face cache: the outputs must be identical."""
    cache = face_cache()
    if not cache:
        print("SKIP  faces.exe: no host font face cache in <VMMATE_HOME>/cache/font-faces")
        return 0
    outs = []
    for label, extra in (("cache", {"VMMATE_FONT_FACES": cache}), ("no-cache", {})):
        out = os.path.join(drive_c, f"faces-{label}.txt")
        got = subprocess.run([wine, "C:\\faces.exe", f"C:\\faces-{label}.txt"], env={**run_env, **extra},
                             cwd=drive_c, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=300).returncode
        outs.append((got, open(out, "rb").read() if os.path.exists(out) else b""))
    lines = outs[0][1].count(b"\n")
    ok = outs[0][0] == 0 and outs[1][0] == 0 and lines > 100 and outs[0][1] == outs[1][1]
    print(f"{'PASS' if ok else 'FAIL'}  faces.exe with/without {os.path.basename(cache)}: {lines} lines, "
          f"{'identical' if outs[0][1] == outs[1][1] else 'DIFFERENT'} (exit {outs[0][0]}/{outs[1][0]})")
    # Damaged caches: a structural error must be refused as a whole (same faces as without a
    # cache); byte flips anywhere must never crash the process.
    data = open(cache, "rb").read()
    flipped = bytearray(data)
    for i in range(1, 257):
        pos = (i * 2654435761) % len(flipped)
        flipped[pos] ^= (i * 37) & 0xff or 1
    kind = bytearray(data)
    kind[20] = 7
    bad = 0
    for label, blob, same in (("truncated", data[: len(data) // 2], True), ("bad-kind", bytes(kind), True),
                              ("flipped", bytes(flipped), False)):
        path = os.path.join(drive_c, f"{label}.faces")
        open(path, "wb").write(blob)
        out = os.path.join(drive_c, f"faces-{label}.txt")
        got = subprocess.run([wine, "C:\\faces.exe", f"C:\\faces-{label}.txt"],
                             env={**run_env, "VMMATE_FONT_FACES": path}, cwd=drive_c,
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=300).returncode
        text = open(out, "rb").read() if os.path.exists(out) else b""
        good = got == 0 and (not same or text == outs[1][1])
        bad += not good
        print(f"{'PASS' if good else 'FAIL'}  faces.exe with a {label} cache: exit {got}"
              + (f", {'same faces' if text == outs[1][1] else 'DIFFERENT faces'}" if same else ""))
    return (not ok) + bad


SNAPSHOT = ["HKCU\\Software\\Wine\\Fonts", "/v", "Vmmate Registry Fonts"]
FONT_KEYS = ["HKLM\\Software\\Microsoft\\Windows NT\\CurrentVersion\\Fonts",
             "HKLM\\Software\\Microsoft\\Windows\\CurrentVersion\\Fonts",
             "HKCU\\Software\\Wine\\Fonts\\External Fonts"]


def font_index_for(app):
    """The controller's newest font index made for this engine's data font directory, if any."""
    d = os.path.join(VMM_HOME, "cache", "font-index")
    want = os.path.realpath(os.path.join(app, "Contents/Resources/wine/share/wine/fonts")).encode()
    files = sorted((os.path.join(d, f) for f in os.listdir(d) if f.endswith(".index")) if os.path.isdir(d) else [],
                   key=os.path.getmtime, reverse=True)
    for f in files:
        data = open(f, "rb").read()
        off = int.from_bytes(data[16:20], "little") if data[:8] == b"VMMFIDX1" else 0
        if off and data[off:data.index(b"\0", off)] == want:
            return f
    return None


def fontindex_probe(wine, run_env, drive_c, s, eid, app):
    """Patch 0041: the font index. Every enumeration answer (EnumFontFamiliesExW for every
    charset x pitch, every family and full name; raw ENUMLOGFONTEXW/NEWTEXTMETRICEXW) and every face's
    GetTextMetrics/GetOutlineTextMetrics/GetTextFace/GetTextCharsetInfo, 64-bit and WoW64, and every
    face faces.exe lists, are byte-identical with the index (VMMATE_FONT_INDEX) and without it (Wine's
    code); the registry font snapshot recorded by Wine's pass is a hit with the index (same face set);
    damaged indexes are refused as a whole (same answers as Wine) and never crash."""
    # a sandboxed run makes the index for this engine and the host's fonts (the controller's spawner)
    ok, out, raw = s.call("run", env=eid, exe="C:\\fontenum.exe", args=["bench"], timeout_ms=180000)
    s.call("stop", env=eid)
    first = re.search(r"enum-default-1 ([\d.]+) ms", out.get("output", "") if ok else "")
    index = font_index_for(app)
    if not index:
        print("SKIP  fontindex: the controller made no font index for this engine")
        return 0
    server = wine.replace("bin/wine", "bin/wineserver")
    failures = 0

    def check(name, good, detail):
        nonlocal failures
        failures += not good
        print(f"{'PASS' if good else 'FAIL'}  fontindex {name}: {detail}")

    def run(exe, args, extra, trace=None):
        # output to files: Wine's service processes inherit the handles and would hold a pipe open
        env = {**run_env, **extra}
        if trace:
            env["WINEDEBUG"] = "-all," + trace
        o, e = os.path.join(drive_c, "fi-stdout.txt"), os.path.join(drive_c, "fi-stderr.txt")
        with open(o, "w") as fo, open(e, "w") as fe:
            got = subprocess.run([wine, f"C:\\{exe}", *args], env=env, cwd=drive_c, stdout=fo, stderr=fe,
                                 timeout=900).returncode
        subprocess.run([server, "-w"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=120)
        return got, open(o, errors="replace").read(), open(e, errors="replace").read()

    with_index = {"VMMATE_FONT_INDEX": index}
    got, _, err = run("fontenum.exe", ["bench"], with_index, trace="+fontidx")
    if "font index" not in err:
        return lacks("fontindex: engine without the font index (patch 0041)")
    print(f"      sandboxed first EnumFontFamiliesExW {first.group(1) if first else '?'} ms with the index "
          f"({os.path.basename(index)})")

    def dump(exe, extra, label):
        out = os.path.join(drive_c, f"fi-{exe}-{label}.bin")
        if os.path.exists(out):
            os.remove(out)
        got, text, _ = run(f"{exe}.exe", ["dump", f"C:\\fi-{exe}-{label}.bin"], extra)
        return got, (open(out, "rb").read() if os.path.exists(out) else b""), text.strip()

    wine_dumps = {}
    for exe in variants("fontenum"):
        g1, d1, t1 = dump(exe, with_index, "index")
        g2, d2, t2 = dump(exe, {}, "wine")
        wine_dumps[exe] = d2
        check(f"{exe}.exe", g1 == 0 and g2 == 0 and len(d1) > 100000 and d1 == d2,
              f"{t1}; {len(d1)} bytes {'identical' if d1 == d2 else 'DIFFERENT'} with/without the index")
    outs = []
    for extra in (with_index, {}):
        p = os.path.join(drive_c, "fi-faces.txt")
        got, _, _ = run("faces.exe", ["C:\\fi-faces.txt"], extra)
        outs.append((got, open(p, "rb").read() if os.path.exists(p) else b""))
    lines = outs[0][1].count(b"\n")
    check("faces.exe", outs[0][0] == 0 and outs[0][1] == outs[1][1] and lines > 100,
          f"{lines} lines {'identical' if outs[0][1] == outs[1][1] else 'DIFFERENT'}")
    # the registry font snapshot (patch 0020) of Wine's pass matches the index's face set
    run("fontenum.exe", ["bench"], {}, trace="+fontsnap")
    _, _, err = run("fontenum.exe", ["bench"], with_index, trace="+fontsnap")
    snaps = re.findall(r"fontsnap:\w+ (\w+)", err)
    check("registry snapshot", bool(snaps) and all(x == "hit" for x in snaps), f"with the index: {snaps}")

    # damaged indexes: structure errors refuse the whole index (Wine's answers); flips never crash
    data = open(index, "rb").read()
    bad = {
        "truncated": data[: len(data) // 2],
        "bad-version": data[:12] + b"\x09\0\0\0" + data[16:],
        "bad-record": data[:28] + (len(data)).to_bytes(4, "little") + data[32:],
    }
    dir_off = int.from_bytes(data[16:20], "little")
    other_dir = bytearray(data)
    other_dir[dir_off + 1] ^= 0x20  # another data directory: its part is not used, the host part is
    bad["other-data-dir"] = bytes(other_dir)
    for label, blob in bad.items():
        p = os.path.join(drive_c, f"fi-{label}.index")
        open(p, "wb").write(blob)
        got, d, _ = dump("fontenum", {"VMMATE_FONT_INDEX": p}, label)
        check(f"{label} index", got == 0 and d == wine_dumps["fontenum"],
              f"exit {got}, {'same answers as Wine' if d == wine_dumps['fontenum'] else 'DIFFERENT answers'}")
    flipped = bytearray(data)
    for i in range(1, 513):
        pos = (i * 2654435761) % len(flipped)
        flipped[pos] ^= (i * 37) & 0xff or 1
    p = os.path.join(drive_c, "fi-flipped.index")
    open(p, "wb").write(bytes(flipped))
    got, d, _ = dump("fontenum", {"VMMATE_FONT_INDEX": p}, "flipped")
    check("flipped index", got == 0 and len(d) > 100000, f"512 byte flips: exit {got}, {len(d)} bytes of answers")
    return failures


def scrollpaint_probe(wine, run_env, drive_c):
    """Patch 0042: a scroll bar whose range, page, position and enable state did not change
    is not repainted by SetScrollInfo(redraw): the window's pixels, scroll info and scroll bar info
    after every step of scrollpaint.exe are identical to Wine's repaint (VMMATE_SCROLL_REPAINT=1),
    64-bit and WoW64, except the last step (an app drew over an unchanged bar: Wine's repaint
    wiped it, now it stays), which must differ."""
    failures = 0
    for exe in variants("scrollpaint"):
        outs = {}
        for mode, extra in (("new", {}), ("wine", {"VMMATE_SCROLL_REPAINT": "1"})):
            p = os.path.join(drive_c, f"sp-{exe}-{mode}.txt")
            got = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\sp-{exe}-{mode}.txt"], env={**run_env, **extra},
                                 cwd=drive_c, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=300).returncode
            outs[mode] = (got, open(p, errors="replace").read().splitlines() if os.path.exists(p) else [])
        (g1, a), (g2, b) = outs["new"], outs["wine"]
        if len(a) > 2 and a == b:
            failures += lacks(f"scrollpaint {exe}.exe: engine without patch 0042 (every step identical, overdraw too)")
            continue
        same = len(a) == len(b) > 60 and a[:-1] == b[:-1]
        ok = g1 == 0 and g2 == 0 and same and a[-1] != b[-1]
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  scrollpaint {exe}.exe: {len(a) - 1} steps "
              f"{'identical' if same else 'DIFFERENT'} to Wine's repaint, overdraw "
              f"{'kept' if a[-1:] != b[-1:] else 'wiped'}")
    return failures


def regfonts_probe(wine, run_env, drive_c):
    """Patch 0020/0021: the registry font snapshot. Every session runs faces.exe as its
    first GUI process (then a second faces.exe in the same session, a later process); the faces
    and the font keys must be the same as Wine's own pass (no snapshot), the snapshot must be
    used when nothing changed, ignored when malformed, and dropped when a font key changes."""
    server = wine.replace("bin/wine", "bin/wineserver")
    env = {**run_env, "WINEDEBUG": "-all,+fontsnap"}
    log = os.path.join(drive_c, "regfonts.log")

    def wait():
        subprocess.run([server, "-w"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=120)

    def run(*args, trace=False):
        with open(log, "a" if trace else "w") as fh:
            got = subprocess.run([wine, *args], env=env if trace else run_env, cwd=drive_c, stdout=subprocess.DEVNULL,
                                 stderr=fh if trace else subprocess.DEVNULL, timeout=300).returncode
        return got

    def session(label):
        """faces.exe twice in one session (cmd keeps the server up); the snapshot traces."""
        open(log, "w").close()
        got = run("cmd", "/c", f"C:\\faces.exe C:\\rf-{label}-1.txt & C:\\faces.exe C:\\rf-{label}-2.txt", trace=True)
        wait()
        out = [open(os.path.join(drive_c, f"rf-{label}-{i}.txt"), "rb").read()
               if os.path.exists(os.path.join(drive_c, f"rf-{label}-{i}.txt")) else b"" for i in (1, 2)]
        traces = [m.group(1).strip() for m in map(re.compile(r"fontsnap:\w+ (.*)").search, open(log, errors="replace")) if m]
        return got, out, traces

    def keys(label):
        data = b""
        for i, k in enumerate(FONT_KEYS):
            f = f"C:\\rf-{label}-key{i}.reg"
            run("reg", "export", k, f, "/y")
            p = os.path.join(drive_c, f"rf-{label}-key{i}.reg")
            data += open(p, "rb").read() if os.path.exists(p) else b"(missing)"
        wait()
        return data

    def set_snapshot(blob):
        if blob is None:
            run("reg", "delete", *SNAPSHOT, "/f")
        else:
            run("reg", "add", *SNAPSHOT, "/t", "REG_BINARY", "/d", blob.hex(), "/f")
        wait()

    def get_snapshot():
        p = os.path.join(drive_c, "rf-snap.reg")
        run("reg", "export", SNAPSHOT[0], "C:\\rf-snap.reg", "/y")
        wait()
        text = open(p, "rb").read().decode("utf-16", errors="replace") if os.path.exists(p) else ""
        m = re.search(r'"Vmmate Registry Fonts"=hex:([0-9a-f,\\\s]*)', text)
        return bytes.fromhex(re.sub(r"[^0-9a-f]", "", m.group(1))) if m else None

    wait()
    # Wine's pass: no snapshot (a session records one if its update changed nothing; the
    # first session of this unsandboxed run may still be settling the external font keys).
    set_snapshot(None)
    got, wine_out, tr = session("wine")
    if not any(t.startswith(("none", "miss", "hit", "recorded")) for t in tr):
        return lacks("regfonts: engine without the registry font snapshot (patch 0020)")
    if not any(t.startswith("recorded") for t in tr):
        got, wine_out, tr = session("wine2")
    wine_keys = keys("wine")
    snap = get_snapshot()
    failures = 0

    def check(name, ok, detail):
        nonlocal failures
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  regfonts {name}: {detail}")

    lines = wine_out[0].count(b"\n")
    check("recorded", got == 0 and snap is not None and lines > 100 and wine_out[0] == wine_out[1],
          f"exit {got}, {lines} faces, snapshot {len(snap) if snap else 0} bytes, traces {tr}")
    prefix = run_env["WINEPREFIX"]
    mtimes = lambda: [os.stat(os.path.join(prefix, f)).st_mtime_ns for f in ("system.reg", "user.reg", "userdef.reg")]
    before = mtimes()
    got, out, tr = session("snap")
    check("no registry write", mtimes() == before, "a session with the snapshot saves no hive (patch 0016 kept)")
    check("used", got == 0 and len(tr) >= 2 and all(t.startswith("hit") for t in tr)
          and "external font keys unchanged" in tr[0], f"traces {tr}")
    check("same faces", out == wine_out, f"first/later process {'identical' if out == wine_out else 'DIFFERENT'}")
    check("same font keys", keys("snap") == wine_keys, "HKLM Fonts (NT, 9x), HKCU External Fonts exports")

    # Malformed values: ignored as a whole (Wine's pass, same faces), never a crash.
    if snap:
        flipped = bytearray(snap)
        for i in range(1, 65):
            pos = (i * 2654435761) % len(flipped)
            flipped[pos] ^= (i * 37) & 0xff or 1
        kind = bytearray(snap)
        if len(kind) > 100:
            kind[104] = 9  # the first call's kind (after the 104-byte header)
        for label, blob in (("truncated", snap[: len(snap) // 2]), ("bad-kind", bytes(kind)),
                            ("flipped", bytes(flipped)), ("empty", b"\0")):
            set_snapshot(blob)
            got, out, tr = session(label)
            # the first process ignores it and records a good one, which the later processes use
            check(f"{label} snapshot", got == 0 and out == wine_out and tr[:1] != [] and not tr[0].startswith("hit")
                  and any(t.startswith("recorded") for t in tr),
                  f"exit {got}, {'same faces' if out == wine_out else 'DIFFERENT faces'}, traces {tr}")

    # A font key change (as by an installer) invalidates it; the next steady session records anew.
    set_snapshot(None)
    session("settle")
    run("reg", "add", FONT_KEYS[0], "/v", "Vmmate Probe (TrueType)", "/d", "vmmate-probe.ttf", "/f")
    wait()
    got, out, tr = session("changed")
    check("key change", got == 0 and out == wine_out and tr[:1] == ["miss"],
          f"traces {tr}, {'same faces' if out == wine_out else 'DIFFERENT faces'}")
    run("reg", "delete", FONT_KEYS[0], "/v", "Vmmate Probe (TrueType)", "/f")
    wait()
    return failures


TZ_RECORD = ["HKLM\\Software\\Wine\\Vmmate", "/v", "Time Zone"]
TZ_KEY = "HKLM\\Software\\Microsoft\\Windows NT\\CurrentVersion\\Time Zones"
# Real daylight-saving zones the probe's main sequence runs in: the first whose changes are all
# at least TZ_CLEAR away from the run and whose local year does not end within TZ_RUN (the engine's
# record is valid until the local year's end at most). Their changes are at least 6 days apart
# (Berlin's October change and New York's November one about 7 days, Auckland's April change and
# Berlin's March one about 6.5) and their year ends hours apart, so one always qualifies (the
# selftest checks every 6 hours of 2026-2030).
TZ_ZONES = ("Europe/Berlin", "America/New_York", "Pacific/Auckland")
TZ_CLEAR = 3 * 86400
TZ_RUN = 2 * 3600  # longer than a tzcache probe run (about 6 minutes)


def need(ok, what):
    """A selftest check (not `assert`: kept under python -O)."""
    if not ok:
        raise SystemExit(f"tz selftest FAILED: {what}")


def tz_changes(zone, t0, t1):
    """The instants in [t0, t1] (hour steps, then to the second) where `zone`'s offset, daylight
    flag or abbreviation changes, from the host's zone files (what libc reads too)."""
    import datetime as dt
    import zoneinfo
    z = zoneinfo.ZoneInfo(zone)

    def state(t):
        d = dt.datetime.fromtimestamp(t, z)
        return d.utcoffset(), d.dst(), d.tzname()

    out, t, s = [], t0, state(t0)
    while t < t1:
        s2 = state(t + 3600)
        if s2 != s:
            lo, hi = t, t + 3600
            while hi - lo > 1:
                mid = (lo + hi) // 2
                lo, hi = (mid, hi) if state(mid) == s else (lo, mid)
            out.append(hi)
        t, s = t + 3600, s2
    return out


def tz_pick(now, zones=TZ_ZONES):
    """The first zone of `zones` with no change within TZ_CLEAR of `now` (the engine records no
    result within a day of a change) and no local new year within TZ_RUN after it (a record
    ends there): the probe's results then do not depend on the date."""
    import datetime as dt
    import zoneinfo
    for z in zones:
        zi = zoneinfo.ZoneInfo(z)
        same_year = dt.datetime.fromtimestamp(now, zi).year == dt.datetime.fromtimestamp(now + TZ_RUN, zi).year
        if same_year and not tz_changes(z, now - TZ_CLEAR, now + TZ_CLEAR):
            return z
    return None


def tz_year_end(t, offset):
    """The first instant after `t` at which the local year changes, at a fixed UTC offset."""
    return calendar.timegm((time.gmtime(t + offset).tm_year + 1, 1, 1, 0, 0, 0)) - offset


def tz_want_until(t0, b, off):
    """The windows the engine may record for `tz_rule(t0, off)` (change at `b`, 3 days away) in a
    run starting at t0: a day before the next change or the local year's end, whichever is first
    (tz.rs `window`), for a record made at t0 or up to TZ_RUN later (a year end in the run).
    Before the boundary: standard time (UTC+0), next change b; after it: daylight time (UTC+1),
    next change the rule's end 120 days after b."""
    nxt, local = (b, 0) if off > 0 else (b + 120 * 86400, 3600)
    return {min(nxt - 86400, tz_year_end(t, local)) for t in (t0, t0 + TZ_RUN)}


def tz_rule(now, offset):
    """A POSIX TZ rule (UTC+0 standard, UTC+1 daylight) with a daylight-saving start exactly at
    `now + offset` (rounded down to the minute) and its end 120 days later: a boundary at a fixed
    distance from the run on either side of it. (rule, boundary instant)."""
    import datetime as dt
    b = (now + offset) // 60 * 60
    end = b + 120 * 86400
    utc = dt.timezone.utc

    def at(t, local_offset):
        """`n/hh:mm` (zero-based day of its own year, leap days counted) of `t` in local time."""
        d = dt.datetime.fromtimestamp(t + local_offset, utc)
        return f"{d.timetuple().tm_yday - 1}/{d.hour:02d}:{d.minute:02d}"

    # the start is given in standard time (UTC+0), the end in daylight time (UTC+1)
    return f"MVS0MVD-1,{at(b, 0)},{at(end, 3600)}", b


def tz_rule_ok(rule, b):
    """Whether the host's libc reads `rule` with its change at `b` (standard before, daylight from
    `b` on): the boundary checks are only meaningful if it does."""
    code = ("import os,sys,time;time.tzset();b=int(sys.argv[1]);"
            "print(time.localtime(b-1).tm_isdst,time.localtime(b).tm_isdst)")
    r = subprocess.run([sys.executable, "-I", "-c", code, str(b)], env={"TZ": rule},
                       capture_output=True, text=True, timeout=30)
    return r.stdout.split() == ["0", "1"]


def tz_selftest():
    """The probe's zone choice and boundary rules, with fixed instants (no engine needed)."""
    # 2026-10-24 12:00 UTC: Berlin changes 10-25 01:00 UTC (within TZ_CLEAR), New York 11-01.
    t = 1_792_843_200
    need(tz_changes("Europe/Berlin", t - TZ_CLEAR, t + TZ_CLEAR) == [1_792_890_000], "Berlin's change")
    need(tz_pick(t) == "America/New_York", f"2026-10-24: {tz_pick(t)}")
    # 2026-10-30: New York (11-01 06:00 UTC) is near, Berlin past by 5 days.
    need(tz_pick(1_793_361_600) == "Europe/Berlin", f"2026-10-30: {tz_pick(1_793_361_600)}")
    # 2026-07-01: none near
    need(tz_pick(1_782_907_200) == "Europe/Berlin", "2026-07-01")
    # 2026-12-31 22:30 UTC: Berlin's new year in 30 minutes, New York's in 6.5 hours
    need(tz_pick(1_798_756_200) == "America/New_York", f"2026-12-31: {tz_pick(1_798_756_200)}")
    # 2027-01-01 03:30 UTC: New York's new year in 1.5 hours, Berlin's past
    need(tz_pick(1_798_774_200) == "Europe/Berlin", f"2027-01-01: {tz_pick(1_798_774_200)}")
    # every 6 hours of 2026-2030 one zone qualifies
    for h in range(0, 5 * 366 * 24, 6):
        need(tz_pick(1_767_225_600 + h * 3600), f"hour {h} of 2026-2030")
    need(tz_year_end(1_798_754_400, 0) == 1_798_761_600, "year end UTC+0")
    need(tz_year_end(1_798_754_400, 3600) == 1_798_758_000, "year end UTC+1")
    # windows: 3 days before a change mid-year; 3 days after one; a run from 2026-12-31 22:30 UTC
    # (the UTC+1 year ends at 23:00 within the run)
    rule, b = tz_rule(t, 3 * 86400)
    need(tz_want_until(t, b, 3 * 86400) == {b - 86400}, "window before")
    rule, b = tz_rule(t, -3 * 86400)
    need(tz_want_until(t, b, -3 * 86400) == {1_798_758_000}, "window after (until the year end)")
    t2 = 1_798_756_200
    rule, b = tz_rule(t2, -3 * 86400)
    need(tz_want_until(t2, b, -3 * 86400) == {1_798_758_000, b + 119 * 86400}, "window across a year end")
    rule, b = tz_rule(t2, 3 * 86400)
    need(tz_want_until(t2, b, 3 * 86400) == {1_798_761_600, b - 86400}, "window before, across a year end")
    # 2026-10-24, 2026-01-01, 2026-03-01, 2026-12-31 22:00 UTC, 2028-02-29 (a leap day)
    for now in (t, 1_767_225_600, 1_772_323_200, 1_798_754_400, 1_835_438_400):
        for off in (-3 * 86400, -6 * 3600, 6 * 3600, 3 * 86400):
            rule, b = tz_rule(now, off)
            need(b == (now + off) // 60 * 60, f"boundary of {now} {off}")
            need(tz_rule_ok(rule, b) and tz_changes_posix(rule, b), f"rule {rule} for {now} {off}")
    print("tz selftest ok")
    return 0


def tz_changes_posix(rule, b):
    """No other change of `rule` within 5 days of `b` (libc's reading): none within a day of the
    run either, for the boundaries 6 hours and 3 days away."""
    code = ("import sys,time;time.tzset();b=int(sys.argv[1]);"
            "s=[time.localtime(t).tm_isdst for t in range(b-5*86400,b+5*86400,600)];"
            "print(sum(x!=y for x,y in zip(s,s[1:])))")
    r = subprocess.run([sys.executable, "-I", "-c", code, str(b)], env={"TZ": rule},
                       capture_output=True, text=True, timeout=30)
    return r.stdout.strip() == "1"


def tz_probe(wine, run_env, drive_c):
    """Patches 0023/0024: the cross-process time zone record. tz.exe/tz32.exe print
    every time zone API's result; with the record they must print exactly what Wine's code
    prints (VMMATE_TZ_CACHE=0), and every input of the result must invalidate it.

    Date-independent (2026-10-24: 7 failures within a day of the EU change, when the engine
    rightly records nothing): the main sequence runs in a real zone (TZ) with no change within
    3 days of now, and the boundary rule is checked separately with POSIX TZ rules whose
    daylight-saving start lies a fixed 6 hours / 3 days before and after now."""
    now = int(time.time())
    zone = tz_pick(now)
    if zone is None:
        print(f"FAIL  tzcache zone: none of {TZ_ZONES} is {TZ_CLEAR // 86400} days from a change")
        return 1
    print(f"      tzcache zone {zone}")
    run_env = {**run_env, "TZ": zone}
    server = wine.replace("bin/wine", "bin/wineserver")
    log = os.path.join(drive_c, "tz.log")

    def wait():
        subprocess.run([server, "-w"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=120)

    def run(*args, extra=None, trace=False):
        env = {**run_env, **(extra or {})}
        if trace:
            env["WINEDEBUG"] = "-all,+tzcache"
        with open(log, "a") as fh:
            return subprocess.run([wine, *args], env=env, cwd=drive_c, stdout=subprocess.DEVNULL,
                                  stderr=fh if trace else subprocess.DEVNULL, timeout=300).returncode

    def read(name):
        p = os.path.join(drive_c, name)
        return open(p, "rb").read() if os.path.exists(p) else b""

    def wine_pass(label, extra=None):
        """Wine's code (no record used or written), 64- and 32-bit."""
        got = [run(f"C:\\{exe}.exe", f"C:\\tz-{label}-{exe}.txt", extra={"VMMATE_TZ_CACHE": "0", **(extra or {})})
               for exe in variants("tz")]
        wait()
        return got, [read(f"tz-{label}-{exe}.txt") for exe in variants("tz")]

    def session(label, extra=None):
        """tz.exe and tz32.exe twice each in one session (cmd keeps the server up), traced."""
        open(log, "w").close()
        cmd = " & ".join(f"C:\\{exe}.exe C:\\tz-{label}-{exe}-{i}.txt" for i in (1, 2) for exe in variants("tz"))
        got = run("cmd", "/c", cmd, extra=extra, trace=True)
        wait()
        outs = {(exe, i): read(f"tz-{label}-{exe}-{i}.txt") for i in (1, 2) for exe in variants("tz")}
        traces = [m.group(1).strip() for m in map(re.compile(r"tzcache:\w+ (.*)").search, open(log, errors="replace")) if m]
        return got, outs, traces

    def same(outs, ref):
        return all(ref[k] and outs[(exe, i)] == ref[k] for i in (1, 2) for k, exe in enumerate(variants("tz")))

    def get_record():
        p = os.path.join(drive_c, "tz-rec.reg")
        run("reg", "export", TZ_RECORD[0], "C:\\tz-rec.reg", "/y")
        wait()
        text = open(p, "rb").read().decode("utf-16", errors="replace") if os.path.exists(p) else ""
        m = re.search(r'"Time Zone"=hex:([0-9a-f,\\\s]*)', text)
        return bytes.fromhex(re.sub(r"[^0-9a-f]", "", m.group(1))) if m else None

    def set_record(blob):
        if blob is None:
            run("reg", "delete", *TZ_RECORD, "/f")
        else:
            run("reg", "add", *TZ_RECORD, "/t", "REG_BINARY", "/d", blob.hex(), "/f")
        wait()

    failures = 0

    def check(name, ok, detail):
        nonlocal failures
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  tzcache {name}: {detail}")

    wait()
    got, ref = wine_pass("wine")
    set_record(None)
    got2, outs, tr = session("first")
    if not any(t.startswith(("miss", "hit", "recorded")) for t in tr):
        return lacks("tzcache: engine without the time zone cache (patch 0023)")
    m = re.search(rb"dyn\.TimeZoneKeyName=(.*)", ref[0])
    key = m.group(1).decode().strip() if m else ""
    check("Wine's pass", all(g == 0 for g in got) and all(ref) and bool(key), f"exit {got}, zone {key!r}")
    rec = get_record()
    check("recorded", got2 == 0 and rec is not None and same(outs, ref) and any(t.startswith("recorded") for t in tr)
          and any(t.startswith("names recorded for 00000040") for t in tr)
          and ("32" not in BITS or any(t.startswith("names recorded for 00000020") for t in tr)),
          f"exit {got2}, record {len(rec) if rec else 0} bytes, {'same' if same(outs, ref) else 'DIFFERENT'} results, traces {tr}")

    def record_key():
        """The record's key as saved in system.reg, write time included (patch 0021 moves it
        on every change). Wine's own services in this unsandboxed environment rewrite
        system.reg every session (device keys), so the key itself is compared."""
        text = open(os.path.join(run_env["WINEPREFIX"], "system.reg"), errors="replace").read()
        m = re.search(r"^\[Software\\\\Wine\\\\Vmmate\][^\n]*\n(?:[^\[\n].*\n)*", text, re.M)
        return m.group(0) if m else ""

    before = record_key()
    got2, outs, tr = session("steady")
    check("used", got2 == 0 and same(outs, ref) and bool(tr) and all(t.startswith(("hit", "names hit")) for t in tr)
          and ("32" not in BITS or sum(t.startswith("names hit for 00000020") for t in tr) >= 2)
          and sum(t.startswith("names hit for 00000040") for t in tr) >= 2,
          f"{'same' if same(outs, ref) else 'DIFFERENT'} results (64/32-bit, first/later process), traces {tr}")
    check("no record write", bool(before) and record_key() == before,
          f"the saved record key ({len(before)} bytes in system.reg) is unchanged by a session that uses it")

    # Any change under Time Zones invalidates (here a key Wine's scan never matches).
    run("reg", "add", TZ_KEY + "\\Vmmate Probe Zone", "/v", "Std", "/d", "Vmmate Probe", "/f")
    wait()
    got2, outs, tr = session("other-key")
    check("Time Zones change", got2 == 0 and same(outs, ref) and tr[:1] == [f"miss (record {len(rec or b'')} bytes)"]
          and any(t.startswith("recorded") for t in tr), f"traces {tr[:3]}")
    run("reg", "delete", TZ_KEY + "\\Vmmate Probe Zone", "/f")
    wait()

    # A change of the matched zone's names: the result follows, as Wine's pass on the same registry.
    run("reg", "add", f"{TZ_KEY}\\{key}", "/v", "MUI_Std", "/d", "Vmmate Probe Std", "/f")
    wait()
    _, changed = wine_pass("changed")
    got2, outs, tr = session("changed")
    check("matched zone change", got2 == 0 and same(outs, changed) and b"dyn.StandardName=Vmmate Probe Std" in changed[0]
          and tr[:1] != [] and tr[0].startswith("miss"),
          f"{'Wine-identical' if same(outs, changed) else 'DIFFERENT'}, traces {tr[:3]}")
    m = re.search(rb"rtl\.StandardName=(.*)", ref[0])
    std = m.group(1).decode().strip() if m else ""
    run("reg", "add", f"{TZ_KEY}\\{key}", "/v", "MUI_Std", "/d", std, "/f")
    wait()
    got2, outs, tr = session("restored")
    check("restored", got2 == 0 and same(outs, ref), f"MUI_Std back to {std!r}: {'same' if same(outs, ref) else 'DIFFERENT'}")

    # Another host zone (TZ) is another identity.
    _, tokyo = wine_pass("tokyo", {"TZ": "Asia/Tokyo"})
    got2, outs, tr = session("tokyo", {"TZ": "Asia/Tokyo"})
    check("host zone change", got2 == 0 and same(outs, tokyo) and tokyo[0] != ref[0] and tr[:1] != []
          and tr[0].startswith("miss"), f"TZ=Asia/Tokyo: {'Wine-identical' if same(outs, tokyo) else 'DIFFERENT'}, traces {tr[:2]}")
    got2, outs, tr = session("back")
    check("host zone back", got2 == 0 and same(outs, ref) and tr[:1] != [] and tr[0].startswith("miss"), f"traces {tr[:2]}")

    # Malformed records: ignored (Wine's result), a good one recorded, never a crash.
    rec = get_record() or b""
    flipped = bytearray(rec)
    for i in range(1, 33):
        if flipped:
            flipped[(i * 2654435761) % len(flipped)] ^= (i * 37) & 0xff or 1
    for label, blob in (("truncated", rec[: len(rec) // 2]), ("flipped", bytes(flipped)), ("empty", b"\0")):
        set_record(blob)
        got2, outs, tr = session(label)
        check(f"{label} record", got2 == 0 and same(outs, ref) and tr[:1] != [] and tr[0].startswith("miss")
              and any(t.startswith("recorded") for t in tr),
              f"{'same' if same(outs, ref) else 'DIFFERENT'} results, traces {tr[:2]}")

    # Both sides of a daylight-saving boundary at fixed distances from now (POSIX rules: no zone
    # file, so the results are Wine's for an unlisted zone; only equality with Wine's pass is
    # required). Within a day: nothing recorded, Wine's result. 3 days before: recorded until a
    # day before the change (or the local year's end, if earlier). 3 days after: recorded.
    for label, off in (("6 h before", 6 * 3600), ("6 h after", -6 * 3600),
                       ("3 days before", 3 * 86400), ("3 days after", -3 * 86400)):
        t0 = int(time.time())  # this boundary's run: its rule and expected window start here
        rule, b = tz_rule(t0, off)
        if not tz_rule_ok(rule, b) or not tz_changes_posix(rule, b):
            check(f"boundary {label}", False, f"the host's libc does not read {rule!r} with its change at {b}")
            continue
        tag = "dst-" + label.replace(" ", "")
        _, wref = wine_pass(tag, {"TZ": rule})
        got2, outs, tr = session(tag, {"TZ": rule})
        rec_until = [int(m.group(1)) for m in map(re.compile(r"^recorded .*valid until (-?\d+)").search, tr) if m]
        # A window ends a day before the next change or at the local year's end, whichever is
        # first (tz.rs `window`); a year end during the run allows either side of it.
        if abs(off) < 86400:
            ok = not rec_until and any(t.startswith("not recorded: within a day") for t in tr)
            want = "not recorded"
        else:
            wants = tz_want_until(t0, b, off)
            ok = bool(rec_until) and all(u in wants for u in rec_until)
            want = f"recorded until {' or '.join(map(str, sorted(wants)))}"
        check(f"boundary {label}", ok and same(outs, wref) and all(wref),
              f"TZ={rule} (change at {b}): want {want}; {'Wine-identical' if same(outs, wref) else 'DIFFERENT'}, "
              f"traces {tr[:3]}")
    return failures


def spawn_probe(wine, run_env, drive_c, session, env_id):
    """Patches 0027, 0043 and 0045: processes created from Windows are started
    without a fork: handed to a pre-started loader (a spare, after the creator's first creation)
    or posix_spawned by the creator (VMMATE_SPARES=0), both reaped by its reaper thread; 0027's
    intermediate child with VMMATE_SPAWN_DIRECT=0, Wine's double fork with VMMATE_SPAWN_FORK=1.
    spawn.exe/spawn32.exe check what a child inherits (environment, current directory, quoted
    arguments, an inheritable handle, a pipe as stdout) for a console-sharing and a
    DETACHED_PROCESS child, the same in all four modes; the Mac side checks their parent,
    process group/session, arguments and open descriptors, that no zombie is left while the
    creator lives, and that a sandboxed run keeps the sandbox in the children (spares too)."""
    failures = 0
    denied = "\\\\?\\unix" + os.path.join(ROOT, "README.md").replace("/", "\\")
    # (mode, environment, spawn.exe arguments after the report: spare mode waits 600 ms before
    # each child after a throwaway first one, so both children are handed to spares)
    modes = (("spare", {}, ["-", "0", "0", "600"]), ("direct", {"VMMATE_SPARES": "0"}, []),
             ("intermediate", {"VMMATE_SPAWN_DIRECT": "0"}, []), ("fork", {"VMMATE_SPAWN_FORK": "1"}, []))

    def check(name, ok, detail):
        nonlocal failures
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  spawn {name}: {detail}")

    def report(name):
        p = os.path.join(drive_c, name)
        return open(p, errors="replace").read() if os.path.exists(p) else ""

    def observe(extra, label, gap):
        """spawn.exe with children that stay 3 s and a parent that stays 2 s longer: (report,
        [(kind, ppid ("parent" = the creator), pgid==pid, pgid==parent's, fds, argv as ps shows
        it)], most zombies of the creator seen in one look after its children were gone (None:
        never looked))."""
        env = {**run_env, **extra}
        p = subprocess.Popen([wine, "C:\\spawn.exe", f"C:\\sp-{label}.txt", "-", "3000", "2000", gap], env=env,
                             cwd=drive_c, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        seen, pgid, creator, zombies, looks = {}, None, None, 0, 0
        # processes with this report on their command line: the creator, and with a live session
        # the start.exe /exec that started it; a pre-started spare can show the creator's command
        # line too before it is claimed (seen on arm64). The creator is the one the children's
        # parent is, else the oldest that is not start.exe.
        cands, starters = {}, set()
        while p.poll() is None:
            out = subprocess.run(["ps", "-axo", "pid=,ppid=,pgid=,stat=,command="], capture_output=True, text=True).stdout
            rows = [ln.split(None, 4) for ln in out.splitlines()]
            kids = 0
            for f in rows:
                if len(f) < 5 or "spawn.exe" not in f[4]:
                    continue
                if f"C:\\sp-{label}.txt" in f[4]:
                    if f[4].startswith("start.exe"):
                        starters.add(f[0])
                    else:
                        cands[f[0]] = f[2]
                elif " child " in f[4]:
                    kind = f[4].split(" child ")[1].split()[0]
                    if kind == "warm":
                        continue
                    kids += 1
                    if kind not in seen:
                        fds = subprocess.run(["lsof", "-a", "-p", f[0], "-d", "0-999", "-F", "ft"], capture_output=True,
                                             text=True).stdout
                        seen[kind] = (f[1], f[2] == f[0], f[2], " ".join(x for x in fds.split("\n") if x[:1] in "ft"),
                                      f[4])
                    else:
                        # the last parent, process group and arguments seen: an intermediate may
                        # not have exited at the first look, Wine's rebuild_argv may not have run
                        # yet, a claimed spare may not have called setsid yet; the last descriptor
                        # list too (a first look can come before the child's init opened all of them)
                        fds = subprocess.run(["lsof", "-a", "-p", f[0], "-d", "0-999", "-F", "ft"], capture_output=True,
                                             text=True).stdout
                        fds = " ".join(x for x in fds.split("\n") if x[:1] in "ft") or seen[kind][3]
                        seen[kind] = (f[1], f[2] == f[0], f[2], fds, f[4])
            parents = [v[0] for v in seen.values() if v[0] in cands and v[0] not in starters]
            others = sorted((c for c in cands if c not in starters), key=int)
            creator = parents[0] if parents else (others[0] if others else None)
            pgid = cands.get(creator)
            if len(seen) == 2 and not kids and creator:
                looks += 1
                zombies = max(zombies, sum(1 for f in rows if len(f) >= 4 and f[1] == creator and "Z" in f[3]))
            time.sleep(0.2)
        res = [(k, "parent" if v[0] == creator else v[0], v[1], v[2] == pgid, v[3], v[4]) for k, v in sorted(seen.items())]
        return report(f"sp-{label}.txt"), res, (zombies if looks >= 3 else None)

    # What the children get, 64-bit and WoW64, all four ways of starting them.
    for exe in variants("spawn"):
        got = {}
        for mode, extra, args in modes:
            rc = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\sp-{exe}-{mode}.txt", *args], env={**run_env, **extra},
                                cwd=drive_c, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=300).returncode
            got[mode] = (rc, report(f"sp-{exe}-{mode}.txt"))
        r1 = got["spare"][1]
        same = all(v[1] == r1 for v in got.values())
        check(f"{exe}.exe inheritance", all(v[0] == 0 for v in got.values()) and "result ok" in r1 and same,
              f"exit {'/'.join(str(v[0]) for v in got.values())} (spare/direct/intermediate/fork), "
              f"{'same report' if same else 'DIFFERENT reports'}: " + r1.replace("\n", "; ")[:300])

    # How each mode started the children: spares (after the throwaway first child), posix_spawn.
    for mode, extra, args, want in (("spare", {}, ["-", "0", "0", "600"], "spare"),
                                    ("direct", {"VMMATE_SPARES": "0"}, [], "spawned")):
        log = os.path.join(drive_c, f"sp-trace-{mode}.log")
        with open(log, "w") as fh:
            subprocess.run([wine, "C:\\spawn.exe", f"C:\\sp-trace-{mode}.txt", *args],
                           env={**run_env, **extra, "WINEDEBUG": "-all,trace+process"},
                           cwd=drive_c, stdout=subprocess.DEVNULL, stderr=fh, timeout=300)
        lines = [ln for ln in open(log, errors="replace") if "vmmate spawn:" in ln]
        how = [ln.split("session, ")[1].split(")")[0] for ln in lines if "session, " in ln]
        failed = lines[-1].rsplit(", ", 1)[1].split()[0] if lines else "?"
        ok = ("result ok" in report(f"sp-trace-{mode}.txt") and how.count(want) >= 2
              and all("vmmate spawn: ok" in ln for ln in lines) and failed == "0")
        check(f"{mode} path taken", ok, f"{how}, spares failed {failed}; last: "
              + (lines[-1].strip()[-110:] if lines else "none"))

    # Process tree: a detached child leads its own session/group, a console-sharing one stays
    # in the parent's group, the same standard descriptors every way. Spare and direct children
    # are the creator's and reaped while it lives; through an intermediate they are reparented
    # to launchd. ps shows a spare child's own arguments.
    trees = {mode: observe(extra, f"tree-{mode}", args[3] if args else "0") for mode, extra, args in modes}
    std = {mode: [" ".join(t[4].split(" f3")[0:1]) for t in r[1]] for mode, r in trees.items()}
    fds = {mode: [t[4] for t in r[1]] for mode, r in trees.items()}
    for mode, (rep, tree, zombies) in trees.items():
        pp = "parent" if mode in ("spare", "direct") else "1"
        want = [("detached", pp, True, False), ("shared", pp, False, True)]
        # a spare inherits only 0-2 and gets the server socket: its 0-2 must be the fork child's;
        # the others the whole table
        same_fds = std[mode] == std["fork"] if mode == "spare" else fds[mode] == fds["fork"]
        # as in any Wine process, ps shows the program's command line (Wine's rebuild_argv)
        args_ok = all(t[5].startswith("C:\\spawn.exe child " + t[0]) for t in tree)
        check(f"process tree {mode}", [t[:4] for t in tree] == want and same_fds and args_ok and "result ok" in rep
              and (pp != "parent" or zombies == 0),
              f"{[t[:4] for t in tree]}, fds {'same as fork' if same_fds else 'DIFFERENT'}"
              + (" (0-2)" if mode == "spare" else "") + f", ps args {'ok' if args_ok else 'WRONG'}"
              + (f", zombies while the creator lives: {zombies}" if pp == "parent" else "")
              + ("" if same_fds else f"; {fds[mode]} vs fork {fds['fork']}")
              + ("" if args_ok else "; ps: " + " | ".join(t[5][:80] for t in tree)))

    # Sandbox: the path is readable outside the sandbox (control) ...
    subprocess.run([wine, "C:\\spawn.exe", "C:\\sp-control.txt", denied], env=run_env, cwd=drive_c,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=300)
    control = report("sp-control.txt")
    # ... and denied to the parent and both children inside it (VMMate's `run`).
    subprocess.run([wine.replace("bin/wine", "bin/wineserver"), "-k"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=60)
    ok, res, _ = session.call("run", env=env_id, exe="C:\\spawn.exe", args=["C:\\sp-sandbox.txt", denied, "0", "0", "600"])
    sb = report("sp-sandbox.txt")
    check("sandbox inherited", "parent sandbox FAIL" in control and ok and (res or {}).get("exit_code") == 0
          and "parent sandbox ok" in sb and "result ok" in sb,
          f"control (no sandbox) opens it: {'yes' if 'parent sandbox FAIL' in control else 'NO'}; sandboxed: "
          + sb.replace("\n", "; ")[:300])
    return failures


def theme_probe(wine, run_env, drive_c):
    """Patch 0028: uxtheme parses the active theme on first use instead of at load and
    reads the system metrics only when it uses them; what apps read must not change."""
    failures = 0
    for exe in variants("theme"):
        outs = {}
        for mode, extra in (("lazy", {}), ("eager", {"VMMATE_UXTHEME_EAGER": "1"})):
            log = os.path.join(drive_c, f"th-{exe}-{mode}.log")
            with open(log, "w") as fh:
                got = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\th-{exe}-{mode}.txt"],
                                     env={**run_env, **extra, "WINEDEBUG": "-all,+uxtheme"}, cwd=drive_c,
                                     stdout=subprocess.DEVNULL, stderr=fh, timeout=300).returncode
            p = os.path.join(drive_c, f"th-{exe}-{mode}.txt")
            outs[mode] = (got, open(p, "rb").read() if os.path.exists(p) else b"",
                          "parsing the active theme on first use" in open(log, errors="replace").read())
        (g1, o1, lazy1), (g2, o2, lazy2) = outs["lazy"], outs["eager"]
        if not lazy1 and not lazy2:
            failures += lacks(f"theme {exe}.exe: engine without the lazy theme parse (patch 0028)")
            continue
        ok = g1 == 0 and g2 == 0 and o1 == o2 and o1.count(b" open\r\n") >= 15 and lazy1 and not lazy2
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  theme {exe}.exe: {o1.count(bytes(' open', 'ascii') + bytes([13, 10]))} classes open, {o1.count(bytes([10]))} lines, "
              f"{'identical' if o1 == o2 else 'DIFFERENT'} lazy/eager (parsed on first use: {lazy1}/{lazy2})")
    return failures


def make_vfs_tree(root):
    """The VFS probe's tree: mixed case, Unicode (NFC/NFD, dotless i, sharp s, Greek sigmas,
    Kelvin sign), 8.3 short-name collisions, names DOS cannot spell, dot files, symlinks (file,
    directory, broken, loop), hard links, a read-only file, DOS attributes in an xattr, a
    1500-entry directory, an empty one, reserved device names and a path longer than MAX_PATH."""
    def touch(rel, data="x"):
        p = os.path.join(root, rel)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(p, "w") as f:
            f.write(data)
    for rel in ("Mixed/sub/Leaf.TXT", "Mixed/Other.Dat", "Mixed/UPPER.TXT", "Mixed/lower.txt", ".hidden",
                ".config/settings.ini", "Program Files/App/app.exe", "verylongfilename.html", "a:b", "star*name",
                "q?mark", "pipe|x", 'quote"x', "less<x", "trailing.", "trailing ", "trailing. .", "CON", "nul.txt",
                "aux/x", "COM1", "ro.txt", "dosattr.txt", "file1.txt", "file22.dat", "A.txt", "b.TXT"):
        touch(rel, rel)
    for i in range(12):
        touch(f"short/a long file name {i:02d}.text", str(i))
        touch(f"short/Another Long Name {i:02d}.TXT", str(i))
    for name in ("Caf\u00e9.txt", "Nai\u0308ve.txt", "\u0048.txt", "\u00df.txt", "\u03a3\u0399\u03a3.txt",
                 "\u212a.txt", "\u65e5\u672c\u8a9e.txt", "emoji\U0001F600.txt", "Dir\u00e9/Inner.Txt"):
        touch(os.path.join("Unicode", name), name)
    for i in range(1500):
        touch(f"big/f{i:04d}.txt", "")
    os.makedirs(os.path.join(root, "empty"))
    deep = os.path.join(root, "long", *(["segment-of-a-long-path"] * 30))
    os.makedirs(deep)
    with open(os.path.join(deep, "end.txt"), "w") as f:
        f.write("end")
    os.symlink("Mixed/sub", os.path.join(root, "linkdir"))
    os.symlink("Mixed/UPPER.TXT", os.path.join(root, "linkfile"))
    os.symlink("nowhere", os.path.join(root, "brokenlink"))
    os.symlink("looplink", os.path.join(root, "looplink"))
    os.link(os.path.join(root, "file1.txt"), os.path.join(root, "hard1.txt"))
    os.link(os.path.join(root, "file1.txt"), os.path.join(root, "hard2.txt"))
    os.chmod(os.path.join(root, "ro.txt"), 0o444)
    subprocess.run(["xattr", "-w", "user.DOSATTRIB", "0x6", os.path.join(root, "dosattr.txt")], check=False)
    # directories settled for the listing cache (it keeps nothing changed in the last 20 ms)
    time.sleep(0.1)


def vfs_probe(wine, run_env, drive_c, prefix):
    """Patches 0036/0037 (VFS phase 1): every answer about the generated tree (listings in every
    class and with masks, attributes, opens, final path names, volume serials, short names,
    missing paths, reserved names, long paths, and creates/renames/deletes followed at once by
    lookups) is the same with the VFS as with Wine's code (VMMATE_VFS=0 for client and server),
    64-bit and WoW64; the second run with the VFS reuses kept listings."""
    failures = 0
    server = wine.replace("bin/wine", "bin/wineserver")
    root = os.path.join(drive_c, "vfs", "tree")  # its parent (listed as "..") stays unchanged too
    make_vfs_tree(root)
    os.makedirs(os.path.join(drive_c, "vfsmut"))  # mutations elsewhere: the walked tree stays unchanged
    for exe in variants("vfs"):
        outs = {}
        for mode, extra in (("wine", {"VMMATE_VFS": "0"}), ("vfs", {}), ("vfs2", {})):
            # a fresh wineserver per mode: the server reads VMMATE_VFS at its start
            subprocess.run([server, "-k"], env={"WINEPREFIX": prefix}, timeout=60)
            res = []
            for args, tag in (([f"C:\\vfs-{exe}-{mode}.txt", "C:\\vfs\\tree"], "walk"),
                              ([f"C:\\vfs-{exe}-{mode}-m.txt", "C:\\vfsmut", "mutate"], "mutate")):
                log = os.path.join(drive_c, f"vfs-{exe}-{mode}-{tag}.log")
                with open(log, "w") as fh:
                    t0 = time.monotonic()
                    got = subprocess.run([wine, f"C:\\{exe}.exe", *args], env={**run_env, **extra, "WINEDEBUG": "-all,trace+vfs"},
                                         cwd=drive_c, stdout=subprocess.DEVNULL, stderr=fh, timeout=900).returncode
                    secs = time.monotonic() - t0
                p = os.path.join(drive_c, args[0][3:])
                text = open(p, errors="replace").read() if os.path.exists(p) else ""
                tr = open(log, errors="replace").read()
                res.append((got, text, secs, tr.count("reused ("), tr.count("names), kept")))
            outs[mode] = res
        w, v, v2 = outs["wine"], outs["vfs"], outs["vfs2"]
        same_walk = w[0][1] == v[0][1] == v2[0][1]
        same_mut = w[1][1] == v[1][1] == v2[1][1]
        reused = v[0][3] + v2[0][3]
        ok = (all(r[0] == 0 for r in w + v + v2) and same_walk and same_mut and w[0][1].count("\n") > 1000
              and reused > 0 and w[0][3] == 0)
        if not ok:
            for (a, b, what) in ((w[0][1], v[0][1], "walk"), (w[1][1], v[1][1], "mutate"), (v[0][1], v2[0][1], "walk2")):
                if a != b:
                    al, bl = a.splitlines(), b.splitlines()
                    for i in range(min(len(al), len(bl))):
                        if al[i] != bl[i]:
                            print(f"      {exe} {what} first difference at line {i + 1}:\n        wine {al[i][:300]}\n        vfs  {bl[i][:300]}")
                            break
                    else:
                        print(f"      {exe} {what}: {len(al)} vs {len(bl)} lines")
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  vfs {exe}.exe: walk {w[0][1].count(chr(10))} lines "
              f"{'identical' if same_walk else 'DIFFERENT'}, mutate {w[1][1].count(chr(10))} lines "
              f"{'identical' if same_mut else 'DIFFERENT'} (Wine / VFS / VFS again); listings reused {reused}, "
              f"read {v[0][4] + v2[0][4]}; walk {w[0][2]:.1f} s Wine, {v[0][2]:.1f} / {v2[0][2]:.1f} s VFS")
    return failures


def reparse0_probe(wine, run_env, drive_c, prefix):
    """Patch 0066: ReparsePointTag is 0 (Windows' documented value) for plain files and directories
    in FileIdExtdDirectoryInformation and FileIdExtdBothDirectoryInformation listings and in
    FileAttributeTagInformation, with the VFS and with Wine's code (VMMATE_VFS=0), 64-bit and
    WoW64; the listing is repeated after leaving different values on the stack."""
    failures = 0
    server = wine.replace("bin/wine", "bin/wineserver")
    for exe in variants("reparse0"):
        for mode, extra in (("vfs", {}), ("wine", {"VMMATE_VFS": "0"})):
            subprocess.run([server, "-k"], env={"WINEPREFIX": prefix}, timeout=60)
            out = os.path.join(drive_c, f"{exe}-{mode}.out")
            with open(out, "w") as fh:
                got = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\rp-{exe}-{mode}"], env={**run_env, **extra},
                                     cwd=drive_c, stdout=fh, stderr=subprocess.DEVNULL, timeout=300).returncode
            text = open(out, errors="replace").read()
            bad = [l for l in text.splitlines() if l.startswith("BAD")]
            summary = next((l for l in text.splitlines() if l.startswith("entries ")), "no summary")
            ok = got == 0 and not bad
            failures += not ok
            print(f"{'PASS' if ok else 'FAIL'}  reparse0 {exe}.exe {mode}: exit {got}, {summary}"
                  + (f"; first: {bad[0][:160]}" if bad else ""))
    return failures


def imgtail_probe(wine, run_env, drive_c, prefix):
    """patches-arm64/0023: image section tails read as zero although only the pages file data
    may have filled are cleared (tests/engine/imgtail.c), every PE side, with 4 KiB and 16 KiB
    guest pages (VMMATE_PAGE_4K), and with Wine's full clear (VMMATE_IMAGE_CLEAR_ALL=1)."""
    failures = 0
    server = wine.replace("bin/wine", "bin/wineserver")
    for exe in variants("imgtail"):
        for mode, extra in (("4k", {"VMMATE_PAGE_4K": "1"}), ("16k", {"VMMATE_PAGE_4K": "0"}),
                            ("clear-all", {"VMMATE_IMAGE_CLEAR_ALL": "1"})):
            subprocess.run([server, "-k"], env={"WINEPREFIX": prefix}, timeout=60)
            r = subprocess.run([wine, f"C:\\{exe}.exe", "C:\\"], env={**run_env, **extra}, cwd=drive_c,
                               capture_output=True, text=True, errors="replace", timeout=300)
            lines = r.stdout.splitlines()
            bad = [ln for ln in lines if ln.startswith("BAD")]
            checked = sum(1 for ln in lines if "checked" in ln)
            ok = r.returncode == 0 and not bad and checked >= 1
            failures += not ok
            print(f"{'PASS' if ok else 'FAIL'}  imgtail {exe}.exe {mode}: exit {r.returncode}, {checked} image(s) checked"
                  + "".join(f"; {ln}" for ln in lines if ln.startswith("SKIP"))
                  + (f"; first: {bad[0][:160]}" if bad else ""))
    return failures


def stdinwake_probe(wine, run_env, drive_c, prefix):
    """patches-arm64/0023: a synchronous read of a host pipe (stdin) is an idle wait for the
    server's clock tick. stdinwake.exe reads its stdin, which this harness feeds 3 s after start
    (the clock parks meanwhile) and then 1 s apart: every chunk must arrive, in order, and the tick
    count (KUSER_SHARED_DATA) must have advanced like the performance counter across each read
    (a wakeup that did not unpark the clock would leave it up to 1 s behind)."""
    failures = 0
    server = wine.replace("bin/wine", "bin/wineserver")
    chunks = [b"first line\n", b"second\n", b"third chunk without newline"]
    total = sum(len(c) for c in chunks)
    for exe in variants("stdinwake"):
        subprocess.run([server, "-k"], env={"WINEPREFIX": prefix}, timeout=60)
        p = subprocess.Popen([wine, f"C:\\{exe}.exe", str(total), "ticks"], env=run_env, cwd=drive_c,
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        try:
            first = p.stdout.readline()
            time.sleep(3.0)
            for c in chunks:
                p.stdin.write(c)
                p.stdin.flush()
                time.sleep(1.0)
            p.stdin.close()
            out = p.stdout.read().decode(errors="replace")
            rc = p.wait(timeout=60)
        except (OSError, subprocess.TimeoutExpired) as e:
            p.kill()
            out, rc, first = f"BAD {e}", -1, b""
        want = [f"data: {c.decode().upper().splitlines()[0]}" for c in chunks]
        echoed = [ln for ln in out.splitlines() if ln.startswith("data: ")]
        ok = rc == 0 and first.strip() == b"ready" and echoed == want and "BAD" not in out
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  stdinwake {exe}.exe: exit {rc}; "
              + "; ".join(ln for ln in out.splitlines() if ln.startswith(("read", "BAD", "total"))))
    return failures


def reloc_probe(wine, run_env, drive_c, prefix):
    """Patch 0044: pages Wine relocates are saved once per image and address and mapped
    (shared, copy-on-write) by later processes instead of relocated again. reloc.exe/reloc32.exe
    map a DLL with 40k relocations as an image in three processes of one session (the first
    saves the layout, a child with Wine's relocation, a child that maps the layout): every page's
    content, state and protection must be identical; the +module trace must show one save and
    one use, and the layout must be in .vmmate-images."""
    failures = 0
    for exe, dll in ((f"reloc{b}.exe", f"relocbig{b}.dll") for b in BITS):
        log = os.path.join(drive_c, f"{exe}.log")
        rep = os.path.join(drive_c, f"{exe}.txt")
        with open(log, "w") as fh:
            got = subprocess.run([wine, f"C:\\{exe}", f"C:\\{dll}", f"C:\\{exe}.txt"],
                                 env={**run_env, "WINEDEBUG": "-all,trace+module"}, cwd=drive_c,
                                 stdout=subprocess.DEVNULL, stderr=fh, timeout=300).returncode
        text = open(rep, errors="replace").read() if os.path.exists(rep) else ""
        trace = open(log, errors="replace").read()
        saved = sum(1 for ln in trace.splitlines() if dll in ln and "relocated pages saved" in ln)
        used = sum(1 for ln in trace.splitlines() if dll in ln and "relocated from its shared layout" in ln)
        cache = os.path.join(prefix, ".vmmate-images")
        layouts = [f for f in os.listdir(cache) if f.endswith(".rel")] if os.path.isdir(cache) else []
        ok = got == 0 and "result ok" in text and saved == 1 and used == 1 and layouts
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  reloc {exe}: exit {got}, layout saved {saved}x / used {used}x, "
              f"{len(layouts)} .rel layout(s): " + text.replace("\n", "; ")[:400])
    return failures


def volinfo_probe(wine, run_env, drive_c):
    """Patch 0033: volume answers (label, serial, flags, file system, device, file-id
    serial; 64-bit and WoW64; full and fixed-part-only buffers) reused per drive for 2 s must be
    exactly mountmgr's (VMMATE_VOLCACHE=0 = Wine's path, a mountmgr round trip per call)."""
    failures = 0
    for exe in variants("volinfo"):
        outs = {}
        for mode, extra in (("cache", {}), ("wine", {"VMMATE_VOLCACHE": "0"})):
            log = os.path.join(drive_c, f"vol-{exe}-{mode}.log")
            with open(log, "w") as fh:
                got = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\vol-{exe}-{mode}.txt"],
                                     env={**run_env, **extra, "WINEDEBUG": "-all,trace+file"}, cwd=drive_c,
                                     stdout=subprocess.DEVNULL, stderr=fh, timeout=300).returncode
            p = os.path.join(drive_c, f"vol-{exe}-{mode}.txt")
            text = open(p, errors="replace").read() if os.path.exists(p) else ""
            hits = open(log, errors="replace").read().count("from the volume cache")
            us = re.search(r"us_per_call ByHandle ([\d.]+)", text)
            outs[mode] = (got, "\n".join(ln for ln in text.splitlines() if not ln.startswith("us_per_call")), hits,
                          float(us.group(1)) if us else None)
        (g1, o1, h1, us1), (g2, o2, h2, us2) = outs["cache"], outs["wine"]
        if not h1 and not h2:
            failures += lacks(f"volinfo {exe}.exe: engine without the volume cache (patch 0033)")
            continue
        ok = g1 == 0 and g2 == 0 and o1 == o2 and o1.count("ok=1") >= 4 and h1 > 0 and h2 == 0
        if not ok:
            print(f"      exit {g1}/{g2}, ok=1 x{o1.count('ok=1')}: " + o1[:1500].replace(chr(10), " | "))
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  volinfo {exe}.exe: {o1.count(chr(10)) + 1} lines {'identical' if o1 == o2 else 'DIFFERENT'} "
              f"cache/Wine, {h1} cache hits, GetVolumeInformationByHandleW {us1} us (cache) vs {us2} us (Wine)")
    return failures


def hitcache_probe(wine, run_env, drive_c):
    """inproc-msgqueue-afd.md §5e: tests/engine/hitcache.c with the hit-test cache off, on and in
    verify mode, each with a wineserver started with that mode's switches. Every mode must print PASSED; verify must log
    no difference; with the cache on, the bench (an unchanged desktop) must be served from it (hit.hit > 0), and the check's
    ask after kept requests must go to the server (hit.kept > 0: the wrapper's branch ran)."""
    failures = 0
    server = os.path.join(os.path.dirname(wine), "wineserver")
    hits_re = re.compile(r"hitcache pid \d+:.*?hit\.hit (\d+)")
    kept_re = re.compile(r"hitcache pid \d+:.*?hit\.kept (\d+)")
    for exe in variants("hitcache"):
        for mode in ("off", "on", "verify"):
            env = dict(run_env)
            env.pop("VMMATE_NT_OFF", None)
            env.pop("VMMATE_NT_ONLY", None)
            if mode != "off":
                env["VMMATE_NT_ON"] = ",".join(x for x in (env.get("VMMATE_NT_ON", ""), "msgq", "hitcache") if x)
                env["VMMATE_NT_MSGQ_STATS"] = "1"
            if mode == "verify":
                env["VMMATE_NT_VERIFY"] = "hitcache"
            subprocess.run([server, "-k"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=60)
            outs = []
            for args in (["check"], ["bench", "20000"]):
                log = os.path.join(drive_c, f"hitcache-{exe}-{mode}-{args[0]}.log")
                with open(log, "w") as fh:
                    r = subprocess.run([wine, f"C:\\{exe}.exe", *args], env=env, cwd=drive_c, stdout=subprocess.PIPE,
                                       stderr=fh, timeout=300)
                outs.append((r.returncode, r.stdout.decode(errors="replace").replace("\r", ""),
                             open(log, errors="replace").read()))
            bad = [ln for _, out, _ in outs for ln in out.splitlines() if ln.startswith("FAIL")]
            diffs = sum(err.count("verify hitcache:") for _, _, err in outs)
            hits = sum(int(m) for m in hits_re.findall(outs[1][2]))
            bench_hit = hit_detail(nt_stats_lines(outs[1][2], "hitcache"))[1].split(" (want")[0]
            kept = sum(int(m) for m in kept_re.findall(outs[0][2]))
            ok = all(rc == 0 and "PASSED" in out for rc, out, _ in outs) and not diffs
            ok = ok and (mode != "on" or (hits > 0 and kept > 0))
            failures += not ok
            ns = next((ln for ln in outs[1][1].splitlines() if ln.startswith("bench")), "no bench line")
            print(f"{'PASS' if ok else 'FAIL'}  hitcache {exe}.exe {mode}: {ns}; {bench_hit}; hit.kept {kept}; verify diffs {diffs}"
                  + (f"; {bad[:5]}" if bad else ""))
    return failures


def nt_stats_lines(err, tag):
    """{counter: value} of each vmmate-nt exit line "<tag> pid N: <name> <n> ..." in a run's stderr (msgq and hitcache:
    VMMATE_NT_MSGQ_STATS=1; afd: VMMATE_NT_AFD_STATS=1). Counters that stayed 0 are not printed."""
    out = []
    for m in re.finditer(rf"\b{tag} pid \d+:([^\n]*)", err):
        f = m.group(1).split()
        out.append({k: int(v) for k, v in zip(f[::2], f[1::2]) if v.isdigit()})
    return out


def msgq_attach_ok(lines, posts, local):
    """(ok, detail) of one msgqattach run's msgq lines. The probe's own process is the line with the most posts
    (services of the environment print theirs too). local: its posts must land in the process (msgq.post > 0, no
    msgq.post_noarea); else none may (msgq.post 0 on every line: the server's kill switch held)."""
    own = max(lines, key=lambda s: s.get("msgq.post", 0) + s.get("msgq.post_noarea", 0), default={})
    post, noarea = own.get("msgq.post", 0), own.get("msgq.post_noarea", 0)
    detail = f"msgq.post {post}, msgq.post_noarea {noarea} of {posts} posts"
    if local:
        return post > 0 and noarea == 0, detail
    if not lines:  # the client prints its line whenever it counted (post_noarea included): none means it never ran
        return False, "no msgq stats line"
    return all(s.get("msgq.post", 0) == 0 for s in lines), detail


def afd_bench_ok(out, n):
    """(ok, why) of afdprobe bench's own line: every one of its n receives on the empty non-blocking socket must have
    answered WSAEWOULDBLOCK, else its socket failed (a failure of its own, not a fallback of the route)."""
    m = re.search(r"bench empty-recv (\d+) calls \((\d+) wouldblock\)", out)
    if not m:
        return False, "no bench line: afdprobe did not run its bench"
    if int(m.group(2)) != n:
        return False, (f"only {m.group(2)} of {n} empty receives answered WSAEWOULDBLOCK: the probe's socket failed, "
                       "not a fallback")
    return True, ""


def hit_detail(lines):
    """(ok, detail) of a hitcache bench's lines: hit.hit > 0, with hit.miss and hit.store to tell the two ways it can
    be 0. All three 0: no lookup saw a stamp (hit.rs stamp() is 0 while the process's msgq object is not attached, or
    with the server's hitcache side off). Misses with stores: the window-tree stamp changed between lookups."""
    own = max(lines, key=lambda s: sum(s.get(k, 0) for k in ("hit.hit", "hit.miss", "hit.store")), default={})
    h, m, s = (own.get(k, 0) for k in ("hit.hit", "hit.miss", "hit.store"))
    why = "" if h else (" (no lookup saw a stamp: msgq object not attached or the server's hitcache side off)"
                        if not m and not s else " (the window-tree stamp moved between lookups)")
    return h > 0, f"hit.hit {h}, hit.miss {m}, hit.store {s} (want hit.hit > 0){why}"


def route_ran(lines, counter):
    """(ok, detail): some process counted `counter` (the in-process route ran)."""
    n = max((s.get(counter, 0) for s in lines), default=0)
    return n > 0, f"{counter} {n}"


def msgq_attach_selftest():
    """nt_stats_lines, msgq_attach_ok and route_ran on fixed lines (no engine)."""
    err = ("vmmate-nt: msgq pid 41: msgq.post_noarea 3\n"
           "vmmate-nt: msgq pid 40: msgq.post 198 msgq.post_full 2 msgq.wake 7\n"
           "vmmate-nt: hitcache pid 40: hit.hit 1999 hit.miss 1\n"
           "vmmate-nt: afd pid 52: afd.recvmsg 1000 afd.fast_eagain 999 afd.slow_notable 1\n")
    lines = nt_stats_lines(err, "msgq")
    assert lines == [{"msgq.post_noarea": 3}, {"msgq.post": 198, "msgq.post_full": 2, "msgq.wake": 7}], lines
    assert msgq_attach_ok(lines, 200, True)[0]
    r47 = nt_stats_lines("vmmate-nt: msgq pid 40: msgq.post_noarea 200\n", "msgq")
    assert not msgq_attach_ok(r47, 200, True)[0]
    assert msgq_attach_ok(r47, 200, False)[0]
    assert not msgq_attach_ok([], 200, True)[0]
    assert msgq_attach_ok([], 200, False) == (False, "no msgq stats line")
    assert afd_bench_ok("bench empty-recv 1000 calls (1000 wouldblock): 90 ns per call\n", 1000)[0]
    assert afd_bench_ok("bench empty-recv 1000 calls (0 wouldblock): 90 ns per call\n", 1000) == (
        False, "only 0 of 1000 empty receives answered WSAEWOULDBLOCK: the probe's socket failed, not a fallback")
    assert not afd_bench_ok("", 1000)[0]
    assert not msgq_attach_ok(lines, 200, False)[0]
    assert not msgq_attach_ok(nt_stats_lines("msgq pid 9: msgq.post 150 msgq.post_noarea 50\n", "msgq"), 200, True)[0]
    assert route_ran(nt_stats_lines(err, "hitcache"), "hit.hit") == (True, "hit.hit 1999")
    assert route_ran(nt_stats_lines(err, "afd"), "afd.fast_eagain") == (True, "afd.fast_eagain 999")
    assert not route_ran(nt_stats_lines("afd pid 3: afd.recvmsg 1000 afd.slow_notable 1000\n", "afd"),
                         "afd.fast_eagain")[0]
    assert not route_ran([], "hit.hit")[0]
    assert hit_detail(nt_stats_lines("hitcache pid 7: hit.hit 1999 hit.miss 1 hit.store 1\n", "hitcache"))[0]
    assert "no lookup saw a stamp" in hit_detail(nt_stats_lines("hitcache pid 7:\n", "hitcache"))[1]
    assert "stamp moved" in hit_detail(nt_stats_lines("hitcache pid 7: hit.miss 2000 hit.store 2000\n", "hitcache"))[1]
    print("msgq attach selftest ok")


def msgqattach_probe(wine, run_env, drive_c, shared=False, posts=200):
    """inproc-msgqueue-afd.md §5d: every PE side, each case on a wineserver of its own (the old one
    killed and waited for, `wineserver -w`, bounded: an old server that lingers would otherwise hold the prefix and
    serve the case with its environment).
    msgqattach (the check.sh gate): the engine's defaults, no VMMATE_NT_ON/OFF anywhere. msgqattach.exe's posts must
    land in the process (msgq.post > 0, no msgq.post_noarea); hitcache.exe bench's hit tests must be served by the
    hit-test cache (hit.hit > 0); afdprobe.exe bench's empty non-blocking receives must be answered in the process
    (afd.fast_eagain > 0).
    msgqshared: a persistent server started with VMMATE_NT_OFF=msgq, alone (the kill switch) or with VMMATE_NT_ON=msgq
    beside it (diff-fuzz's old oracle arm), must take every post (msgq.post 0 on every line): OFF is an absolute kill
    on the server. A probe that ran on a server it started itself (defaults) would post locally and fail the case."""
    failures = 0
    server = os.path.join(os.path.dirname(wine), "wineserver")
    unitrun.no_lan(server)  # as a wine-started server would run
    pfx = {"WINEPREFIX": run_env["WINEPREFIX"]}
    base = {k: v for k, v in run_env.items()
            if k not in ("VMMATE_NT_ON", "VMMATE_NT_OFF", "VMMATE_NT_ONLY", "VMMATE_NT_VERIFY", "VMMATE_NT")}
    quiet = {"stdin": subprocess.DEVNULL, "stdout": subprocess.DEVNULL, "stderr": subprocess.DEVNULL}

    def fresh_server(srv_env):
        """None, or why the case cannot run: the old server must be gone; srv_env: a persistent one started with it
        must hold the prefix."""
        try:
            subprocess.run([server, "-k"], env=pfx, timeout=60, **quiet)
            subprocess.run([server, "-w"], env=pfx, timeout=60, **quiet)
        except subprocess.TimeoutExpired:
            return "the old wineserver did not exit within 60 s of wineserver -k"
        if srv_env is None:
            return None
        r = subprocess.run([server, "-p120"], env={**base, **srv_env}, timeout=60, **quiet)  # bounded persistence
        if r.returncode:
            return f"wineserver -p exited {r.returncode}"
        for _ in range(20):
            try:
                subprocess.run([server, "-w"], env=pfx, timeout=1, **quiet)
            except subprocess.TimeoutExpired:  # it holds the prefix
                return None
            time.sleep(0.2)
        return "the server started with wineserver -p does not hold the prefix"

    def run(exe, args, extra, tag):
        log = os.path.join(drive_c, f"msgqattach-{exe}-{tag}.log")
        try:
            with open(log, "w") as fh:
                r = subprocess.run([wine, f"C:\\{exe}.exe", *args], env={**base, **extra}, cwd=drive_c,
                                   stdout=subprocess.PIPE, stderr=fh, timeout=120)
            rc, out = r.returncode, r.stdout.decode(errors="replace").replace("\r", "")
        except subprocess.TimeoutExpired:
            rc, out = "timeout", ""
        return rc, out, open(log, errors="replace").read()

    def report(ok, what, detail):
        nonlocal failures
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  msgq{'shared' if shared else 'attach'} {what}: {detail}")

    modes = [("server-on-off", "server VMMATE_NT_ON=msgq VMMATE_NT_OFF=msgq",
              {"VMMATE_NT_ON": "msgq", "VMMATE_NT_OFF": "msgq"}),
             ("server-off", "server VMMATE_NT_OFF=msgq", {"VMMATE_NT_OFF": "msgq"})] if shared \
        else [("defaults", "engine defaults", None)]
    stats = {"VMMATE_NT_MSGQ_STATS": "1"}
    for exe in variants("msgqattach"):
        sfx = exe[len("msgqattach"):]
        for tag, label, srv_env in modes:
            why = fresh_server(srv_env)
            if why:
                report(False, f"{exe}.exe {label}", why)
                continue
            try:
                rc, out, err = run(exe, [str(posts)], stats, tag)
                ok, detail = msgq_attach_ok(nt_stats_lines(err, "msgq"), posts, srv_env is None)
                bad = [ln for ln in out.splitlines() if ln.startswith("FAIL")]
                report(ok and rc == 0 and "PASSED" in out, f"{exe}.exe {label}",
                       f"exit={rc}; {detail} (want {'all local' if srv_env is None else 'none local'})"
                       + (f"; {bad[:3]}" if bad else ""))
                if srv_env is None:
                    rc, _, err = run(f"hitcache{sfx}", ["bench", "2000"], stats, tag)
                    ok, detail = hit_detail(nt_stats_lines(err, "hitcache"))
                    report(ok and rc == 0, f"hitcache{sfx}.exe bench {label}", f"exit={rc}; {detail}")
                    if not os.path.exists(os.path.join(drive_c, f"afdprobe{sfx}.exe")):
                        report(False, f"afdprobe{sfx}.exe bench {label}", "afdprobe did not build (see the WARN line)")
                        continue
                    rc, out, err = run(f"afdprobe{sfx}", ["bench", "1000"], {"VMMATE_NT_AFD_STATS": "1"}, tag)
                    sock_ok, why = afd_bench_ok(out, 1000)
                    if rc != 0 or not sock_ok:
                        report(False, f"afdprobe{sfx}.exe bench {label}", f"exit={rc}; {why or 'probe failed'}")
                        continue
                    ok, detail = route_ran(nt_stats_lines(err, "afd"), "afd.fast_eagain")
                    report(ok, f"afdprobe{sfx}.exe bench {label}",
                           f"exit={rc}; {detail} (want > 0; 0 = the receives went to the wineserver)")
            finally:
                if srv_env is not None:
                    subprocess.run([server, "-k"], env=pfx, timeout=60, **quiet)
    return failures


def pecores_probe(wine, run_env, drive_c):
    """hybrid cores as Windows sees them, with VMMATE_NT_ON=pecores and without
    (VMMATE_CPU_TOPO=0) (tests/engine/pecores.c, every PE side). Expected counts from hw.perflevel0/1.logicalcpu."""
    def sysctl(name):
        r = subprocess.run(["/usr/sbin/sysctl", "-n", name], capture_output=True, text=True)
        v = r.stdout.strip()
        return int(v) if r.returncode == 0 and v.isdigit() else 0
    fast, slow = sysctl("hw.perflevel0.logicalcpu"), sysctl("hw.perflevel1.logicalcpu")
    phys = sysctl("hw.physicalcpu")
    if sysctl("hw.nperflevels") != 2 or not fast or not slow:
        print("SKIP  pecores: not a two-level hybrid host")
        return 0
    failures = 0
    server = os.path.join(os.path.dirname(wine), "wineserver")
    for exe in variants("pecores"):
        for mode, args in (("on", ["on", str(fast), str(slow)]), ("legacy", ["legacy"]), ("off", ["off", str(phys)])):
            env = dict(run_env)
            env.pop("VMMATE_NT_ON", None)
            env.pop("VMMATE_NT_OFF", None)
            env.pop("VMMATE_CPU_TOPO", None)
            if mode != "off":
                env["VMMATE_NT_ON"] = "pecores"
            else:
                # VMMATE_CPU_TOPO is on by default since the all-on build (74b, first in engine r60): off is =0
                env["VMMATE_CPU_TOPO"] = "0"
            if mode == "legacy":  # Wine's Mach policies for priorities (the A/B arm)
                env["VMMATE_NT_OFF"] = "peprio"
            # the server reads the switches once: each mode gets a server started with its own environment
            subprocess.run([server, "-k"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=60)
            log = os.path.join(drive_c, f"pecores-{exe}-{mode}.txt")
            with open(log, "w") as fh:
                got = subprocess.run([wine, f"C:\\{exe}.exe", *args], env=env, cwd=drive_c, stdout=fh,
                                     stderr=subprocess.DEVNULL, timeout=120).returncode
            lines = open(log, errors="replace").read().replace("\r", "").splitlines()
            bad = [ln for ln in lines if ln.startswith("FAIL")]
            ok = got == 0 and not bad and "PASSED" in lines
            failures += not ok
            print(f"{'PASS' if ok else 'FAIL'}  pecores {exe}.exe {mode}: exit {got}" + (f"; {bad}" if bad else ""))
            for ln in lines:
                if ln.startswith(("cores ", "thread ", "prio ", "wake ", "mmcss ", "cpusets ", "bench ")):
                    print("        " + ln)
    return failures


def cputopo_probe(wine, run_env, drive_c):
    """The topology and placement a game sees with VMMATE_CPU_TOPO (tests/engine/cputopo.c, every PE
    side): on (=trace, so ntdll logs each thread's QoS class into the stderr log) and off (=0). Expected counts from
    hw.perflevel0/1.logicalcpu."""
    def sysctl(name):
        r = subprocess.run(["/usr/sbin/sysctl", "-n", name], capture_output=True, text=True)
        v = r.stdout.strip()
        return int(v) if r.returncode == 0 and v.isdigit() else 0
    fast, slow = sysctl("hw.perflevel0.logicalcpu"), sysctl("hw.perflevel1.logicalcpu")
    if sysctl("hw.nperflevels") != 2 or not fast or not slow:
        print("SKIP  cputopo: not a two-level hybrid host")
        return 0
    failures = 0
    server = os.path.join(os.path.dirname(wine), "wineserver")
    for exe in variants("cputopo"):
        for mode, args, topo in (("on", ["on", str(fast), str(slow)], "trace"), ("off", ["off", str(fast + slow)], "0")):
            env = dict(run_env)
            for k in ("VMMATE_NT_ON", "VMMATE_NT_OFF", "VMMATE_QOS", "VMMATE_CPU_TOPO"):
                env.pop(k, None)
            env["VMMATE_CPU_TOPO"] = topo
            # the server reads the switches once: each mode gets a server started with its own environment
            subprocess.run([server, "-k"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=60)
            log = os.path.join(drive_c, f"cputopo-{exe}-{mode}.txt")
            with open(log, "w") as fh, open(log + ".stderr", "w") as eh:
                got = subprocess.run([wine, f"C:\\{exe}.exe", *args], env=env, cwd=drive_c, stdout=fh, stderr=eh,
                                     timeout=180).returncode
            lines = open(log, errors="replace").read().replace("\r", "").splitlines()
            qos = [ln for ln in open(log + ".stderr", errors="replace").read().splitlines() if "cpu-topo:" in ln]
            bad = [ln for ln in lines if ln.startswith("FAIL")]
            ok = got == 0 and not bad and "PASSED" in lines
            failures += not ok
            print(f"{'PASS' if ok else 'FAIL'}  cputopo {exe}.exe {mode}: exit {got}, {len(qos)} QoS changes logged"
                  + (f"; {bad}" if bad else ""))
            for ln in lines:
                if ln.startswith(("topo ", "cpuid ", "thread ")):
                    print("        " + ln)
    return failures


def sleeppace_probe(wine, run_env, drive_c):
    """perf-v1: the clocks and sleeps games pace frames with (Game Maker, Blitz3D): after
    timeBeginPeriod(1), Sleep(n) ends within n..n+2 ms and timeGetTime steps by 1 ms; GetTickCount's
    step is printed (tests/engine/sleeppace.c, every PE side)."""
    failures = 0
    for exe in variants("sleeppace"):
        log = os.path.join(drive_c, f"sleeppace-{exe}.txt")
        with open(log, "w") as fh:
            got = subprocess.run([wine, f"C:\\{exe}.exe"], env=run_env, cwd=drive_c, stdout=fh,
                                 stderr=subprocess.DEVNULL, timeout=120).returncode
        lines = open(log, errors="replace").read().replace("\r", "").splitlines()
        bad = [ln for ln in lines if ln.startswith("FAIL")]
        ok = got == 0 and not bad and "PASSED" in lines
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  sleeppace {exe}.exe: exit {got}" + (f"; {bad}" if bad else ""))
        for ln in lines:
            if not ln.startswith(("PASSED", "FAILED")):
                print("        " + ln)
    return failures


def yieldlat_probe(wine, run_env, drive_c):
    """SwitchToThread and Sleep(0) return at once when nothing else of the process is
    ready, as on Windows: p50 < 10 us for 2000 back-to-back calls and for a 300 ms poll (tests/engine/yieldlat.c,
    every PE side). Arm "park off" (VMMATE_NT_YIELD_PARK=0) is counted. Arm "default" is counted only with
    VMMATE_YIELDLAT_STRICT=1 (the YIELD-PARK rework runs it so); otherwise a miss there is KNOWN-OPEN,
    since YIELD-PARK parks 50-400 us on every yield of a run. At load >= 4 (sampled before and after each run) another
    process's thread can be ready, so nothing is counted (INFO). A run past 120 s is a failure of its arm."""
    failures = 0
    strict = os.environ.get("VMMATE_YIELDLAT_STRICT") == "1"
    for exe in variants("yieldlat"):
        for arm, extra in (("park off", {"VMMATE_NT_YIELD_PARK": "0"}), ("default", {})):
            log = os.path.join(drive_c, f"yieldlat-{exe}-{arm.replace(' ', '')}.txt")
            load = os.getloadavg()[0]
            with open(log, "w") as fh:
                try:
                    got = subprocess.run([wine, f"C:\\{exe}.exe"], env={**run_env, **extra}, cwd=drive_c, stdout=fh,
                                         stderr=subprocess.DEVNULL, timeout=120).returncode
                except subprocess.TimeoutExpired:
                    got = "timeout"
            load = max(load, os.getloadavg()[0])
            lines = open(log, errors="replace").read().replace("\r", "").splitlines()
            ok = got == 0 and "PASSED" in lines
            detail = "; ".join(ln.strip() for ln in lines if ln.startswith(("ok", "FAIL")))
            counted = load < 4 and (arm == "park off" or strict)
            tag = "PASS" if ok else ("FAIL" if counted else ("INFO" if load >= 4 else "KNOWN-OPEN"))
            failures += counted and not ok
            note = f" (load {load:.1f} >= 4, not counted)" if load >= 4 else ""
            print(f"{tag}  yieldlat {exe}.exe ({arm}): exit {got}; {detail}{note}")
    return failures


def dmpath_probe(wine, run_env, drive_c):
    """engine patch 0198 (perf-v1 lane patch 0002): DirectMusic audio paths of one kind share the performance's synth
    port: 40 CreateStandardAudioPath + Release cycles in < 400 ms (a new port per path stopped and
    started a synth sink thread each time: ~50 ms a path), alternating mono/stereo ones too, and an
    application's port assigned to block 0 makes the next AddPort(NULL) create a port. Exit 2 (no DirectMusic or audio output)
    is a skip (tests/engine/dmpath.c, every PE side)."""
    failures = 0
    for exe in variants("dmpath"):
        log = os.path.join(drive_c, f"dmpath-{exe}.txt")
        with open(log, "w") as fh:
            got = subprocess.run([wine, f"C:\\{exe}.exe"], env=run_env, cwd=drive_c, stdout=fh,
                                 stderr=subprocess.DEVNULL, timeout=180).returncode
        lines = open(log, errors="replace").read().replace("\r", "").splitlines()
        if got == 2:
            print(f"SKIP  dmpath {exe}.exe: {lines[:1]}")
            continue
        ok = got == 0 and "PASSED" in lines
        failures += not ok
        detail = "; ".join(ln.strip() for ln in lines if ln.startswith(("ok", "FAIL")))
        print(f"{'PASS' if ok else 'FAIL'}  dmpath {exe}.exe: exit {got}; {detail}")
    return failures


def timeres_probe(wine, run_env, drive_c):
    """Patches 0047/0048: the timer resolution follows Windows' rules and a select()/
    WSAPoll 1 ms timeout ends on the 15.625 ms tick unless the process asked for 1 ms; with
    VMMATE_TIMER_COALESCE=0 the timeouts are exact again (the resolution rules stay)."""
    failures = 0
    for exe in variants("timeres"):
        for mode, extra in (("tick", {}), ("exact", {"VMMATE_TIMER_COALESCE": "0"})):
            log = os.path.join(drive_c, f"timeres-{exe}-{mode}.txt")
            with open(log, "w") as fh:
                got = subprocess.run([wine, f"C:\\{exe}.exe", mode], env={**run_env, **extra}, cwd=drive_c,
                                     stdout=fh, stderr=subprocess.DEVNULL, timeout=120).returncode
            lines = open(log, errors="replace").read().replace("\r", "").splitlines()
            if lines and lines[0].startswith("FAIL query") and "(10000)" in lines[0]:
                failures += lacks(f"timeres {exe}.exe: engine without patch 0047 (Wine's fixed 1 ms resolution)")
                break
            bad = [ln for ln in lines if ln.startswith("FAIL")]
            ok = got == 0 and not bad and "PASSED" in lines
            failures += not ok
            polls = "; ".join(ln.split(" ", 1)[1].strip() for ln in lines if "select 1 ms" in ln or "WSAPoll" in ln)
            print(f"{'PASS' if ok else 'FAIL'}  timeres {exe}.exe {mode}: exit {got}; {polls}" + (f"; {bad}" if bad else ""))
    return failures


def regread_probe(wine, run_env, drive_c):
    """Patch 0040 (vmmate-server registry mirror): the same reads answered from the mirror
    (default) and by the server (VMMATE_REGFAST=0) must be identical, byte for byte: a full
    walk of the registry (every class, every buffer size) and the semantics cases, 64-bit and
    WoW64. The mirror must answer most reads (VMMATE_REGFAST_STATS counters)."""
    failures = 0
    stats_re = re.compile(r"regfast-stats pid=(\w+) served=([\d,]+) missed=([\d,]+)")
    exes = [e for e in os.environ.get("VMMATE_REGREAD_EXES", ",".join(variants("regread"))).split(",") if e]
    for exe in exes:
        for mode in ("walk", "semantics"):
            outs = {}
            for side, extra in (("mirror", {}), ("server", {"VMMATE_REGFAST": "0"}), ("mirror2", {})):
                log = os.path.join(drive_c, f"rr-{exe}-{mode}-{side}.log")
                with open(log, "w") as fh:
                    got = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\rr-{exe}-{mode}-{side}.txt", mode],
                                         env={**run_env, **extra, "VMMATE_REGFAST_STATS": "1"}, cwd=drive_c,
                                         stdout=subprocess.DEVNULL, stderr=fh, timeout=1800).returncode
                p = os.path.join(drive_c, f"rr-{exe}-{mode}-{side}.txt")
                text = open(p, errors="replace").read() if os.path.exists(p) else ""
                served = missed = 0
                for m in stats_re.finditer(open(log, errors="replace").read()):
                    served += sum(map(int, m.group(2).split(",")))
                    missed += sum(map(int, m.group(3).split(",")))
                outs[side] = (got, text, served, missed)
            (g1, o1, s1, m1), (g2, o2, s2, m2), (g3, o3, s3, m3) = outs["mirror"], outs["server"], outs["mirror2"]
            if not s1 and not s3:
                failures += lacks(f"regread {exe}.exe {mode}: engine without the registry mirror (patch 0040)")
                continue
            same = o1 == o2 or o3 == o2
            ok = g1 == 0 and g2 == 0 and same and s2 == 0 and s1 > m1
            if not same:
                a, b = (o1 if o1 != o2 else o3).splitlines(), o2.splitlines()
                diff = [f"  mirror: {x}\n  server: {y}" for x, y in zip(a, b) if x != y][:8]
                print(f"      {len(a)} vs {len(b)} lines; first differences:\n" + "\n".join(diff))
            failures += not ok
            last = o1.splitlines()[-1] if mode == "walk" and o1 else ""
            print(f"{'PASS' if ok else 'FAIL'}  regread {exe}.exe {mode}: {o1.count(chr(10))} lines "
                  f"{'identical' if same else 'DIFFERENT'} mirror/server, mirror answered {s1} of {s1 + m1} reads "
                  f"(second run {s3} of {s3 + m3}), exit {g1}/{g2}/{g3} {last}")
        for side, extra in (("mirror", {}), ("server", {"VMMATE_REGFAST": "0"})):
            p = os.path.join(drive_c, f"rr-{exe}-bench-{side}.txt")
            subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\rr-{exe}-bench-{side}.txt", "bench"], env={**run_env, **extra},
                           cwd=drive_c, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=600)
            text = open(p, errors="replace").read().replace("us_per_call ", "") if os.path.exists(p) else "(no output)"
            print(f"      regread {exe}.exe bench {side}: " + "; ".join(text.strip().splitlines()))
    return failures


def wmread_probe(wine, run_env, drive_c):
    """Patch 0049 (the user mirror): the scripted window/property/hook run gives byte-identical
    output with the mirror, without it (VMMATE_USERFAST=0) and with every answered read checked
    against the server (VMMATE_USERFAST_VERIFY=1, which must report no difference), 64-bit and
    WoW64; the mirror must answer property reads, hook lookups and hook chains. Patch 0050 (kept
    requests): the mirror side keeps paints, timers and window text for the thread's next request
    (the server and verify sides do not), and the outputs must still be identical."""
    failures = 0
    stats_re = re.compile(r"userfast-stats pid=\w+ hits=([\d,]+) misses=([\d,]+) verify_bad=(\d+)(?: batch=([\d,]+))?")
    for exe in variants("wmread"):
        outs = {}
        for side, extra in (("mirror", {"VMMATE_REGFAST_STATS": "1"}), ("server", {"VMMATE_USERFAST": "0"}),
                            ("verify", {"VMMATE_REGFAST_STATS": "1", "VMMATE_USERFAST_VERIFY": "1"}),
                            # patch 0054: reads over kept writes, each checked after they are sent
                            ("verify2", {"VMMATE_REGFAST_STATS": "1", "VMMATE_USERFAST_VERIFY": "2"})):
            log = os.path.join(drive_c, f"wr-{exe}-{side}.log")
            with open(log, "w") as fh:
                got = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\wr-{exe}-{side}.txt"], env={**run_env, **extra},
                                     cwd=drive_c, stdout=subprocess.DEVNULL, stderr=fh, timeout=600).returncode
            subprocess.run([wine.replace("bin/wine", "bin/wineserver"), "-w"], env={"WINEPREFIX": run_env["WINEPREFIX"]},
                           timeout=120)
            p = os.path.join(drive_c, f"wr-{exe}-{side}.txt")
            text = open(p, "rb").read() if os.path.exists(p) else b""
            hits = [0] * 17
            misses = [0] * 17
            bad = 0
            batch = None
            for m in stats_re.finditer(open(log, errors="replace").read()):
                hits = [a + int(b) for a, b in zip(hits, m.group(1).split(","))]
                misses = [a + int(b) for a, b in zip(misses, m.group(2).split(","))]
                bad += int(m.group(3))
                if m.group(4):
                    batch = [a + int(b) for a, b in zip(batch or [0, 0, 0], m.group(4).split(","))]
            outs[side] = (got, text, hits, bad, batch, misses)
        (g1, o1, h1, _, k1, m1), (g2, o2, h2, _, _, _), (g3, o3, h3, b3, k3, _) = outs["mirror"], outs["server"], outs["verify"]
        g4, o4, _, b4, _, _ = outs["verify2"]
        if not any(h1):
            failures += lacks(f"wmread {exe}.exe: engine without the user mirror (patch 0049)")
            continue
        # an engine without patch 0054 treats VERIFY=2 as off: the same output, no differences counted
        same = o1 == o2 == o3 == o4
        b3 += b4
        ok = g1 == g2 == g3 == g4 == 0 and same and b3 == 0 and o1.rstrip().endswith(b"== end") and h1[0] > 0 and h1[2] > 0 \
            and h1[3] > 0 and h1[4] > 0 and (k1 is None or (k1[0] > 0 and not (k3 or [0])[0]))
        if not same:
            a, b = o1.decode(errors="replace").splitlines(), o2.decode(errors="replace").splitlines()
            print("      first differences:\n" + "\n".join(f"  mirror: {x}\n  server: {y}" for x, y in zip(a, b) if x != y)[:2000])
        failures += not ok
        lines = o1.count(b"\n")
        print(f"{'PASS' if ok else 'FAIL'}  wmread {exe}.exe: {lines} lines {'identical' if same else 'DIFFERENT'} "
              f"mirror/server/verify, verify differences {b3}, served props {h1[0]}+{h1[1]} hook info {h1[2]} "
              f"chains {h1[3]} ends {h1[4]}, exit {g1}/{g2}/{g3}"
              + (f", kept {k1[0]} requests in {k1[1]} batches" if k1 else "")
              + (f", regions served surface {h1[9]}/{h1[9] + m1[9]} visible {h1[10]}/{h1[10] + m1[10]}"
                 if h1[9] + m1[9] + h1[10] + m1[10] else "")
              + (f", predicted moves {h1[11]}/{h1[11] + m1[11]} infos {h1[12]}/{h1[12] + m1[12]} inits {h1[13]}/{h1[13] + m1[13]}"
                 f" carets {h1[14]}/{h1[14] + m1[14]} paints {h1[15]}/{h1[15] + m1[15]}"
                 f" redraws {h1[16]}/{h1[16] + m1[16]}"
                 if sum(h1[11:17]) + sum(m1[11:17]) else ""))
    return failures


def suspwait_probe(wine, run_env, drive_c, name="suspwait"):
    """F-new-ffx: SuspendThread/GetThreadContext/ResumeThread against threads that keep entering
    and leaving untimed waits must always be answered (tests/engine/suspwait.c; Firefox's UI thread
    waited for ever in NtGetContextThread when a suspension raced a native call). With name
    "cvwakeall": WakeAllConditionVariable wakes every timed SleepConditionVariableSRW waiter."""
    failures = 0
    secs = os.environ.get("VMMATE_SUSPWAIT_SECS", "20")
    for exe in variants(name):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt(name, exe)
            continue
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe", secs, "4"], env=run_env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=int(secs) + 60)
            got, out = r.returncode, r.stdout.decode(errors="replace").strip().splitlines()
        except subprocess.TimeoutExpired:
            got, out = "timeout", []
        ok = got == 0 and bool(out) and out[-1].strip() == f"{name} ok"
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  {name} {exe}.exe: exit {got}, {'; '.join(o.strip() for o in out[-2:])}")
    return failures


def tpidle_probe(wine, run_env, drive_c):
    """TP-RUST (lane patch TP1: Wine 11.21's 60 s THREADPOOL_WORKER_TIMEOUT): every pool worker a
    burst spawned is still alive after a 7 s idle gap (tests/engine/tpidle.c; under Wine 11.0's 5 s the extra ones
    exit). About 8 s per PE side. Only with --only tpidle: engines without TP1 (ref1 before the train installs
    it, the frozen Rosetta engines) fail it by design."""
    failures = 0
    for exe in variants("tpidle"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += 1
            print(f"FAIL  tpidle {exe}.exe: not built")
            continue
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe", "7", "4"], env=run_env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=120)
            got, out = r.returncode, r.stdout.decode(errors="replace").strip().splitlines()
        except subprocess.TimeoutExpired:
            got, out = "timeout", []
        ok = got == 0 and bool(out) and out[-1].strip() == "tpidle ok"
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  tpidle {exe}.exe: exit {got}, {'; '.join(o.strip() for o in out[-2:])}")
    return failures


def tppost_probe(wine, run_env, drive_c):
    """TP-RUST gate: the thread pool's post-to-callback latency (p50/p99 at gaps 0, 50 us and
    2 ms) and 8-poster throughput, as "time tppost_*" lines per PE side (tests/engine/tppost.c). A measurement,
    not a pass/fail property: PASS means the bench ran to "tppost ok".
    Only with --only tppost. VMMATE_TPPOST_DIR=<dir>: its tppostx64.exe and tppost32.exe replace this build's, so
    the line times the same binaries on both runtimes (880 row 448 M1)."""
    failures = 0
    pre = os.environ.get("VMMATE_TPPOST_DIR")
    for sfx in ("x64", "32"):
        if pre and os.path.exists(os.path.join(pre, f"tppost{sfx}.exe")):
            shutil.copy(os.path.join(pre, f"tppost{sfx}.exe"), drive_c)
            print(f"tppost{sfx}.exe from {pre}")
    for exe in variants("tppost"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += 1
            print(f"FAIL  tppost {exe}.exe: not built")
            continue
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe", "2000", "8"], env=run_env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=240)
            got, out = r.returncode, r.stdout.decode(errors="replace").replace("\r", "").strip().splitlines()
        except subprocess.TimeoutExpired:
            got, out = "timeout", []
        ok = got == 0 and bool(out) and out[-1].strip() == "tppost ok"
        failures += not ok
        for line in out:
            if line.startswith("time tppost_"):
                print(f"TPPOST {exe} {line[5:].strip()}")
        print(f"{'PASS' if ok else 'FAIL'}  tppost {exe}.exe: exit {got}")
    return failures


def frozen_pids(name):
    """The host processes whose command line names suspack's frozen child (ps shows no environment for a Wine
    program, so the name carries a token of its own for each run)."""
    ps = subprocess.run(["ps", "-axww", "-o", "pid=,command="], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                        timeout=30).stdout.decode(errors="replace")
    return [int(ln.split(None, 1)[0]) for ln in ps.splitlines() if f"child {name}" in ln]


def suspack_timeout_run(argv, env, cwd, limit=300):
    """Runs "suspack timeout" and answers its lines: "freeze NAME" stops that child process (SIGSTOP), "thaw NAME" lets
    it go on. Returns (exit code or "timeout", output, stderr). No process stays stopped. argv gets one more argument,
    this run's token: every name starts with "suspack-frozen-TOKEN-"."""
    held, out = [], []
    token = os.urandom(8).hex()
    mine = f"suspack-frozen-{token}-"
    with tempfile.TemporaryFile() as fe:
        p = subprocess.Popen([*argv, token], env=env, cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=fe)
        late = threading.Event()
        timer = threading.Timer(limit, lambda: (late.set(), p.kill()))
        timer.start()

        def end_held():
            """The program ended: a child it left, stopped or not, holds the output pipe open and must go too."""
            p.wait()
            for pid in frozen_pids(mine):
                with contextlib.suppress(ProcessLookupError):
                    os.kill(pid, signal.SIGKILL)

        ender = threading.Thread(target=end_held, daemon=True)
        ender.start()
        try:
            for raw in p.stdout:
                line = raw.decode(errors="replace").strip()
                out.append(line)
                word, _, name = line.partition(" ")
                if word not in ("freeze", "thaw") or not name.startswith(mine):
                    continue
                if word == "freeze":
                    for pid in frozen_pids(name):
                        os.kill(pid, signal.SIGSTOP)
                        held.append(pid)
                    done = bool(held)
                else:
                    done = bool(held)
                    while held:
                        os.kill(held.pop(), signal.SIGCONT)
                p.stdin.write(b"done\n" if done else b"no\n")
                p.stdin.flush()
            code = p.wait(timeout=60)
        except (OSError, subprocess.TimeoutExpired) as e:
            out.append(f"FAIL frozen: the probe lost the program ({e})")
            p.kill()
            code = p.wait()
        finally:
            timer.cancel()
            if p.poll() is None:
                p.kill()
            ender.join(timeout=60)
            p.stdout.close()
            with contextlib.suppress(OSError):
                p.stdin.close()
        fe.seek(0)
        return "timeout" if late.is_set() else code, out, fe.read().decode(errors="replace")


def suspack_probe(wine, run_env, drive_c):
    """SuspendThread returns only once the target stopped, and never hangs (tests/engine/suspack.c).
    Each PE side runs three times:
    - on (VMMATE_NT_SUSPEND_WAIT=1): must print "suspack ok", every "stop" case's maximum SuspendThread time must stay
      under half the budget (VMMATE_NT_SUSPEND_WAIT_MS, default 100 ms), and stderr must not hold settle's "returning
      anyway" line (a wait that ran out or failed: a pass by timeout would not show the property);
      the killed and exit cases' maxima must stay under half the budget too (a target's death ends the wait);
    - off (unset, Wine's early return): printed for the A/B only. On an emulated side whose off arm also shows 0 moved
      the on arm's pass shows nothing: NOT DISCRIMINATING, which fails. The native side never discriminates (its handler
      runs at once), printed as INFO;
    - timeout (VMMATE_NT_SUSPEND_WAIT_MS=1, "suspack timeout"): the budget runs out; every call must still succeed and no
      handle may leak; settle's timeout line ("target still running after") must show on every side. The "frozen" case
      reaches that path at any speed: suspack_timeout_run stops the target's process while it is suspended;
      no failed wait ("no wait for the target to stop") in any arm;
    - sigsync with WINEMSYNC=0 and =1 ("suspack sigsync", wait on): the wait handle can neither be
      signalled nor bring the server down; NOT DISCRIMINATING (the handle never live when tried) fails on every side
      (the native side's handle is live as often as the emulated sides': 4436 refusals in 076dd6bf1b's msync 0 arm)."""
    failures = 0
    budget = int(run_env.get("VMMATE_NT_SUSPEND_WAIT_MS") or 100)
    if not 1 <= budget <= 5000:
        budget = 100
    server = os.path.join(os.path.dirname(wine), "wineserver")
    pfx = {"WINEPREFIX": run_env["WINEPREFIX"]}
    quiet = {"stdin": subprocess.DEVNULL, "stdout": subprocess.DEVNULL, "stderr": subprocess.DEVNULL}

    def server_stop():
        """None, or why the old server is still there (the server reads WINEMSYNC once, at its start)."""
        try:
            subprocess.run([server, "-k"], env=pfx, timeout=60, **quiet)
            subprocess.run([server, "-w"], env=pfx, timeout=60, **quiet)
        except subprocess.TimeoutExpired:
            return "the old wineserver did not exit within 60 s of wineserver -k"
        return None

    def server_with(srv_env):
        """Start the prefix's server with srv_env (bounded persistence) and read WINEMSYNC back from the process that
        holds the prefix's lock: (its value, "unset", or None; why not)."""
        why = server_stop()
        if why:
            return None, why
        r = subprocess.run([server, "-p120"], env=srv_env, timeout=60, **quiet)
        if r.returncode:
            return None, f"wineserver -p exited {r.returncode}"
        st = os.stat(run_env["WINEPREFIX"])
        lock = f"/tmp/.wine-{os.getuid()}/server-{st.st_dev:x}-{st.st_ino:x}/lock"
        for _ in range(20):
            pids = subprocess.run(["lsof", "-t", lock], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                  timeout=30).stdout.decode().split()
            for pid in pids:
                ps = subprocess.run(["ps", "-E", "-ww", "-o", "command=", "-p", pid], stdout=subprocess.PIPE,
                                    stderr=subprocess.DEVNULL, timeout=30).stdout.decode()
                if "wineserver" in ps:
                    m = re.search(r"(?:^|\s)WINEMSYNC=(\S*)", ps)
                    return (m.group(1) if m else "unset"), None
            time.sleep(0.2)
        return None, f"no wineserver holds {lock}"

    for exe in variants("suspack"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("suspack", exe)
            continue
        emulated = ARCH == "arm64" and exe != "suspack"
        for arm in ("on", "off", "timeout", "sigsync msync 0", "sigsync msync 1"):
            env = dict(run_env)
            env.pop("VMMATE_NT_SUSPEND_WAIT", None)
            env.pop("VMMATE_NT_SUSPEND_WAIT_MS", None)
            if arm != "off":
                env["VMMATE_NT_SUSPEND_WAIT"] = "1"
                env["VMMATE_NT_SUSPEND_WAIT_MS"] = "1" if arm == "timeout" else str(budget)
            srv_mode = srv_why = None
            if arm.startswith("sigsync"):
                # the client and a server of its own both with the arm's WINEMSYNC (the server reads it at its start
                # and lingers between runs: started here, its mode read back from the process)
                env["WINEMSYNC"] = arm[-1]
                srv_mode, srv_why = server_with(env)
            argv = [wine, f"C:\\{exe}.exe"] + ([arm.split()[0]] if arm in ("timeout", "sigsync msync 0",
                                                                         "sigsync msync 1") else [])
            if arm == "timeout":
                got, out, err = suspack_timeout_run(argv, env, drive_c)
            else:
                try:
                    r = subprocess.run(argv, env=env, cwd=drive_c, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                       timeout=300)
                    got, out = r.returncode, r.stdout.decode(errors="replace").strip().splitlines()
                    err = r.stderr.decode(errors="replace")
                except subprocess.TimeoutExpired:
                    got, out, err = "timeout", [], ""
            ok = got == 0 and bool(out) and out[-1].strip() == "suspack ok"
            # the program's own failure lines, and the sigsync case's (every arm prints them: the summary of a
            # failed run must name the check)
            told = [o.strip() for o in out if o.strip().startswith(("FAIL", "sigsync"))]
            if got != 0 and not any(o.startswith("FAIL") for o in told):
                told.append(f"no FAIL line from the program (exit {got}; last line {out[-1].strip() if out else 'none'!r})")
            stops = [o.strip() for o in out if " stop: " in o]
            maxes = [float(m.group(1)) for o in stops for m in [re.search(r"max ([0-9.]+) ms", o)] if m]
            moved = [int(m.group(1)) for o in stops for m in [re.search(r"(\d+) of \d+ moved", o)] if m]
            # settle's two stderr lines (fault/settle.rs): a wait that ran out, and one that could not be made
            timed_out = err.count("target still running after")
            failed_waits = err.count("no wait for the target to stop")
            deaths = {m.group(1): float(m.group(2)) for o in out
                      for m in [re.match(r"(killed|exit): 50 targets died around SuspendThread; SuspendThread max "
                                         r"([0-9.]+) ms", o.strip())] if m}
            why = []
            if failed_waits:
                why.append(f"stderr has {failed_waits} failed-wait line(s)")
            if arm == "on":
                if maxes and max(maxes) > budget / 2:
                    why.append(f"max SuspendThread {max(maxes):.3f} ms > {budget / 2:g} ms (half the budget)")
                for k in ("killed", "exit"):
                    if k not in deaths:
                        why.append(f"no {k} line")
                    elif deaths[k] > budget / 2:
                        why.append(f"{k} max {deaths[k]:.3f} ms > {budget / 2:g} ms (a death did not end the wait)")
                if timed_out:
                    why.append(f"stderr has {timed_out} timeout line(s)")
                if not stops:
                    why.append("no stop lines")
                ok = ok and not why
                failures += not ok
                print(f"{'PASS' if ok else 'FAIL'}  suspack {exe}.exe (wait on): exit {got}; {'; '.join(stops)}; "
                      + "; ".join(f"{k} max {v:.3f} ms" for k, v in sorted(deaths.items()))
                      + (f"; {'; '.join(why)}" if why else "") + "".join(f"; {o}" for o in told))
            elif arm == "off":
                print(f"INFO  suspack {exe}.exe (wait off): exit {got}; {'; '.join(stops)}" + "".join(f"; {o}" for o in told))
                if emulated and moved and not any(moved):
                    failures += 1
                    print(f"NOT DISCRIMINATING  suspack {exe}.exe: the off arm moved 0 too, so the on arm's pass shows "
                          "nothing (a failure)")
                elif not emulated:
                    print(f"INFO  suspack {exe}.exe: native side, not discriminating by design")
            elif arm == "timeout":
                if not any(o.startswith("frozen ok") for o in out):
                    why.append("the frozen case did not pass")
                if not timed_out:
                    why.append("timeout path not reached (no wait ran past 1 ms)")
                ok = ok and not why
                failures += not ok
                reached = "reached" if timed_out else "not reached (no wait ran past 1 ms)"
                print(f"{'PASS' if ok else 'FAIL'}  suspack {exe}.exe (budget 1 ms): exit {got}; timeout path {reached}; "
                      + "; ".join(o.strip() for o in out if " stop: " in o or o.startswith(("leak", "frozen")))
                      + (f"; {'; '.join(why)}" if why else "") + "".join(f"; {o}" for o in told))
            else:
                stopped = server_stop()  # later arms and probes get a server with the run's own environment
                line = next((o.strip() for o in out if o.startswith("sigsync: ")), "no sigsync line")
                line += f"; server WINEMSYNC={srv_mode}" if srv_mode else f"; server mode not read ({srv_why})"
                if srv_mode != arm[-1]:
                    why.append(f"the server does not run with WINEMSYNC={arm[-1]}")
                if stopped:
                    why.append(stopped)
                live = re.search(r"refused (\d+) times while live", line)
                if not live:
                    why.append("no sigsync line")
                elif int(live.group(1)) == 0:
                    why.append("NOT DISCRIMINATING (the handle was never live when tried)")
                ok = ok and not why
                failures += not ok
                print(f"{'PASS' if ok else 'FAIL'}  suspack {exe}.exe ({arm}): exit {got}; {line}"
                      + (f"; {'; '.join(why)}" if why else "")
                      + "".join(f"; {o}" for o in told if not o.startswith("sigsync: the wait")))
    return failures


def instsetup_probe(wine, run_env, drive_c):
    """What installers ask the system, on every PE side (tests/engine/instsetup.c):
    VMMATE_HOST_MACHINE=x64 makes x86/x64 code on ARM64 read AMD64 from IsWow64Process2 (Inno
    Setup's exact x64 rule), FOLDERID_UserProgramFilesCommon resolves (Inno's {autocf}), the
    powershell.exe stub answers "is it running?" process queries (electron-builder's NSIS probe) and exits 0
    for other commands, and EnumeratePropertyDescriptions gives an empty list (TreeSize Free)."""
    failures = 0
    for exe in variants("instsetup"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("instsetup", exe)
            continue
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe"], env=run_env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=120)
            got, out = r.returncode, r.stdout.decode(errors="replace").strip().splitlines()
        except subprocess.TimeoutExpired:
            got, out = "timeout", []
        ok = got == 0 and bool(out) and out[-1].strip() == "instsetup ok"
        failures += not ok
        bad = [o.strip() for o in out if o.startswith("FAIL")]
        print(f"{'PASS' if ok else 'FAIL'}  instsetup {exe}.exe: exit {got}{': ' + '; '.join(bad) if bad else ''}")
    return failures


def svcstart_probe(wine, run_env, drive_c):
    """Svcstart.exe / svcstart32.exe (see the module doc)."""
    failures = 0
    for exe in ("svcstart_x64", "svcstart_x86") + (("svcstart",) if ARCH == "arm64" else ()):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("svcstart", exe)
            continue
        out = os.path.join(drive_c, f"svc-{exe}.txt")
        t = time.monotonic()
        try:
            got = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\svc-{exe}.txt"], env=run_env, cwd=drive_c,
                                 stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=120).returncode
        except subprocess.TimeoutExpired:
            got = "timeout"
        text = open(out, errors="replace").read() if os.path.exists(out) else ""
        ok = got == 0 and "PASS in" in text and text.rstrip().endswith("== end")
        failures += not ok
        steps = "; ".join(ln.strip() for ln in text.splitlines() if ln and not ln.startswith("=="))
        print(f"{'PASS' if ok else 'FAIL'}  svcstart {exe}.exe: exit {got} after {time.monotonic() - t:.1f} s: {steps or 'no output'}")
    return failures


_CS = ("RtlEnterCriticalSection", "RtlLeaveCriticalSection", "EnterCriticalSection", "LeaveCriticalSection")
_SRW_EX = ("RtlAcquireSRWLockExclusive", "RtlReleaseSRWLockExclusive", "AcquireSRWLockExclusive",
           "ReleaseSRWLockExclusive")
_HEAP = ("RtlAllocateHeap", "RtlFreeHeap", "HeapAlloc", "HeapFree")
_SETERR = ("SetLastError", "RtlSetLastWin32Error", "RtlRestoreLastWin32Error")
# ndll_bench line -> the exports it calls: a line is gated only when one of them is bound in this
# build (a line of unbound exports runs the same emulated code on both sides: its difference is
# noise, reported but not gated); a line missing here is always gated
NDLL_LINE_EXPORTS = {
    "call_empty_GetLastError": ("GetLastError", "RtlGetLastWin32Error"),
    "iat_GetLastError": ("GetLastError", "RtlGetLastWin32Error"),
    "iat_Enter+LeaveCriticalSection": _CS,
    "RtlEnter+LeaveCriticalSection": _CS,
    "Enter+LeaveCriticalSection_k32": _CS,
    "CriticalSection_recursive2": _CS,
    "TryEnter+Leave": _CS + ("RtlTryEnterCriticalSection", "TryEnterCriticalSection"),
    "contended_cs_4threads": _CS,
    "SRWLockExclusive": _SRW_EX,
    "contended_srw_4threads": _SRW_EX,
    "SRWLockShared": ("RtlAcquireSRWLockShared", "RtlReleaseSRWLockShared", "AcquireSRWLockShared",
                      "ReleaseSRWLockShared"),
    "InterlockedIncrement_k32": ("InterlockedIncrement",),
    "InterlockedCompareExchange_k32": ("InterlockedCompareExchange",),
    "RtlAllocateHeap+Free_32": _HEAP,
    "RtlAllocateHeap+Free_256": _HEAP,
    "RtlAllocateHeap+Free_4096": _HEAP,
    "RtlAllocateHeap+Free_65536": _HEAP,
    "RtlFreeHeap_NULL": ("RtlFreeHeap", "HeapFree"),
    "HeapAlloc+Free_noserialize_32": _HEAP,
    "HeapAlloc+Free_private_32": _HEAP,
    "HeapSize_wine_block": ("RtlSizeHeap", "HeapSize"),
    "msvcrt_malloc+free_64": ("malloc", "free") + _HEAP,
    "msvcrt_malloc+free_256": ("malloc", "free") + _HEAP,
    "msvcrt_memcpy_64": ("memcpy", "memmove"),
    "msvcrt_memcpy_4096": ("memcpy", "memmove"),
    "msvcrt_memcpy_16": ("memcpy", "memmove"),
    "msvcrt_memcpy_7": ("memcpy", "memmove"),
    "msvcrt_memset_256": ("memset",),
    "msvcrt_memset_16": ("memset",),
    "msvcrt_memset_64": ("memset",),
    "msvcrt_strlen_7": ("strlen",),
    "msvcrt_strlen_31": ("strlen",),
    "msvcrt_strlen_300": ("strlen",),
    "msvcrt_strcmp_31": ("strcmp",),
    "msvcrt_strcmp_0": ("strcmp",),
    "msvcrt_strcmp_5": ("strcmp",),
    "msvcrt_strchr_5": ("strchr",),
    "msvcrt_strrchr_5": ("strrchr",),
    "msvcrt_strcpy_5": ("strcpy",),
    "msvcrt_strcat_2+3": ("strcat",),
    "msvcrt_memchr_0": ("memchr",),
    "msvcrt_strcpy_31": ("strcpy",),
    "msvcrt_strchr_31": ("strchr",),
    "msvcrt_strrchr_31": ("strrchr",),
    "msvcrt_strcmp_100": ("strcmp",),
    "msvcrt_strchr_100": ("strchr",),
    "msvcrt_strcpy_100": ("strcpy",),
    "msvcrt_strcmp_1024": ("strcmp",),
    "msvcrt_strchr_1024": ("strchr",),
    "msvcrt_strrchr_1024": ("strrchr",),
    "msvcrt_strcpy_1024": ("strcpy",),
    "msvcrt_strcat_1024": ("strcat",),
    "msvcrt_sprintf_int_str": ("sprintf",),
    "TlsGetValue": ("TlsGetValue",),
    "iat_TlsGetValue": ("TlsGetValue",),
    "TlsGetValue_kernelbase": ("TlsGetValue",),
    "TlsGetValue_expansion": ("TlsGetValue",),
    "TlsSetValue": ("TlsSetValue",),
    "iat_TlsSetValue": ("TlsSetValue",),
    "SetLastError": _SETERR,
    "iat_SetLastError": _SETERR,
    "RtlRestoreLastWin32Error": _SETERR,
    "GetLastError_kernelbase": ("GetLastError",),
    "FlsGetValue": ("FlsGetValue", "RtlFlsGetValue"),
    "iat_FlsGetValue": ("FlsGetValue", "RtlFlsGetValue"),
    "GetCurrentThreadId": ("GetCurrentThreadId",),
    "GetTickCount": ("GetTickCount",),
    "QueryPerformanceCounter": ("QueryPerformanceCounter", "RtlQueryPerformanceCounter"),
    "iat_QueryPerformanceCounter": ("QueryPerformanceCounter", "RtlQueryPerformanceCounter"),
    "InterlockedPush+PopEntrySList": ("RtlInterlockedPushEntrySList", "RtlInterlockedPopEntrySList"),
    "QueryDepthSList": ("RtlQueryDepthSList",),
    "InterlockedFlushSList_empty": ("RtlInterlockedFlushSList",),
    "MultiByteToWideChar_31": ("MultiByteToWideChar", "RtlMultiByteToUnicodeN"),
}


def ndllperf_probe(wine, run_env, drive_c):
    """A native replacement is never slower than emulation. The
    i386 ndll_bench (every bound export at small, medium and large sizes, plus its functional
    checks) runs with bindings off and on, interleaved, 3 runs each (VMMATE_NDLLPERF_RUNS), best
    per line. A line of exports bound in this build (VMMATE_X86_NDLL_LIST, NDLL_LINE_EXPORTS)
    fails when it is slower with bindings beyond noise (15 % + 0.6 ns; multi-thread contention
    lines 35 % + 5 ns; lines under 10 ns 15 % + 1 ns) after up to 3 more interleaved runs
    per side (VMMATE_NDLLPERF_RETRIES; a borderline line is measured again before it
    counts). Lines of unbound exports are reported, not gated. Any failing
    check fails."""
    exe = "ndllbench32"
    if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
        return unbuilt("ndllperf", exe)
    best = {}
    bound = set()
    fails = 0
    # VMMATE_NDLLPERF_AB=1 adds mode "i": bindings on without the direct calls at call sites
    # (VMMATE_X86_NDLL_DIRECT=0, every call enters the export's translation), and mode "c":
    # direct calls that end their block (VMMATE_X86_NDLL_DIRECT_CONT=0), checked the same way; VMMATE_NDLLPERF_DUMP=<file> writes the best ns per mode and line as JSON (baselines:
    # on a Rosetta engine every mode runs Rosetta's own code)
    ab = os.environ.get("VMMATE_NDLLPERF_AB") == "1"
    runs = int(os.environ.get("VMMATE_NDLLPERF_RUNS", "3"))
    order = ("0", "1", "i", "c") if ab else ("0", "1")

    # ndll_bench, then ndll_crt's gate mode (N3/N4: the CRT exports bound by default at sizes
    # 0-4096 and the printf family, lines "<dll>!<export>_<size>"); ndll_crt's other lines are
    # a corpus of every CRT DLL's results and must be identical in every mode
    progs = [(exe, [])]
    if os.path.exists(os.path.join(drive_c, "ndllcrt32.exe")):
        progs.append(("ndllcrt32", ["gate"]))
        # N8's corpus (native-dlls.md 4.9), compared in every mode, in its own process without
        # adaptive unbinding: most of its calls decline by design, which would otherwise unbind
        # the comparison exports after their first window and compare Wine with Wine
        progs.append(("ndllcrt32", ["nls"]))
    corpus = {}

    def run(mode, timed_only=False):
        nonlocal fails
        extra = ({"VMMATE_X86_NDLL": "1", "VMMATE_X86_NDLL_DIRECT": "0"} if mode == "i"
                 else {"VMMATE_X86_NDLL": "1", "VMMATE_X86_NDLL_DIRECT_CONT": "0"} if mode == "c"
                 else {"VMMATE_X86_NDLL": mode})
        if mode != "0":
            extra["VMMATE_X86_NDLL_LIST"] = "1"
        # family switches from the caller (e.g. VMMATE_X86_NDLL_CRT_SHORT=1) reach both sides
        extra = {**{k: v for k, v in os.environ.items() if k.startswith("VMMATE_X86_NDLL_")}, **extra}
        for name, args in progs:
            if timed_only and args == ["nls"]:
                # the corpus has no time lines: retries measure, they do not re-check it
                continue
            penv = {**run_env, **extra, **({"VMMATE_X86_NDLL_ADAPT": "0"} if args == ["nls"] else {})}
            try:
                r = subprocess.run([wine, f"C:\\{name}.exe", *args], env=penv, cwd=drive_c,
                                   capture_output=True, text=True, errors="replace", timeout=900)
            except subprocess.TimeoutExpired:
                print(f"FAIL  ndllperf {name}.exe NDLL={mode}: timeout")
                return False
            for m in re.finditer(r"vmmate-x86: ndll bound \S+!(\S+)", r.stderr):
                bound.add(m.group(1))
            if name == "ndllcrt32":
                lines = [ln for ln in r.stdout.splitlines() if not ln.startswith("time ")]
                c = corpus.setdefault(args[0], {})
                if "0" in c and c["0"] != lines:
                    diff = [(x, y) for x, y in zip(c["0"], lines) if x != y][:3]
                    print(f"FAIL  ndllperf ndllcrt32 {args[0]} corpus NDLL={mode} differs from bindings off "
                          f"({len(c['0'])} vs {len(lines)} lines), first: {diff}")
                    fails += 1
                c.setdefault(mode, lines)
            for ln in r.stdout.splitlines():
                p = ln.split()
                if len(p) == 3 and p[0] == "time":
                    k = (mode, p[1])
                    best[k] = min(best.get(k, 1e30), float(p[2]))
                elif len(p) == 3 and p[0] == "check" and p[2] != "ok":
                    fails += 1
                    print(f"FAIL  ndllperf check {p[1]} (NDLL={mode})")
        return True

    for _ in range(runs):
        for mode in order:
            if not run(mode):
                return 1

    def gated(name):
        ex = NDLL_LINE_EXPORTS.get(name)
        if ex is None and "!" in name:
            # ndll_crt's "<dll>!<export>_<size>" lines
            fn = name.split("!", 1)[1].rsplit("_", 1)[0]
            ex = (("sprintf", "__stdio_common_vsprintf") if fn.startswith("sprintf")
                  else ("_snprintf", "__stdio_common_vsprintf") if fn.startswith("snprintf")
                  else ("swprintf", "_swprintf", "__stdio_common_vswprintf") if fn.startswith("swprintf")
                  else (fn,))
        return ex is None or any(e in bound for e in ex)

    def slower():
        out = []
        for (mode, name), on in sorted(best.items()):
            if mode == "0" or ("0", name) not in best:
                continue
            off = best[("0", name)]
            # multi-thread contention lines carry scheduling noise: a looser allowance, still a failure;
            # a line under 10 ns gets 1 ns absolute (a few timer ticks and one preemption in a
            # 1 ms round move it by that much on a loaded host: 2026-10-18, strncmp_0 5.0 vs 3.7)
            slack = ((1.35, 5.0) if name.startswith("contended")
                     else (1.15, 1.0) if off < 10.0 else (1.15, 0.6))
            if on > off * slack[0] + slack[1]:
                out.append((mode, name, on, off))
        return out

    worse = slower()
    # borderline: more interleaved runs per side (each line keeps its best) until no gated line is
    # slower or the retries are spent (VMMATE_NDLLPERF_RETRIES, default 3): host load from other
    # lanes inflates single rounds of either side, a real regression stays slower in every one
    retries = int(os.environ.get("VMMATE_NDLLPERF_RETRIES", "3"))
    tried = 0
    while tried < retries and any(gated(n) for _, n, _, _ in worse):
        tried += 1
        for mode in order:
            if not run(mode, timed_only=True):
                return 1
        worse = slower()
    if tried:
        print(f"      ndllperf: {tried} extra interleaved run(s) for borderline lines")
    failing = []
    for mode, name, on, off in worse:
        how = {"1": "with bindings", "i": "with bindings, no direct calls,"}.get(
            mode, "with bindings, direct calls ending their block,")
        note = "" if gated(name) else " (exports not bound in this build: not gated)"
        print(f"      ndllperf {name}: {on:.1f} ns {how} vs {off:.1f} without{note}")
        if gated(name):
            failing.append(name)
    if os.environ.get("VMMATE_NDLLPERF_DUMP"):
        with open(os.environ["VMMATE_NDLLPERF_DUMP"], "w") as fh:
            json.dump({f"{m} {n}": v for (m, n), v in sorted(best.items())}, fh, indent=1)
    if ab:
        for name in sorted({n for (_, n) in best}):
            print(f"      {name}: off {best.get(('0', name), 0):.1f} / through the entry "
                  f"{best.get(('i', name), 0):.1f} / direct, block ends "
                  f"{best.get(('c', name), 0):.1f} / direct {best.get(('1', name), 0):.1f} ns")
    gains = sorted(((best[("0", n)] / v, n) for (m, n), v in best.items() if m == "1" and ("0", n) in best and v > 0),
                   reverse=True)[:5]
    ok = not failing and not fails
    print(f"{'PASS' if ok else 'FAIL'}  ndllperf {exe}.exe: {len(failing)} slower lines, {fails} failing checks "
          f"({len(bound)} bound exports); best gains {', '.join(f'{n} {g:.1f}x' for g, n in gains)}")
    return 0 if ok else 1


def debuggee_probe(wine, run_env, drive_c, name="debuggee", ok_text="debuggee ok"):
    """<name>_x64.exe / <name>_x86.exe print `ok_text` (see the module doc)."""
    failures = 0
    for exe in (f"{name}_x64", f"{name}_x86"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt(name, exe)
            continue
        t = time.monotonic()
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe"], env=run_env, cwd=drive_c, capture_output=True,
                               text=True, errors="replace", timeout=120)
            got, text, err = r.returncode, r.stdout, r.stderr
        except subprocess.TimeoutExpired:
            got, text, err = "timeout", "", ""
        ok = got == 0 and ok_text in text
        failures += not ok
        last = [ln.strip() for ln in text.splitlines() if ln.strip()][-2:]
        if not ok:
            last += ["stderr: " + ln.strip() for ln in err.splitlines() if ln.strip()][-3:]
        print(f"{'PASS' if ok else 'FAIL'}  {name} {exe}.exe: exit {got} after {time.monotonic() - t:.1f} s: {'; '.join(last) or 'no output'}")
    return failures


LSUSHOLDS_STRIP_ENV = (
    "VMMATE_NT",
    "VMMATE_NT_EXC",
    "VMMATE_NT_OBJ",
    "VMMATE_NT_ON",
    "VMMATE_NT_OFF",
    "VMMATE_NT_ONLY",
    "VMMATE_NT_FALLBACK",
)

LSUSHOLDS_SERVER_STRIP_ENV = (
    "VMMATE_STDERR_FD",
    "VMMATE_X86_REPORT_EVERY",
    "VMMATE_KEEP_STDERR",
)

LSUSHOLDS_ROUTES_BEGIN = "lsus routes child-window begin"
LSUSHOLDS_ROUTES_END = "lsus routes child-window end"


def lsusholds_plan(run_env, require_both=False):
    """Sanitized mode matrix for lsusholds_probe: strips inherited VMMATE_NT* controls that affect
    suspfast routing or the handle mirror without mutating run_env or unrelated switches, enables
    VMMATE_X86_STATS=1, strips stderr-redirect and periodic-report env vars for server modes only,
    runs server-backed default (--server 300 rounds + default-only --routes) and ON+OFF kill control
    (--server) on every sweep, and adds explicit ON-only diagnostic (no-argument smoke) only when
    require_both is True (--only lsusholds)."""
    base = {k: v for k, v in run_env.items() if k not in LSUSHOLDS_STRIP_ENV}
    base["VMMATE_X86_STATS"] = "1"
    server_base = {k: v for k, v in base.items() if k not in LSUSHOLDS_SERVER_STRIP_ENV}
    modes = [
        ("default", ["--server"], dict(server_base), "server", "smoke"),
        ("default-routes", ["--routes"], dict(server_base), "server", "routes"),
        ("control", ["--server"], {**server_base, "VMMATE_NT_ON": "suspfast", "VMMATE_NT_OFF": "suspfast"}, "server", "smoke"),
    ]
    if require_both:
        modes.append(("optin", [], {**base, "VMMATE_NT_ON": "suspfast"}, "local", "smoke"))
    return tuple(modes)


_LSUSHOLDS_ULONG_MAX = 0xFFFFFFFF
_LSUSHOLDS_LSUS_TAG_RE = re.compile(r"vmmate-x86:\s*lsus")
_LSUSHOLDS_LSUS_RE = re.compile(
    r"^vmmate-x86: lsus: held (\d+) parks (\d+) withdrawn native \d+ timeout \d+ "
    r"contexts (\d+) retired \d+ ack avg \d+\.\d+ us max \d+\.\d+ us$"
)
_LSUSHOLDS_CFG_TAG_RE = re.compile(r"vmmate-x86:\s*process config")
_LSUSHOLDS_CFG_RE = re.compile(
    r"^vmmate-x86: process config: pid ([1-9]\d*)(?: (i386))? tso ([A-Za-z]+)(?: .*)?$"
)
_LSUSHOLDS_THREAD_STATS_RE = re.compile(
    r"^vmmate-x86: thread teb 0x[0-9a-fA-F]+: runs \d+ native-exits \d+(?: .*)?$"
)
_LSUSHOLDS_TIER2_STATS_RE = re.compile(
    r"^vmmate-x86: process: tier 2 regions \d+ deopts \d+ profile faults \d+$"
)
_LSUSHOLDS_BRACKET_TAG_RE = re.compile(r"lsus routes child-window")
_LSUSHOLDS_FREEZE_TAG_RE = re.compile(r"lsus freeze")
_LSUSHOLDS_FREEZE_RE = re.compile(
    r"^lsus freeze phase=(smoke|high|xproc) "
    r"held_before=(\d+) held_after=(\d+) elapsed_ms=(\d+) "
    r"resume_before=(\d+) resume_after=(\d+)$"
)
_LSUSHOLDS_ROUTES_RE = re.compile(r"^lsus routes ok low_idx=(\d+) high_idx=(\d+) xproc_tid=(\d+)$")


def _lsusholds_stats_pair_err(window_lines, stage):
    t_idx = next((i for i, ln in enumerate(window_lines) if _LSUSHOLDS_THREAD_STATS_RE.match(ln)), None)
    p_idxs = [i for i, ln in enumerate(window_lines) if _LSUSHOLDS_TIER2_STATS_RE.match(ln)]
    if t_idx is not None and any(j > t_idx for j in p_idxs):
        return None
    if t_idx is None and not p_idxs:
        return f"{stage}: missing thread and tier2 stats"
    if t_idx is None:
        return f"{stage}: missing thread stats before tier2 stats"
    if not p_idxs:
        return f"{stage}: missing tier2 stats after thread stats"
    return f"{stage}: misordered stats (tier2 before thread)"


def _lsusholds_server_stderr(err_lines, expected_arch, is_routes):
    """Validate server-mode stderr: anchored exact-arch process config(s), child-window brackets
    (routes only), distinct host PIDs, and ordered xtajit stats pairs in the required slices."""
    brackets = [(i, ln) for i, ln in enumerate(err_lines) if _LSUSHOLDS_BRACKET_TAG_RE.search(ln)]
    want_brackets = [LSUSHOLDS_ROUTES_BEGIN, LSUSHOLDS_ROUTES_END] if is_routes else []
    if [ln for _, ln in brackets] != want_brackets:
        if not is_routes:
            return ["server: unexpected routes child-window bracket in smoke mode"], []
        return [f"routes: invalid/misordered child-window brackets ({len(brackets)} seen)"], []

    cfgs = []
    for i, ln in enumerate(err_lines):
        if not _LSUSHOLDS_CFG_TAG_RE.search(ln):
            continue
        m = _LSUSHOLDS_CFG_RE.match(ln)
        if not m:
            return ["malformed process config"], []
        arch = "i386" if m.group(2) else "x64"
        if arch != expected_arch:
            return [f"wrong guest arch {arch} (want {expected_arch})"], []
        cfgs.append((i, int(m.group(1))))

    pids = [pid for _, pid in cfgs]
    want_cfgs = 2 if is_routes else 1
    if len(cfgs) != want_cfgs:
        stage = "routes" if is_routes else "server"
        return [f"{stage}: want {want_cfgs} {expected_arch} process config(s), got {len(cfgs)}"], pids

    if is_routes:
        (p_idx, p_pid), (c_idx, c_pid) = cfgs
        b_idx, e_idx = brackets[0][0], brackets[1][0]
        if p_pid == c_pid:
            return [f"routes: parent and child share host pid {p_pid}"], pids
        if not (p_idx < b_idx < c_idx < e_idx):
            return [f"routes: misordered configs/window ({p_idx}, {b_idx}, {c_idx}, {e_idx})"], pids
        slices = [("child", err_lines[c_idx + 1:e_idx]), ("parent-post", err_lines[e_idx + 1:])]
    else:
        slices = [("server", err_lines[cfgs[0][0] + 1:])]

    errs = [err for stage, sl in slices if (err := _lsusholds_stats_pair_err(sl, stage))]
    return errs, pids


def _lsusholds_freeze_proof(lines, is_routes):
    """Validate server-mode stdout `lsus freeze` records (exact phase order, ULONG bounds, frozen
    window >= 25 ms, and post-release movement)."""
    want_phases = ["high", "xproc"] if is_routes else ["smoke"]
    errs, seen, matched = [], [], []
    for ln in lines:
        if not _LSUSHOLDS_FREEZE_TAG_RE.search(ln):
            continue
        fm = _LSUSHOLDS_FREEZE_RE.match(ln)
        if not fm:
            errs.append("malformed freeze proof line")
            continue
        phase = fm.group(1)
        raw = [fm.group(k) for k in range(2, 7)]
        seen.append(phase)
        matched.append(ln)
        if any(len(v) > 10 or int(v) > _LSUSHOLDS_ULONG_MAX for v in raw):
            errs.append(f"freeze {phase}: out-of-range ULONG field")
            continue
        held_before, held_after, elapsed_ms, res_before, res_after = (int(v) for v in raw)
        if held_before != held_after:
            errs.append(f"freeze {phase}: moved during hold ({held_before}->{held_after})")
        if elapsed_ms < 25:
            errs.append(f"freeze {phase}: short hold window ({elapsed_ms}ms < 25ms)")
        if res_after == res_before:
            errs.append(f"freeze {phase}: no post-release movement ({res_before})")
    if seen != want_phases:
        errs.append(f"freeze phases {seen} != {want_phases}")
    return errs, matched


def lsusholds_probe(wine, run_env, drive_c, require_both=False):
    """Suspend/resume holds probe (tests/engine/lsus_holds.c): runs lsusholds_x64.exe and
    lsusholds_x86.exe on native arm64 engines with isolated VMMATE_NT* controls and
    VMMATE_X86_STATS=1. Server-backed modes (clean default --server smoke, default-only --routes,
    ON+OFF --server kill control) verify exact-arch host config, ordered xtajit stats pairs,
    parent/child window & distinct host PIDs on --routes, zero `vmmate-x86: lsus` lines, and
    stdout freeze proofs. Explicit ON-only diagnostic runs only for --only lsusholds
    (require_both=True) with unchanged no-arg smoke and lsus criteria."""
    if ARCH != "arm64":
        if require_both:
            print(f"FAIL  lsusholds: native arm64 engine required (arch {ARCH})")
            return 1
        print(f"SKIP  lsusholds: native arm64 engine only (arch {ARCH})")
        return 0
    want_smoke = "lsus holds ok rounds=300 threads=64"
    modes = lsusholds_plan(run_env, require_both=require_both)
    failures = 0
    for exe in ("lsusholds_x64", "lsusholds_x86"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("lsusholds", exe)
            continue
        expected_arch = "x64" if exe.endswith("_x64") else "i386"
        for mode, args, env, kind, check_kind in modes:
            t = time.monotonic()
            try:
                r = subprocess.run([wine, f"C:\\{exe}.exe", *args], env=env, cwd=drive_c,
                                   stdin=subprocess.DEVNULL if kind == "server" else None,
                                   capture_output=True, text=True, errors="replace", timeout=120)
                got, text, err = r.returncode, r.stdout, r.stderr
            except subprocess.TimeoutExpired:
                got, text, err = "timeout", "", ""
            lines = [ln.strip() for ln in text.splitlines() if ln.strip()]
            err_lines = [ln.strip() for ln in err.splitlines()]
            raw_lsus = [ln for ln in err_lines if _LSUSHOLDS_LSUS_TAG_RE.search(ln)]
            rows, bad_lsus = [], []
            for ln in raw_lsus:
                m = _LSUSHOLDS_LSUS_RE.match(ln)
                if m:
                    rows.append((int(m.group(1)), int(m.group(2)), int(m.group(3))))
                else:
                    bad_lsus.append(ln)
            is_routes = check_kind == "routes"
            if is_routes:
                rm = next((m for ln in lines if (m := _LSUSHOLDS_ROUTES_RE.match(ln))), None)
                marker_ok = (rm is not None and int(rm.group(1)) < 16384
                             and int(rm.group(2)) >= 16384 and int(rm.group(3)) > 0)
            else:
                marker_ok = want_smoke in lines

            if kind == "local":
                has_cfg = "vmmate-x86: process config:" in err
                stats_ok = has_cfg and not bad_lsus and any(h > 0 and p > 0 and c > 0 for h, p, c in rows)
                proof_errs = ([] if stats_ok else [
                    "missing 'vmmate-x86: process config:'" if not has_cfg
                    else f"malformed lsus stats ({len(bad_lsus)})" if bad_lsus
                    else "want >=1 lsus row with held>0, parks>0, contexts>0 on the same row"
                ])
                freeze_errs, freeze_lines = [], []
                held, parks, contexts = max(
                    rows, key=lambda r: (r[0] > 0 and r[1] > 0 and r[2] > 0, r), default=(0, 0, 0)
                )
                summary = f"cfg={int(has_cfg)} lsus_rows={len(raw_lsus)} held={held} parks={parks} contexts={contexts}"
            else:
                srv_errs, pids = _lsusholds_server_stderr(err_lines, expected_arch, is_routes)
                lsus_errs = (
                    [f"malformed lsus stats ({len(bad_lsus)})"] if bad_lsus
                    else [f"unexpected active lsus stats on {mode}"] if raw_lsus
                    else []
                )
                proof_errs = lsus_errs + srv_errs
                freeze_errs, freeze_lines = _lsusholds_freeze_proof(lines, is_routes)
                summary = (
                    f"pids={','.join(map(str, pids)) or 'none'} "
                    f"stats={'ok' if not srv_errs else 'fail'} lsus_rows={len(raw_lsus)}"
                )

            ok = got == 0 and marker_ok and not proof_errs and not freeze_errs
            failures += not ok
            detail = [summary]
            if not marker_ok:
                detail.append("missing/invalid routes proof" if is_routes else f"missing {want_smoke!r}")
            detail.extend(freeze_errs)
            detail.extend(proof_errs)
            detail.extend(freeze_lines)
            detail.extend(ln for ln in lines[-2:] if ln not in freeze_lines)
            if not ok:
                detail += ["stderr: " + ln for ln in err_lines if ln][-3:]
            print(f"{'PASS' if ok else 'FAIL'}  lsusholds {exe}.exe ({mode}): exit {got} after "
                  f"{time.monotonic() - t:.1f} s: {'; '.join(detail)}")
    return failures


# faithful.exe ids that differ from Windows today, each with the milestone that closes it
# (docs/designs/x86-faithful.md has the full expected-results table)
FAITHFUL_KNOWN = {
    "cpuid.brand_string": "x86-avx (CPUID/KUSER/XState/TSC rate lane)",
    "pf.kuser_agree": "x86-avx (CPUID/KUSER/XState/TSC rate lane)",
    "xstate.os_vs_xcr0": "x86-avx (CPUID/KUSER/XState/TSC rate lane)",
    "xstate.kuser_vs_xcr0": "x86-avx (CPUID/KUSER/XState/TSC rate lane)",
    "xstate.pf_avx_vs_os": "x86-avx (CPUID/KUSER/XState/TSC rate lane)",
    "tsc.rate": "x86-avx (CPUID/KUSER/XState/TSC rate lane)",
    "tsc.cpuid_delta": "x86-avx (CPUID/KUSER/XState/TSC rate lane)",
    "x64:dr.readback": "x64 DR needs an ARM64EC ntdll NtSet/GetContextThread patch (debug registers dropped, x86-faults hand-back)",
    "x64:dr.exec_bp": "x64 DR needs an ARM64EC ntdll NtSet/GetContextThread patch (debug registers dropped, x86-faults hand-back)",
    "x64:dr.write_bp": "x64 DR needs an ARM64EC ntdll NtSet/GetContextThread patch (debug registers dropped, x86-faults hand-back)",
}


def faithful_probe(wine, run_env, drive_c):
    """x86-avx.md §9 (M5): the faithfulness kit, tests/probes/faithful/faithful.c. Every line is PASS, INFO or
    FAIL; a FAIL whose id is in FAITHFUL_KNOWN is reported as KNOWN and not counted. Exit 2 or a timeout is a
    deadlock (the D4 code-page-read pattern) and always counts. VMMATE_FAITHFUL_SECS: stress seconds (3)."""
    failures = 0
    secs = os.environ.get("VMMATE_FAITHFUL_SECS", "3")
    # a crash goes to winedbg: never a "Program Error" dialog; the backtrace stays in stderr
    subprocess.run([wine, "reg", "add", "HKCU\\Software\\Wine\\WineDbg", "/v", "ShowCrashDialog", "/t", "REG_DWORD",
                    "/d", "0", "/f"], env=run_env, cwd=drive_c, capture_output=True, timeout=120)
    for exe in ("faithful_x64", "faithful_x86"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("faithful", exe)
            continue
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe", secs], env=run_env, cwd=drive_c, capture_output=True,
                               text=True, errors="replace", timeout=180)
            got, out = r.returncode, r.stdout.replace("\r", "").splitlines()
        except subprocess.TimeoutExpired as e:
            so = e.stdout or b""
            got, out = "timeout", (so.decode(errors="replace") if isinstance(so, bytes) else so).replace("\r", "").splitlines()
        side = exe.split("_")[1]
        counts = {"PASS": 0, "FAIL": 0, "KNOWN": 0, "INFO": 0}
        for ln in out:
            tag, _, rest = ln.partition(" ")
            if tag not in ("PASS", "FAIL", "INFO"):
                if ln.startswith("  worker"):
                    print(f"      {ln.strip()}")
                continue
            ident = rest.split(" ", 1)[0]
            known = FAITHFUL_KNOWN.get(f"{side}:{ident}") or FAITHFUL_KNOWN.get(ident)
            if tag == "FAIL" and known:
                tag = "KNOWN"
            counts[tag] += 1
            if tag != "PASS" or ident.startswith("stress.") or ident == "code.read_text":
                print(f"{tag:5} faithful {side} {rest}" + (f"  [{known}]" if tag == "KNOWN" else ""))
        done = any(ln.startswith("faithful: ") for ln in out)
        if not done:  # crashed or hung: the last lines show where
            for ln in out[-3:]:
                print(f"      last: {ln.strip()}")
        ok = got in (0, 1) and done and not counts["FAIL"]
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  faithful {exe}.exe: exit {got}, {counts['PASS']} pass, {counts['FAIL']} fail, "
              f"{counts['KNOWN']} known, {counts['INFO']} info" + ("" if done else ", no summary line (crash/deadlock)"))
    return failures


# fundprobe FVCHK keys that FAIL on vmmate today, each with the lane that owns the fix
FUNDV_KNOWN = {
    "x64:sys.max_app_addr": "1020: top of the x64 user space 32 MB low (row 11)",
    "fault.movaps_misaligned": "993: misaligned MOVAPS raises 0xC0000096, not 0xC0000005 (row 36)",
    "fp.mxcsr_daz_ftz_values": "993: MXCSR DAZ+FTZ together not applied (row 28)",
    "fs.lock_blocks_read": "1011: LockFileEx does not block another handle's ReadFile (row 40)",
}


def fundv_probe(wine, run_env, drive_c):
    """tests/engine/fundprobe.c, one batched run per x86 side. Every FVCHK line is PASS, FAIL or KNOWN (the
    probe's own known mismatches); a FAIL whose key is in FUNDV_KNOWN is reported as KNOWN and not counted. The run
    needs its FV-DONE summary line; a crash or timeout always counts."""
    failures = 0
    subprocess.run([wine, "reg", "add", "HKCU\\Software\\Wine\\WineDbg", "/v", "ShowCrashDialog", "/t", "REG_DWORD",
                    "/d", "0", "/f"], env=run_env, cwd=drive_c, capture_output=True, timeout=120)
    for exe in ("fundprobe_x64", "fundprobe_x86"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += 1
            print(f"FAIL  fundv {exe}.exe: not built (no llvm-mingw; --only fundv ran nothing)")
            continue
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe"], env=run_env, cwd=drive_c, capture_output=True, text=True,
                               errors="replace", timeout=180)
            got, out = r.returncode, r.stdout.replace("\r", "").splitlines()
        except subprocess.TimeoutExpired as e:
            so = e.stdout or ""
            got, out = "timeout", (so.decode(errors="replace") if isinstance(so, bytes) else so).replace("\r", "").splitlines()
        counts = {"PASS": 0, "FAIL": 0, "KNOWN": 0}
        raw_fail, side = 0, exe.split("_")[1]
        for ln in out:
            if not ln.startswith("FVCHK "):
                continue
            _, key, tag, *rest = ln.split(" ", 3) + [""]
            known = FUNDV_KNOWN.get(f"{side}:{key}") or FUNDV_KNOWN.get(key)
            raw_fail += tag == "FAIL"
            if tag == "PASS" and known:
                print(f"INFO  fundv {exe} {key} passes: drop it from FUNDV_KNOWN ({known})")
            if tag == "FAIL" and known:
                tag = "KNOWN"
            if tag in counts:
                counts[tag] += 1
            if tag == "FAIL":
                print(f"FAIL  fundv {exe} {key} {rest[0][:160]}")
        summary = next((m for ln in out if (m := re.match(r"FV-DONE fail=(\d+) ", ln))), None)
        done = summary is not None
        if done and int(summary[1]) != raw_fail:
            counts["FAIL"] += 1
            print(f"FAIL  fundv {exe}: FV-DONE fail={summary[1]} but {raw_fail} FAIL lines parsed (lost or garbled output)")
        if not done:
            for ln in out[-3:]:
                print(f"      last: {ln.strip()}")
        ok = got in (0, 1) and done and not counts["FAIL"]
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  fundv {exe}.exe: exit {got}, {counts['PASS']} pass, {counts['FAIL']} fail, "
              f"{counts['KNOWN']} known" + ("" if done else ", no FV-DONE line (crash/hang)"))
    return failures


def wmstress_probe(wine, run_env, drive_c):
    """Patch 0061: wmstress.exe under verify 1 and 2 plus a "hang" control that verifies a barrier
    deadlock exits 3 and writes "deadlock:" without "== end" (see the module doc)."""
    failures = 0
    secs = os.environ.get("VMMATE_WMSTRESS_SECS", "20")
    stats_re = re.compile(r"userfast-stats pid=\w+ hits=([\d,]+) misses=[\d,]+ verify_bad=(\d+).*? races=(\d+)")
    for exe in variants("wmstress"):
        res = []
        for mode in ("1", "2"):
            log = os.path.join(drive_c, f"ws-{exe}-{mode}.log")
            with open(log, "w") as fh:
                try:
                    got = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\ws-{exe}-{mode}.txt", secs],
                                         env={**run_env, "VMMATE_REGFAST_STATS": "1", "VMMATE_USERFAST_VERIFY": mode},
                                         cwd=drive_c, stdout=subprocess.DEVNULL, stderr=fh, timeout=600 + int(secs)).returncode
                except subprocess.TimeoutExpired:
                    got = "timeout"
            subprocess.run([wine.replace("bin/wine", "bin/wineserver"), "-w"], env={"WINEPREFIX": run_env["WINEPREFIX"]},
                           timeout=120)
            text = open(log, errors="replace").read()
            bad = races = 0
            hits = [0] * 17
            for m in stats_re.finditer(text):
                hits = [a + int(b) for a, b in zip(hits, m.group(1).split(","))]
                bad += int(m.group(2))
                races += int(m.group(3))
            kept_bad = text.count("verify_bad=1")
            kept_races = text.count("after another thread's changes")
            p = os.path.join(drive_c, f"ws-{exe}-{mode}.txt")
            out = open(p, errors="replace").read() if os.path.exists(p) else ""
            res.append((mode, got, bad, races, kept_bad, kept_races, hits, out))
        ok = all(g == 0 and b == 0 and kb == 0 and o.rstrip().endswith("== end") for _, g, b, _, kb, _, _, o in res) \
            and len(res[0][6]) > 15 and res[0][6][15] > 0
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  wmstress {exe}.exe {secs} s: "
              + "; ".join(f"verify {m}: exit {g}, differences {b} (races {r}), kept paints differing {kb} "
                          f"(after other threads' changes {kr}), paints predicted {h[15] if len(h) > 15 else 0}, "
                          f"{o.splitlines()[-2] if o.count(chr(10)) > 1 else (o.strip() or 'no output')}"
                          for m, g, b, r, kb, kr, h, o in res))
        ctrl_out = os.path.join(drive_c, f"ws-{exe}-hang.txt")
        if os.path.exists(ctrl_out):
            os.remove(ctrl_out)
        try:
            cgot = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\ws-{exe}-hang.txt", "1", "hang"],
                                  env=run_env, cwd=drive_c, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                  timeout=60).returncode
        except subprocess.TimeoutExpired:
            cgot = "timeout"
        subprocess.run([wine.replace("bin/wine", "bin/wineserver"), "-w"], env={"WINEPREFIX": run_env["WINEPREFIX"]},
                       timeout=120)
        cout = open(ctrl_out, errors="replace").read() if os.path.exists(ctrl_out) else ""
        cok = cgot == 3 and "deadlock:" in cout and "== end" not in cout
        failures += not cok
        cmsg = next((ln.strip() for ln in cout.splitlines() if "deadlock:" in ln), cout.strip() or "no output")
        print(f"{'PASS' if cok else 'FAIL'}  wmstress {exe}.exe control: a barrier deadlock is reported "
              f"(exit {cgot}, {cmsg})")
    return failures


def evrecycle_probe(wine, run_env, drive_c):
    """Patch 0051 (recycled unnamed events): the same event sequence with recycling (default) and
    without (VMMATE_EVENT_RECYCLE=0) must give identical results, 64-bit and WoW64, and the
    recycling run must have recycled events (the stats line's events= counters)."""
    failures = 0
    ev_re = re.compile(r"userfast-stats pid=\w+ .*? events=(\d+),(\d+),(\d+)")
    for exe in variants("evrecycle"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("evrecycle", exe)
            continue
        outs = {}
        # 0051 recycles Wine's server events: with K3 (patch 0064) unnamed events are vmmate-nt's
        # own, so both 0051 sides run with VMMATE_NT_SYNC=0 and K3's run must give the same lines
        for side, extra in (("recycle", {"VMMATE_REGFAST_STATS": "1", "VMMATE_NT_SYNC": "0"}),
                            ("plain", {"VMMATE_REGFAST_STATS": "1", "VMMATE_EVENT_RECYCLE": "0", "VMMATE_NT_SYNC": "0"}),
                            ("k3", {"VMMATE_REGFAST_STATS": "1"})):
            log = os.path.join(drive_c, f"ev-{exe}-{side}.log")
            with open(log, "w") as fh:
                got = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\ev-{exe}-{side}.txt"], env={**run_env, **extra},
                                     cwd=drive_c, stdout=subprocess.DEVNULL, stderr=fh, timeout=600).returncode
            subprocess.run([wine.replace("bin/wine", "bin/wineserver"), "-w"], env={"WINEPREFIX": run_env["WINEPREFIX"]},
                           timeout=120)
            p = os.path.join(drive_c, f"ev-{exe}-{side}.txt")
            text = open(p, "rb").read() if os.path.exists(p) else b""
            rec = [0, 0, 0]
            for m in ev_re.finditer(open(log, errors="replace").read()):
                rec = [a + int(b) for a, b in zip(rec, m.groups())]
            outs[side] = (got, text, rec)
        (g1, o1, r1), (g2, o2, r2), (g3, o3, _) = outs["recycle"], outs["plain"], outs["k3"]
        if r1 == [0, 0, 0] and r2 == [0, 0, 0] and b"events=" not in open(os.path.join(drive_c, f"ev-{exe}-recycle.log"), "rb").read():
            failures += lacks(f"evrecycle {exe}.exe: engine without patch 0051")
            continue
        same = o1 == o2 == o3
        ok = g1 == g2 == g3 == 0 and same and o1.rstrip().endswith(b"== end") and r1[0] > 0 and r2[0] == 0
        if not same:
            a, b = o1.decode(errors="replace").splitlines(), o2.decode(errors="replace").splitlines()
            print("      first differences:\n" + "\n".join(f"  recycle: {x}\n  plain:   {y}" for x, y in zip(a, b) if x != y)[:2000])
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  evrecycle {exe}.exe: {o1.count(b'\n')} lines {'identical' if same else 'DIFFERENT'} "
              f"recycling/plain/K3, recycled {r1[0]} kept {r1[1]} created {r1[2]} (plain: {r2[0]}), exit {g1}/{g2}/{g3}")
    return failures


NT_SERVED = ("NtQueryPerformanceCounter", "NtQuerySystemTime", "NtYieldExecution")
FILE_INPROC_NAMES = (
    "local_open,local_link,local_create,local_overwrite,"
    "dir_cache,hidden_bit,console_batch,pipe_condrv"
)
FILE_INPROC_COUNTERS = (
    "dir-local",
    "hidden-local",
    "console-nowait",
    "console-mode-local",
    "open-local",
    "create-local",
    "rename-local",
    "link-local",
    "overwrite-local",
    "pipe-condrv-local",
    "conring-write",
)
FILESHARE_INPROC_COUNTERS = (
    "open-local",
    "create-local",
    "rename-local",
    "link-local",
    "overwrite-local",
)


def file_inproc(run_env, **extra):
    """Extra env dict adding `file_inproc` to `run_env`'s VMMATE_NT_ON list."""
    cur = [x.strip() for x in run_env.get("VMMATE_NT_ON", "").split(",") if x.strip()]
    if "file_inproc" not in cur:
        cur.append("file_inproc")
    return {"VMMATE_NT_ON": ",".join(cur), **extra}


def fileio_probe(wine, run_env, drive_c):
    """Patch 0070 (file I/O in the process, K4): fileio.exe's result lines must be identical across
    VMMATE_NT_FILE=0 (wine, reference), the default state (in-process file group off, every
    in-process counter 0), VMMATE_NT_ON=file_inproc (k4: listings in process and hidden bit from
    the cache), without K2 (obj0), verify mode (0 differences), and group on with all eight names
    turned off by name (named: identical to default, counters 0)."""
    failures = 0
    ws = wine.replace("bin/wine", "bin/wineserver")
    st_re = re.compile(r"vmmate-nt: file pid \d+:((?: [\w-]+ \d+)+)")
    for exe in variants("fileio"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("fileio", exe)
            continue
        modes = [
            ("wine", {"VMMATE_NT_FILE": "0"}),
            ("default", {}),
            ("k4", file_inproc(run_env)),
            ("obj0", file_inproc(run_env, VMMATE_NT_OBJ="0")),
            ("verify", file_inproc(run_env, VMMATE_NT_VERIFY="FILE")),
            ("named", file_inproc(run_env, VMMATE_NT_OFF=FILE_INPROC_NAMES)),
        ]
        outs = {}
        for mode, extra in modes:
            log = os.path.join(drive_c, f"f-{exe}-{mode}.log")
            res = os.path.join(drive_c, f"f-{exe}-{mode}.txt")
            with open(log, "w") as fh:
                try:
                    got = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\f-{exe}-{mode}.txt"],
                                         env={**run_env, "VMMATE_NT_OBJ_STATS": "1", **extra}, cwd=drive_c,
                                         stdout=subprocess.DEVNULL, stderr=fh, timeout=600).returncode
                except subprocess.TimeoutExpired:
                    got = "timeout"
            subprocess.run([ws, "-w"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=120)
            text = open(res, "rb").read() if os.path.exists(res) else b""
            stats = {}
            for m in st_re.finditer(open(log, errors="replace").read()):
                it = iter(m.group(1).split())
                for k, v in zip(it, it):
                    stats[k] = stats.get(k, 0) + int(v)
            outs[mode] = (got, text, stats)
        if not outs["k4"][2].get("dir-local") and not outs["k4"][2].get("hidden-local"):
            failures += lacks(f"fileio {exe}.exe: no listing or hidden bit answered in the process: patch 0070 missing, or its family off")
            continue
        ref = outs["wine"][1]
        for mode, (got, text, stats) in outs.items():
            same = text == ref and (mode != "named" or text == outs["default"][1])
            ok = got == 0 and same and text.rstrip().endswith(b"== end")
            detail = ""
            if mode in ("default", "named"):
                nonzero = {k: stats[k] for k in FILE_INPROC_COUNTERS if stats.get(k, 0) > 0}
                ok = ok and not nonzero
                if nonzero:
                    detail += ", unexpected in-process counters: " + ", ".join(f"{k} {v}" for k, v in nonzero.items())
                if mode == "default":
                    detail += "; not checked here, off by default: listings in the process, hidden bit from the cache"
            if mode == "k4":
                ok = ok and stats.get("dir-local", 0) > 0 and stats.get("hidden-local", 0) > 0
                detail = (f", listings in process {stats.get('dir-local', 0)} (server {stats.get('dir-server', 0)}), "
                          f"hidden bit cached {stats.get('hidden-local', 0)} (server {stats.get('hidden-server', 0)})")
            if mode == "verify":
                ok = ok and stats.get("file-vdiff", 1) == 0 and stats.get("file-verified", 0) > 0
                detail = f", {stats.get('file-verified', 0)} checks, {stats.get('file-vdiff', 0)} differences"
            failures += not ok
            nl = text.count(b"\n")
            print(f"{'PASS' if ok else 'FAIL'}  fileio {exe}.exe {mode:7}: exit {got}, "
                  f"{nl} lines {'identical' if same else 'DIFFERENT'}{detail}")
            if not same:
                a, b = ref.decode(errors="replace").splitlines(), text.decode(errors="replace").splitlines()
                print("      first differences:\n" + "\n".join(f"  wine: {x}\n  {mode}: {y}"
                                                             for x, y in zip(a, b) if x != y)[:2000])
        failures += fileio_console(wine, ws, run_env, drive_c, exe, st_re)
    return failures


def run_on_pty(argv, env, cwd, err, timeout):
    """Runs argv with a pty as stdin/stdout (Wine then starts conhost on it); returns (exit code or
    "timeout", everything written to the terminal)."""
    import pty, select as sel
    m, s = pty.openpty()
    p = subprocess.Popen(argv, env=env, cwd=cwd, stdin=s, stdout=s, stderr=err, start_new_session=True)
    os.close(s)
    out, end = bytearray(), time.time() + timeout
    while time.time() < end:
        if not sel.select([m], [], [], 1.0)[0]:
            # conhost keeps the slave open until it has written everything: wait for its EOF,
            # giving up only after 30 quiet seconds once the program itself has exited
            if p.poll() is not None and not sel.select([m], [], [], 30.0)[0]:
                break
            continue
        try:
            chunk = os.read(m, 65536)
        except OSError:  # every slave closed (the program and its conhost are gone)
            break
        if not chunk:
            break
        out += chunk
    os.close(m)
    try:
        got = p.wait(timeout=max(1, end - time.time()))
    except subprocess.TimeoutExpired:
        p.kill()
        got = "timeout"
    return got, bytes(out)


def sections_probe(wine, run_env, drive_c):
    """Patches 0071/0077 (sections in the process, K5): sections.exe's result lines must be identical with the
    SECTION family on, off (VMMATE_NT_SECTION=0: Wine's ranges in the server), with the local answers
    off (VMMATE_NT_OFF=commit_local: the server answers from the bitmap) and in verify mode (0
    differences); the default run must answer commits and queries in the process. Then times a commit
    and a committed-range query, family on and off."""
    failures = 0
    ws = wine.replace("bin/wine", "bin/wineserver")
    st_re = re.compile(r"vmmate-nt: section pid \d+:((?: [\w-]+ \d+)+)")
    for exe in variants("sections"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("sections", exe)
            continue
        modes = [("wine", {"VMMATE_NT_SECTION": "0"}), ("k5", {}), ("nolocal", {"VMMATE_NT_OFF": "commit_local"}),
                 ("verify", {"VMMATE_NT_VERIFY": "SECTION"})]
        outs = {}
        for mode, extra in modes:
            log = os.path.join(drive_c, f"s-{exe}-{mode}.log")
            res = os.path.join(drive_c, f"s-{exe}-{mode}.txt")
            with open(log, "w") as fh:
                try:
                    got = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\s-{exe}-{mode}.txt"],
                                         env={**run_env, "VMMATE_NT_OBJ_STATS": "1", **extra}, cwd=drive_c,
                                         stdout=subprocess.DEVNULL, stderr=fh, timeout=600).returncode
                except subprocess.TimeoutExpired:
                    got = "timeout"
            subprocess.run([ws, "-w"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=120)
            text = open(res, "rb").read() if os.path.exists(res) else b""
            stats = {}
            for m in st_re.finditer(open(log, errors="replace").read()):
                it = iter(m.group(1).split())
                for k, v in zip(it, it):
                    stats[k] = stats.get(k, 0) + int(v)
            outs[mode] = (got, text, stats)
        if not outs["k5"][2].get("views"):
            failures += lacks(f"sections {exe}.exe: engine without patch 0071 (or the family off)")
            continue
        ref = outs["wine"][1]
        for mode, (got, text, stats) in outs.items():
            same = text == ref
            ok = got == 0 and same and text.rstrip().endswith(b"== end")
            detail = ""
            if mode == "k5":
                # K5.4e (patch 0081): image sections created in the process
                ok = (ok and stats.get("commit-local", 0) > 0 and stats.get("query-local", 0) > 0
                      and stats.get("image-local", 0) > 0 and stats.get("kobj-local", 0) > 0
                      and stats.get("data-local", 0) > 0 and stats.get("recv-hit", 0) > 0
                      # K5.7/K5.8: case_xproc's reads and writes through the task port, a large copy unlocked
                      and stats.get("xp-read", 0) > 0 and stats.get("xp-write", 0) > 0
                      and stats.get("xp-unlocked", 0) > 0
                      # K5.9: the full handle's 4 writes into the child's data skip the code check (its
                      # PEB word clean: its ntdll's on aarch64, its emulator's on x64/i386)
                      and stats.get("xp-code-skip", 0) >= 4)
                detail = (f", commits in process {stats.get('commit-local', 0)} (server {stats.get('commit-server', 0)}), "
                          f"queries {stats.get('query-local', 0)} (server {stats.get('query-server', 0)}), "
                          f"{stats.get('views', 0)} views, {stats.get('image-local', 0)} image sections in process, "
                          f"{stats.get('kobj-local', 0)} published sections opened in process, "
                          f"{stats.get('data-local', 0)} data sections in process "
                          f"({stats.get('data-local-writer', 0)} with writers, "
                          f"{stats.get('data-local-withdrawn', 0)} withdrawn), "
                          f"{stats.get('recv-hit', 0)} received sections answered in process, "
                          f"remote reads/writes in process {stats.get('xp-read', 0)}/{stats.get('xp-write', 0)} "
                          f"({stats.get('xp-unlocked', 0)} unlocked), "
                          f"code checks skipped {stats.get('xp-code-skip', 0)} (kept {stats.get('xp-code-check', 0)})")
            if mode in ("wine", "nolocal"):
                ok = ok and not stats.get("commit-local") and not stats.get("query-local")
            if mode == "wine":
                ok = ok and not stats.get("image-local") and not stats.get("kobj-local") and not stats.get("data-local")
            if mode == "verify":
                # K5.4a: every image header read in the process equals the server's answer
                # K5.4e: every image section's whole answer the process would have built equals the server's
                ok = (ok and stats.get("sec-vdiff", 1) == 0 and stats.get("sec-verified", 0) > 0
                      and stats.get("image-diff", 0) == 0 and stats.get("image-reject", 0) == 0
                      and stats.get("image-blob-diff", 0) == 0 and stats.get("image-blob-same", 0) > 0
                      and not stats.get("image-local") and not stats.get("kobj-local")
                      and stats.get("kobj-diff", 0) == 0 and stats.get("kobj-same", 0) > 0
                      and not stats.get("data-local") and stats.get("data-blob-diff", 0) == 0
                      and stats.get("data-blob-same", 0) > 0
                      # K5.8: the control port can start a thread; K5.9: on every side the server refuses the
                      # control port to the read+write and write-only handles (xp-deny-*; before K5.9 the
                      # write's verify read-back took the x64 and i386 sides' once-per-handle check)
                      and stats.get("xp-rights-ok", 0) >= 1 and stats.get("xp-deny-ok", 0) >= 2
                      and stats.get("xp-rights-bad", 1) == 0 and stats.get("xp-deny-bad", 0) == 0
                      # K5.9: the word cleared the code check of the full handle's writes (run anyway)
                      and stats.get("xp-code-skip", 0) >= 4
                      and stats.get("xp-diff", 1) == 0)
                detail = (f", {stats.get('sec-verified', 0)} checks, {stats.get('sec-vdiff', 0)} differences; "
                          f"image headers {stats.get('image-same', 0)} same, {stats.get('image-diff', 0)} different; "
                          f"image answers {stats.get('image-blob-same', 0)} same, {stats.get('image-blob-diff', 0)} different; "
                          f"published opens {stats.get('kobj-same', 0)} same, {stats.get('kobj-diff', 0)} different; "
                          f"data answers {stats.get('data-blob-same', 0)} same, {stats.get('data-blob-diff', 0)} different; "
                          f"remote memory {stats.get('xp-same', 0)} same, {stats.get('xp-diff', 0)} different; "
                          f"port rights {stats.get('xp-rights-ok', 0)} right, {stats.get('xp-rights-bad', 0)} wrong; "
                          f"refusals {stats.get('xp-deny-ok', 0)} right, {stats.get('xp-deny-bad', 0)} wrong; "
                          f"code word clean {stats.get('xp-code-skip', 0)} (code found anyway "
                          f"{stats.get('xp-code-clean-exec', 0)})")
            failures += not ok
            nl = text.count(b"\n")
            print(f"{'PASS' if ok else 'FAIL'}  sections {exe}.exe {mode:7}: exit {got}, "
                  f"{nl} lines {'identical' if same else 'DIFFERENT'}{detail}")
            if not same:
                a, b = ref.decode(errors="replace").splitlines(), text.decode(errors="replace").splitlines()
                print("      first differences:\n" + "\n".join(f"  wine: {x}\n  {mode}: {y}"
                                                             for x, y in zip(a, b) if x != y)[:2000])
        times = {}
        for mode, extra in (("wine", {"VMMATE_NT_SECTION": "0"}), ("k5", {})) * 2:
            r = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\s-{exe}-bench.txt", "4000"], env={**run_env, **extra},
                               cwd=drive_c, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=900)
            subprocess.run([ws, "-w"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=120)
            for m in re.finditer(r"time (\w+) ([\d.]+)", r.stdout.decode(errors="replace")):
                times.setdefault((mode, m.group(1)), []).append(float(m.group(2)))
        for what in sorted({w for _, w in times}):
            w, k = min(times.get(("wine", what), [0])), min(times.get(("k5", what), [0]))
            print(f"      {exe} {what}: {w:.2f} us (Wine) -> {k:.2f} us (K5)")
    return failures


def fileio_console(wine, ws, run_env, drive_c, exe, st_re):
    """K4.2 / K4.5 step 1: `fileio.exe console` writes ~1,100 console lines (WriteConsoleW, WriteFile, printf, a child
    on the same console, a split surrogate pair and UTF-8 character, a cursor query, then exit). What
    conhost wrote to stdout must be identical across VMMATE_NT_FILE=0, default (in-process group off,
    counters 0), VMMATE_NT_ON=file_inproc (four runs: writes completed at once, console-nowait > 0),
    nobatch, nomode and verify, apart from the cursor hide/show pairs conhost puts around its screen
    updates. Where console writes are batched (file_inproc without nobatch), output that differs only by
    one extra carriage return before some newlines is XFAIL; any other difference fails, and so
    does this one in the default state."""
    failures = 0
    outs = {}
    # the file_inproc mode four times: lines written just before the exit must never be lost
    for mode, extra in (
        ("wine", {"VMMATE_NT_FILE": "0"}),
        ("default", {}),
        ("k4", file_inproc(run_env)),
        ("k4-2", file_inproc(run_env)),
        ("k4-3", file_inproc(run_env)),
        ("k4-4", file_inproc(run_env)),
        ("nobatch", file_inproc(run_env, VMMATE_NT_OFF="console_batch")),
        ("nomode", file_inproc(run_env, VMMATE_NT_OFF="console_mode")),
        ("verify", file_inproc(run_env, VMMATE_NT_VERIFY="FILE")),
    ):
        log = os.path.join(drive_c, f"fc-{exe}-{mode}.log")
        with open(log, "w") as fh:  # on a pty, as VMMate's run gives CLI programs (conhost --unix)
            got, text = run_on_pty([wine, f"C:\\{exe}.exe", "console"],
                                   {**run_env, "VMMATE_NT_OBJ_STATS": "1", **extra}, drive_c, fh, 600)
        subprocess.run([ws, "-w"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=120)
        stats = {}
        for m in st_re.finditer(open(log, errors="replace").read()):
            it = iter(m.group(1).split())
            for k, v in zip(it, it):
                stats[k] = stats.get(k, 0) + int(v)
        # conhost's tty renderer hides and shows the cursor around each screen update it makes; how
        # many updates a burst of writes gets depends on timing (it varies between Wine runs too)
        if os.environ.get("VMMATE_PROBE_SAVE"):  # a directory for the raw terminal output
            with open(os.path.join(os.environ["VMMATE_PROBE_SAVE"], f"fc-{exe}-{mode}.out"), "wb") as fo:
                fo.write(text)
        outs[mode] = (got, text.replace(b"\x1b[?25h", b"").replace(b"\x1b[?25l", b""), stats)
    ref = outs["wine"][1]
    for mode, (got, text, stats) in outs.items():
        same = text == ref
        # a joined console write that ends between CR and LF makes conhost send the CR twice
        extra_cr = (not same and (mode.startswith("k4") or mode in ("nomode", "verify"))
                    and text.replace(b"\r\r\r\n", b"\r\r\n") == ref)
        ok = got == 0 and (same or extra_cr) and b"== end" in text
        detail = ""
        if mode == "default":
            nonzero = {k: stats[k] for k in FILE_INPROC_COUNTERS if stats.get(k, 0) > 0}
            ok = ok and not nonzero
            if nonzero:
                detail += ", unexpected in-process counters: " + ", ".join(f"{k} {v}" for k, v in nonzero.items())
            detail += "; not checked here, off by default: writes completed at once, mode answered in the process, console ring"
        if mode.startswith("k4"):
            # K4.5 step 1: the mode answered in the process (when the engine has it)
            ok = ok and stats.get("console-nowait", 0) > 0
            detail = (f", completed at once {stats.get('console-nowait', 0)}"
                      f" (waited {stats.get('console-waited', 0)}), mode in process "
                      f"{stats.get('console-mode-local', 0)} (server {stats.get('console-mode-server', 0)})")
        if mode == "nomode":
            ok = ok and stats.get("console-mode-local", 0) == 0
        if mode == "verify":
            ok = ok and stats.get("file-vdiff", 0) == 0
            detail = f", {stats.get('file-verified', 0)} checks, {stats.get('file-vdiff', 0)} differences"
        failures += not ok
        nl = text.count(b"\n")
        tag = "FAIL" if not ok else "XFAIL" if extra_cr else "PASS"
        if extra_cr:
            detail += f"; only {len(text) - len(ref)} extra carriage return(s) before a newline"
        print(f"{tag}  fileio {exe}.exe console {mode:7}: exit {got}, "
              f"{nl} lines, {len(text)} bytes {'identical' if same else 'DIFFERENT'}{detail}")
        if not same and not extra_cr:
            a, b = ref.decode(errors="replace").splitlines(), text.decode(errors="replace").splitlines()
            diff = [f"  wine: {x!r}\n  {mode}: {y!r}" for x, y in zip(a, b) if x != y][:6]
            print("      first differences (of " + str(len(a)) + " / " + str(len(b)) + " lines):\n" + "\n".join(diff)[:2000])
    return failures


def fileshare_probe(wine, run_env, drive_c):
    """K4.3-wide (files opened, renamed and linked in the process, docs/designs/k4-file-io.md):
    fileshare.exe's result lines (share modes in one and two processes, delete-on-close, rename onto
    open and closed files, renames by handle, hard links, a position shared through inheritance,
    directories) must be identical across the default state (off, reference, all local counters 0),
    named (file_inproc with all eight names off, counters 0), local/nocreate/fallbk/nowrite/verify
    (VMMATE_NT_ON=file_inproc; local opens, renames, creates and overwrites files itself; verify 0
    differences), and VMMATE_NT_FILE=0 (file0, counters 0)."""
    failures = 0
    ws = wine.replace("bin/wine", "bin/wineserver")
    st_re = re.compile(r"vmmate-nt: file pid \d+:((?: [\w-]+ \d+)+)")
    bench = os.environ.get("VMMATE_FILESHARE_BENCH", "500")
    for exe in variants("fileshare"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("fileshare", exe)
            continue
        modes = [
            ("off", {}),
            ("named", file_inproc(run_env, VMMATE_NT_OFF=FILE_INPROC_NAMES)),
            ("local", file_inproc(run_env)),
            ("nocreate", file_inproc(run_env, VMMATE_NT_OFF="local_create")),
            ("fallbk", file_inproc(run_env, VMMATE_NT_OFF="create_keep")),
            ("nowrite", file_inproc(run_env, VMMATE_NT_OFF="local_overwrite")),
            ("file0", {"VMMATE_NT_FILE": "0"}),
            ("verify", file_inproc(run_env, VMMATE_NT_VERIFY="FILE")),
        ]
        # Race hunting: VMMATE_FILESHARE_MODES=off,local runs only those modes ("off" is the
        # reference and always runs first); VMMATE_FILESHARE_REPEAT=N runs each other mode N times;
        # VMMATE_FILESHARE_KEEP=<dir> keeps the result text and log of every run that differs.
        want_modes = os.environ.get("VMMATE_FILESHARE_MODES")
        if want_modes:
            keep_set = set(want_modes.split(",")) | {"off"}
            modes = [m for m in modes if m[0] in keep_set]
        repeat = int(os.environ.get("VMMATE_FILESHARE_REPEAT", "1"))
        keep_dir = os.environ.get("VMMATE_FILESHARE_KEEP")
        if repeat > 1:
            modes = modes[:1] + [(f"{m}#{i}", e) for i in range(repeat) for m, e in modes[1:]]
        outs = {}
        for mode, extra in modes:
            shutil.rmtree(os.path.join(drive_c, "fileshare.d"), ignore_errors=True)
            log = os.path.join(drive_c, f"fs-{exe}-{mode}.log")
            res = os.path.join(drive_c, f"fs-{exe}-{mode}.txt")
            with open(log, "w") as fh:
                try:
                    p = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\fs-{exe}-{mode}.txt", bench],
                                       env={**run_env, "VMMATE_NT_OBJ_STATS": "1", **extra}, cwd=drive_c,
                                       stdout=subprocess.PIPE, stderr=fh, timeout=900)
                    got, times = p.returncode, p.stdout.decode(errors="replace").strip()
                except subprocess.TimeoutExpired:
                    got, times = "timeout", ""
            subprocess.run([ws, "-w"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=120)
            text = open(res, "rb").read() if os.path.exists(res) else b""
            stats = {}
            for m in st_re.finditer(open(log, errors="replace").read()):
                it = iter(m.group(1).split())
                for k, v in zip(it, it):
                    stats[k] = stats.get(k, 0) + int(v)
            outs[mode] = (got, text, stats, times)
            if keep_dir and (mode == "off" or text != outs["off"][1]):
                os.makedirs(keep_dir, exist_ok=True)
                tag = mode.replace("#", "-")
                shutil.copy(res, os.path.join(keep_dir, f"fs-{exe}-{tag}.txt")) if os.path.exists(res) else None
                shutil.copy(log, os.path.join(keep_dir, f"fs-{exe}-{tag}.log"))
        ref = outs["off"][1]
        for run, (got, text, stats, times) in outs.items():
            mode = run.split("#")[0]
            same = text == ref
            ok = got == 0 and same and text.rstrip().endswith(b"== end")
            detail = f", {times}" if times else ""
            if mode == "local":
                ok = ok and stats.get("open-local", 0) > 0 and stats.get("rename-local", 0) > 0 \
                    and stats.get("create-local", 0) > 0 and stats.get("overwrite-local", 0) > 0
                detail += (f", opened {stats.get('open-local', 0)} itself (sharing {stats.get('open-local-sharing', 0)}, "
                           f"fence {stats.get('open-local-fence', 0)}, unlinked {stats.get('open-local-unlink', 0)}), "
                           f"renamed {stats.get('rename-local', 0)}, linked {stats.get('link-local', 0)}, "
                           f"created {stats.get('create-local', 0)} (fell back {stats.get('create-local-fallback', 0)}, "
                           f"existed {stats.get('create-local-exists', 0)}, refused {stats.get('create-local-refused', 0)}), "
                           f"overwrote {stats.get('overwrite-local', 0)} (held {stats.get('overwrite-local-held', 0)})")
            if mode == "verify":
                ok = ok and stats.get("file-vdiff", 1) == 0 and stats.get("file-verified", 0) > 0
                detail += (f", {stats.get('file-verified', 0)} checks, {stats.get('file-vdiff', 0)} differences, "
                           f"{stats.get('file-vraced', 0)} refused for an open made after the prediction (stress)")
            if mode in ("off", "named", "file0"):
                nonzero = {k: stats[k] for k in FILESHARE_INPROC_COUNTERS if stats.get(k, 0) > 0}
                ok = ok and not nonzero
                if nonzero:
                    detail += ", unexpected in-process counters: " + ", ".join(f"{k} {v}" for k, v in nonzero.items())
            if mode == "off":
                detail += "; not checked here, off by default: files opened, created, renamed, linked and overwritten in the process"
            if mode == "fallbk":
                # every name made in the process is finished by the request path (H2)
                ok = ok and stats.get("create-local", 0) == 0 and stats.get("create-local-fallback", 0) > 0
                detail += f", fell back {stats.get('create-local-fallback', 0)}"
            failures += not ok
            nl = text.count(b"\n")
            print(f"{'PASS' if ok else 'FAIL'}  fileshare {exe}.exe {run:6}: exit {got}, "
                  f"{nl} lines {'identical' if same else 'DIFFERENT'}{detail}")
            if not same:
                a, b = ref.decode(errors="replace").splitlines(), text.decode(errors="replace").splitlines()
                print("      first differences:\n" + "\n".join(f"  off: {x}\n  {run}: {y}"
                                                             for x, y in zip(a, b) if x != y)[:3000])
    return failures


def handles_probe(wine, run_env, drive_c):
    """Patch 0065 (the handle table, K2): handles.exe's result lines must be identical with the OBJ family
    on, off (VMMATE_NT_OBJ=0 = Wine's paths), with closes through the server (VMMATE_NT_OFF=NtClose),
    without the descriptor push (VMMATE_NT_OFF=push_fd) and in verify mode (0 differences); the
    default run must queue closes and receive pushed descriptors (VMMATE_NT_OBJ_STATS lines).
    Then times file operations and duplicate+close with the family on and off."""
    failures = 0
    ws = wine.replace("bin/wine", "bin/wineserver")
    st_re = re.compile(r"vmmate-nt: obj pid \d+:((?: [\w-]+ \d+)+)")
    bench = os.environ.get("VMMATE_HANDLES_BENCH", "2000")
    for exe in variants("handles"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("handles", exe)
            continue
        modes = [("wine", {"VMMATE_NT_OBJ": "0"}), ("k2", {}), ("noclose", {"VMMATE_NT_OFF": "NtClose"}),
                 ("nopush", {"VMMATE_NT_OFF": "push_fd"}), ("verify", {"VMMATE_NT_VERIFY": "OBJ"})]
        outs = {}
        for mode, extra in modes:
            log = os.path.join(drive_c, f"h-{exe}-{mode}.log")
            res = os.path.join(drive_c, f"h-{exe}-{mode}.txt")
            with open(log, "w") as fh:
                try:
                    got = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\h-{exe}-{mode}.txt"],
                                         env={**run_env, "VMMATE_NT_OBJ_STATS": "1", **extra}, cwd=drive_c,
                                         stdout=subprocess.DEVNULL, stderr=fh, timeout=600).returncode
                except subprocess.TimeoutExpired:
                    got = "timeout"
            subprocess.run([ws, "-w"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=120)
            text = open(res, "rb").read() if os.path.exists(res) else b""
            stats = {}
            for m in st_re.finditer(open(log, errors="replace").read()):
                it = iter(m.group(1).split())
                for k, v in zip(it, it):
                    stats[k] = stats.get(k, 0) + int(v)
            outs[mode] = (got, text, stats)
        if not outs["k2"][2]:
            failures += lacks(f"handles {exe}.exe: engine without patch 0065")
            continue
        ref = outs["wine"][1]
        for mode, (got, text, stats) in outs.items():
            same = text == ref
            ok = got == 0 and same and text.rstrip().endswith(b"== end")
            detail = ""
            if mode == "k2":
                ok = ok and stats.get("close-queued", 0) > 0 and stats.get("push-fd", 0) > 0
                detail = (f", queued {stats.get('close-queued', 0)} closes (server {stats.get('close-server', 0)}), "
                          f"{stats.get('push-fd', 0)} pushed descriptors, cache {stats.get('hit', 0)} hits / "
                          f"{stats.get('miss', 0)} misses, {stats.get('bell', 0)} doorbells")
            if mode == "verify":
                ok = ok and stats.get("vdiff", 1) == 0 and stats.get("verified", 0) > 0
                detail = f", {stats.get('verified', 0)} checks, {stats.get('vdiff', 0)} differences"
            if mode == "wine":
                ok = ok and stats.get("close-queued", 0) == 0
            failures += not ok
            nl = text.count(b"\n")
            print(f"{'PASS' if ok else 'FAIL'}  handles {exe}.exe {mode:8}: exit {got}, "
                  f"{nl} lines {'identical' if same else 'DIFFERENT'}{detail}")
            if not same:
                a, b = ref.decode(errors="replace").splitlines(), text.decode(errors="replace").splitlines()
                print("      first differences:\n" + "\n".join(f"  wine: {x}\n  {mode}: {y}"
                                                             for x, y in zip(a, b) if x != y)[:2000])
        times = {}
        for mode, extra in (("wine", {"VMMATE_NT_OBJ": "0"}), ("k2", {})) * 2:
            r = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\h-{exe}-bench.txt", bench], env={**run_env, **extra},
                               cwd=drive_c, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=900)
            subprocess.run([ws, "-w"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=120)
            for m in re.finditer(r"time (\w+) ([\d.]+)", r.stdout.decode(errors="replace")):
                times.setdefault((mode, m.group(1)), []).append(float(m.group(2)))
        for what in sorted({w for _, w in times}):
            w, k = min(times.get(("wine", what), [0])), min(times.get(("k2", what), [0]))
            print(f"      {exe} {what}: {w:.1f} us (Wine) -> {k:.1f} us (K2)")
    return failures


def crash_reports(host_dirs=None):
    """The crash reports written so far (name -> mtime): macOS's .ips, and the reports vmmate's own
    crash handler writes instead under scripts/nocrash.sh (check.sh, detach.sh and queue-runner jobs
    leave no .ips), named `host-crashes/<file>:<crashed executable>` so the
    process-name checks below match them."""
    d = os.path.expanduser("~/Library/Logs/DiagnosticReports")
    out = {}
    try:
        out = {f: os.path.getmtime(os.path.join(d, f)) for f in os.listdir(d)}
    except OSError:
        pass
    if host_dirs is None:
        homes = [os.environ.get("VMMATE_HOME"), os.path.expanduser("~/.vmmate")]
        host_dirs = sorted({os.path.realpath(os.path.join(h, "logs", "host-crashes")) for h in homes if h})
    for hd in host_dirs:
        try:
            names = [n for n in os.listdir(hd) if n.endswith("-host.txt")]
        except OSError:
            continue
        for n in names:
            p = os.path.join(hd, n)
            try:
                # regular files only, never through a link (as mac-crashes.py)
                st = os.lstat(p)
                if not stat.S_ISREG(st.st_mode):
                    continue
                fd = os.open(p, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
                with os.fdopen(fd, "r", errors="replace") as f:
                    head = f.read(4096)
                m = re.search(r"^Process: [0-9a-f]+ (.*)$", head, re.M)
                exe = m.group(1).strip() if m else ""
                # a cargo test binary's own fault (deps/<name>-<16 hex>, fault-injecting tests under
                # nocrash.sh) is not a crash of the engine under probe
                if os.path.basename(os.path.dirname(exe)) == "deps" and re.search(r"-[0-9a-f]{16}$", exe):
                    continue
                out[f"host-crashes/{n}:{os.path.basename(m.group(1)) if m else '?'}"] = st.st_mtime
            except OSError:
                continue
    return out


def our_crash(name):
    """Whether a crash_reports() name is one of ours (wine, the preloader, the controller)."""
    return any(k in name.lower() for k in ("wine", "vmmate", "xarch", "preloader"))


def crash_reports_selftest():
    """A crash the nocrash handler kept from ReportCrash (a report, no .ips) is new and ours, so
    exitstress fails on it."""
    import tempfile
    with tempfile.TemporaryDirectory() as td:
        before = crash_reports(host_dirs=[td])
        with open(os.path.join(td, "20261111-120000-1a2b-0-host.txt"), "w") as f:
            f.write("vmmate host crash report\nProcess: 1a2b /eng/bin/wine\n"
                    "Host exception: EXC_CRASH (type 10), signal 6 SIGABRT\n")
        with open(os.path.join(td, "notes.txt"), "w") as f:
            f.write("not a report")
        # a link named like a report is never followed (nor a FIFO opened)
        os.symlink(os.path.join(td, "notes.txt"), os.path.join(td, "20261111-120001-1a2c-0-host.txt"))
        os.mkfifo(os.path.join(td, "20261111-120002-1a2d-0-host.txt"))
        with open(os.path.join(td, "20261111-120003-1a2e-0-host.txt"), "w") as f:
            f.write("vmmate host crash report\nProcess: 1a2e /x/target/debug/deps/vmmate_x86-0123456789abcdef\n"
                    "Host exception: EXC_BAD_ACCESS (type 1), signal 11 SIGSEGV\n")
        new = [f for f in crash_reports(host_dirs=[td]) if f not in before]
        if new != ["host-crashes/20261111-120000-1a2b-0-host.txt:wine"] or not all(map(our_crash, new)):
            raise SystemExit(f"crash reports selftest FAILED: a host report of wine not seen as ours: {new}")
    print("crash reports selftest ok")


def msyncmap_probe(wine, run_env, drive_c):
    """Patch 0069: a wineserver that cannot map an msync shm page fails that object, not itself."""
    failures = 0
    ws = wine.replace("bin/wine", "bin/wineserver")
    if not os.path.exists(os.path.join(drive_c, "msyncmap.exe")):
        return unbuilt("msyncmap", "msyncmap")
    # hangs lane: get_shm passed an uninitialised address hint to
    # mach_vm_map(VM_FLAGS_ANYWHERE), which searches upward from it and never wraps, so stack garbage above the
    # last free hole failed whole pages (STATUS_NO_MEMORY for every object in them). VMMATE_MSYNC_POISON_STACK=1
    # makes that garbage deterministic (0xff bytes below msync_alloc_shm): every object must still be created.
    for label, extra in (("all pages", {}), ("all pages, poisoned stack", {"VMMATE_MSYNC_POISON_STACK": "1"}),
                         ("records from index 200,000", {"VMMATE_MSYNC_START_IDX": "200000"}),
                         ("every 7th page fails", {"VMMATE_MSYNC_FAIL_MAP": "7"})):
        # a fresh wineserver, started by this run's client with its environment
        subprocess.run([ws, "-k"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=60)
        log = os.path.join(drive_c, "msyncmap.out")
        with open(log, "w") as fo:
            try:
                got = subprocess.run([wine, "C:\\msyncmap.exe", "40000"], env={**run_env, **extra}, cwd=drive_c,
                                     stdout=fo, stderr=subprocess.STDOUT, timeout=600).returncode
            except subprocess.TimeoutExpired:
                got = "timeout"
        out = open(log, errors="replace").read()
        m = re.search(r"msyncmap created (\d+) failed (\d+) alive (\d+)", out)
        created, failed, alive = (int(x) for x in m.groups()) if m else (0, -1, 0)
        crashed = "wineserver crashed" in out
        # engine patch 0124 ("msync-map-diag"): a failed map names the regions of 1 GB or more (Darwin's arm64 guard
        # is always one), the VM tags holding 1 GB or more and the free holes below the top
        named = (re.search(r"msync: region [0-9a-f]+-[0-9a-f]+ \d+ MB tag \d+ ", out)
                 and re.search(r"msync: tag \d+: \d+ regions", out)
                 and re.search(r"free holes below the top \d+ MB, largest \d+ MB at [0-9a-f]+, top [0-9a-f]+", out))
        injected = "VMMATE_MSYNC_FAIL_MAP" in extra
        ok = got == 0 and alive == 1 and not crashed and ((failed == 0) if not injected else (failed > 0 and named))
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  msyncmap ({label}): exit {got}, created {created}, failed {failed}, "
              f"alive {alive}, server crashed {crashed}" + (f", big regions named {bool(named)}" if injected else ""))
        if injected or not ok:  # the failure's own account of the address space
            lines = [l for l in out.splitlines()
                     if l.startswith("msync") and (not named or l.startswith(("msync: error", "msync: tag")))]
            print(("      " + " | ".join(lines))[:3000])
    subprocess.run([ws, "-k"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=60)
    return failures


FSNOTIFY_WANT = [("create", 1, "a.txt"), ("write", 3, "a.txt"), ("rename", 4, "a.txt"), ("rename", 5, "b.txt"),
                 ("mkdir", 1, "sub"), ("subfile", 1, "sub\\c.txt"), ("delete", 2, "b.txt")]


def fsnotify_probe(wine, run_env, drive_c):
    """Patch 0082: directory change notifications as file watchers use them (libuv's
    ReadDirectoryChangesW on a completion port, a subtree; FindFirstChangeNotification): every
    change comes back with Windows' action and name, on every PE side, with its latency."""
    failures = 0
    for exe in variants("fsnotify"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("fsnotify", exe)
            continue
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe"], env=run_env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=120)
            got, out = r.returncode, r.stdout.decode(errors="replace")
        except subprocess.TimeoutExpired:
            got, out = "timeout", ""
        evs = set()
        for m in re.finditer(r"^ev (\w+) (\d+) (.+?)\r?$", out, re.M):
            evs.add((m.group(1), int(m.group(2)), m.group(3)))
        missing = [w for w in FSNOTIFY_WANT if w not in evs]
        ffcn = re.search(r"ffcn wait (\d+)", out)
        lat = " ".join(f"{m.group(1)}={m.group(2)}" for m in re.finditer(r"time (\w+) (\S+)", out))
        ok = got == 0 and not missing and ffcn and ffcn.group(1) == "0" and "fsnotify done" in out
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  fsnotify {exe}.exe: exit {got}, {len(evs)} actions, missing {missing}, "
              f"FindFirstChangeNotification wait {ffcn.group(1) if ffcn else '?'}; {lat}")
    return failures


def hostpipe_probe(wine, run_env, drive_c):
    """Patch 0086: a host pipe on stdin whose writer stays open (see tests/engine/hostpipe.c)."""
    failures = 0
    for exe in variants("hostpipe"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("hostpipe", exe)
            continue
        p = subprocess.Popen([wine, f"C:\\{exe}.exe"], env=run_env, cwd=drive_c, stdin=subprocess.PIPE,
                             stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        out, buf, deadline = [], b"", time.time() + 120
        while time.time() < deadline:
            r, _, _ = select.select([p.stdout], [], [], 1)
            if not r:
                if p.poll() is not None:
                    break
                continue
            chunk = os.read(p.stdout.fileno(), 4096)
            if not chunk:
                break
            buf += chunk
            while b"\n" in buf:
                line, buf = buf.split(b"\n", 1)
                line = line.decode(errors="replace").rstrip("\r")
                out.append(line)
                if line == "ready":
                    p.stdin.write(b"ab\n")
                    p.stdin.flush()
        try:  # stdout's end comes just before the process is gone
            p.wait(timeout=max(1, deadline - time.time()))
        except subprocess.TimeoutExpired:
            pass
        timed_out = p.poll() is None
        if timed_out:
            ps = subprocess.run(["ps", "-ax", "-o", "pid,ppid,stat,etime,command"], capture_output=True, text=True).stdout
            print("      still running: " + " | ".join(l.strip()[:140] for l in ps.splitlines() if "hostpipe" in l))
            p.kill()
        got = p.wait()
        p.stdin.close()  # the writer stayed open the whole run
        fails = [l for l in out if l.startswith("FAIL")]
        cancel = next((l for l in out if l.startswith("cancel:")), "cancel: ?")
        ok = not timed_out and got == 0 and not fails and any(l.startswith("hostpipe done") for l in out)
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  hostpipe {exe}.exe: exit {'timeout' if timed_out else got}, {cancel}"
              + (f"; {'; '.join(fails)}" if fails else ""))
        if not ok:
            print("      output: " + " | ".join(out)[:1500])
    return failures


def httpfull_probe(wine, run_env, drive_c):
    """Patch 0085: http.sys with its receive buffer exactly full and a pipelined request behind it."""
    failures = 0
    for exe in variants("httpfull"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("httpfull", exe)
            continue
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe"], env=run_env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=120)
            got, out = r.returncode, r.stdout.decode(errors="replace")
        except subprocess.TimeoutExpired:
            got, out = "timeout", ""
        fails = [l.strip() for l in out.splitlines() if l.startswith("FAIL")]
        ok = got == 0 and not fails and "httpfull done" in out
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  httpfull {exe}.exe: exit {got}" + (f"; {'; '.join(fails)}" if fails else ""))
    return failures


def ifchange_probe(wine, run_env, drive_c, session, env_id):
    """Patch 0123: SIO_ADDRESS_LIST_CHANGE must stay pending (cancelled by closesocket;
    WSAEWOULDBLOCK when non-blocking) both where the guest's adapters are the network namespace's (they never
    change; host changes must not show) and where the controller's sandbox denies PF_ROUTE
    (tests/engine/ifchange.c). Each PE side runs three ways: outside the sandbox with VMMATE_NETNS=1 (the
    namespace branch), through the controller's sandboxed `run` (namespace on, as vmmate ships), and through a
    controller started with VMMATE_NETNS=0 (sandbox without the namespace: the EPERM fallback)."""
    failures = 0
    server = wine.replace("bin/wine", "bin/wineserver")

    def result(name, where=None):
        p = os.path.join(where or drive_c, name)
        return open(p, errors="replace").read() if os.path.exists(p) else ""

    def kill_server():
        try:
            subprocess.run([server, "-k"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=60)
        except subprocess.TimeoutExpired:
            pass

    def verdict(exe, how, got, rep, where=None):
        out = result(rep, where)
        ok = got == 0 and "ifchange ok" in out
        print(f"{'PASS' if ok else 'FAIL'}  ifchange {exe}.exe {how}: exit {got}"
              + ("" if ok else "; " + (" | ".join(l for l in out.splitlines() if l.startswith("FAIL")) or "no report")[:300]))
        return not ok

    nsoff = nsenv = None
    try:
        for exe in variants("ifchange"):
            if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
                failures += unbuilt("ifchange", exe)
                continue
            kill_server()
            rep = f"ifc-{exe}-ns.txt"
            try:
                got = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\{rep}"], env={**run_env, "VMMATE_NETNS": "1"},
                                     cwd=drive_c, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                     timeout=120).returncode
            except subprocess.TimeoutExpired:
                got = "timeout"
            failures += verdict(exe, "unsandboxed, namespace", got, rep)
            kill_server()  # the sandboxed run starts its own server inside the sandbox
            rep = f"ifc-{exe}-sandbox-ns.txt"
            okc, res, _ = session.call("run", env=env_id, exe=f"C:\\{exe}.exe", args=[f"C:\\{rep}"])
            failures += verdict(exe, "sandboxed, namespace", (res or {}).get("exit_code") if okc else f"run failed: {str(res)[:80]}", rep)
            # a controller started with VMMATE_NETNS=0 runs its environments without the namespace (A/B), still
            # sandboxed: the EPERM fallback; it gets an environment of its own (the first one is this session's)
            if nsoff is None:
                saved = os.environ.get("VMMATE_NETNS")
                os.environ["VMMATE_NETNS"] = "0"
                try:
                    nsoff = compat.Session("openwine", os.path.join(drive_c, "ifc-mcp.err"))
                finally:
                    if saved is None:
                        os.environ.pop("VMMATE_NETNS", None)
                    else:
                        os.environ["VMMATE_NETNS"] = saved
                base = (sys.argv[sys.argv.index("--base") + 1] if "--base" in sys.argv
                        else os.environ.get("VMMATE_GATE_BASE") or "win64-ref1")
                okc, nsenv, _ = nsoff.call("env_create", base=base)
                if not okc:
                    print(f"FAIL  ifchange: env_create without the namespace failed: {str(nsenv)[:200]}")
                    failures += 1
                    nsenv = None
            if nsenv:
                nsdrive = os.path.join(os.path.realpath(nsenv["dir"]), "drive_c")
                shutil.copy(os.path.join(drive_c, f"{exe}.exe"), nsdrive)
                rep = f"ifc-{exe}-sandbox-nons.txt"
                okc, res, _ = nsoff.call("run", env=nsenv["env"], exe=f"C:\\{exe}.exe", args=[f"C:\\{rep}"])
                failures += verdict(exe, "sandboxed, no namespace",
                                    (res or {}).get("exit_code") if okc else f"run failed: {str(res)[:80]}", rep, nsdrive)
            kill_server()
    finally:
        if nsoff is not None:
            if nsenv:
                nsoff.call("env_destroy", env=nsenv["env"])
            nsoff.close()
    return failures


def mcast6_probe(wine, run_env, drive_c, session, env_id):
    """Engine patch 0160 (steam-robust lane patch 0001 before the merge): IPv6 multicast membership succeeds in the loopback namespace
    (tests/engine/mcast6.c). Each PE side runs unsandboxed with VMMATE_NETNS=1 and through the controller's
    sandboxed `run` (namespace on, as vmmate ships); never without the namespace: a host socket's join would send
    an MLD report on the Mac's network."""
    failures = 0
    server = wine.replace("bin/wine", "bin/wineserver")

    def kill_server():
        try:
            subprocess.run([server, "-k"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=60)
        except subprocess.TimeoutExpired:
            pass

    def verdict(exe, how, got, rep):
        p = os.path.join(drive_c, rep)
        out = open(p, errors="replace").read() if os.path.exists(p) else ""
        ok = got == 0 and "mcast6 ok" in out
        print(f"{'PASS' if ok else 'FAIL'}  mcast6 {exe}.exe {how}: exit {got}"
              + ("" if ok else "; " + (" | ".join(l for l in out.splitlines() if l.startswith("FAIL")) or "no report")[:300]))
        return not ok

    for exe in variants("mcast6"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("mcast6", exe)
            continue
        kill_server()
        rep = f"mc6-{exe}-ns.txt"
        try:
            got = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\{rep}"], env={**run_env, "VMMATE_NETNS": "1"},
                                 cwd=drive_c, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                 timeout=120).returncode
        except subprocess.TimeoutExpired:
            got = "timeout"
        failures += verdict(exe, "unsandboxed, namespace", got, rep)
        kill_server()  # the sandboxed run starts its own server inside the sandbox
        if os.environ.get("VMMATE_NETNS") == "0":
            print(f"SKIP  mcast6 {exe}.exe sandboxed: this controller runs without the namespace (VMMATE_NETNS=0)")
            continue
        rep = f"mc6-{exe}-sandbox.txt"
        okc, res, _ = session.call("run", env=env_id, exe=f"C:\\{exe}.exe", args=[f"C:\\{rep}"])
        failures += verdict(exe, "sandboxed, namespace",
                            (res or {}).get("exit_code") if okc else f"run failed: {str(res)[:80]}", rep)
        kill_server()
    return failures


def vfwenum_probe(drive_c, session, env_id):
    """VfW decoder enumeration (tests/engine/vfwenum.c) runs to its end
    in a controller environment. The first winegstreamer.dll forwarder (media ABI 2) exported only the WM sync reader;
    ir50_32.dll statically imports winegstreamer_create_video_decoder, so ICOpen of IV50 aborted the process
    ("unimplemented function ... starting debugger"). Through the sandboxed `run`, where the controller installs the
    forwarder."""
    failures = 0
    for exe in variants("vfwenum"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("vfwenum", exe)
            continue
        rep = f"vfw-{exe}.txt"
        okc, res, _ = session.call("run", env=env_id, exe=f"C:\\{exe}.exe", args=[f"C:\\{rep}"], timeout_ms=120000)
        got = (res or {}).get("exit_code") if okc else f"run failed: {str(res)[:80]}"
        p = os.path.join(drive_c, rep)
        out = open(p, errors="replace").read() if os.path.exists(p) else ""
        fw = os.path.exists(os.path.join(drive_c, "windows", "system32", "winegstreamer.dll"))
        ok = got == 0 and "vfwenum ok" in out
        summary = next((l for l in out.splitlines() if " codecs, " in l), "no codec count")
        print(f"{'PASS' if ok else 'FAIL'}  vfwenum {exe}.exe: exit {got}; {summary}; "
              f"{' '.join(l.split(' ', 1)[1] for l in out.splitlines() if l.startswith('locate '))}"
              f"; forwarder in system32: {'yes' if fw else 'no'}"
              + ("" if ok else "; last: " + (out.strip().splitlines() or ["(empty)"])[-1][:120]))
        failures += not ok
    return failures


def tckeyenv_probe(wine, run_env, drive_c):
    """x86-emulator.md 10.16: the translation-cache secret VMMATE_X86_TC_KEY reaches the engine (the
    Unix environment) but not a Windows program's environment block (GetEnvironmentVariable, the block's strings),
    on every PE side; a control variable must arrive. SKIP on an engine whose ntdll.so lacks the filter."""
    ntdll = os.path.join(os.path.dirname(wine), "..", "lib", "wine", "aarch64-unix" if ARCH == "arm64" else
                         "x86_64-unix", "ntdll.so")
    try:
        with open(ntdll, "rb") as f:
            filtered = b"VMMATE_X86_TC_KEY=" in f.read()
    except OSError:
        filtered = False
    if not filtered:
        return lacks("tckeyenv: engine without the VMMATE_X86_TC_KEY environment filter")
    secret = os.urandom(32).hex()
    env = {**run_env, "VMMATE_X86_TC_KEY": secret, "VMMATE_PROBE_CTRL": "ctrl-ok"}
    failures = ran = 0
    for exe in variants("tckeyenv"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("tckeyenv", exe)
            continue
        ran += 1
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe", secret[:32]], env=env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=120)
            out, rc = r.stdout.decode(errors="replace"), r.returncode
        except subprocess.TimeoutExpired:
            out, rc = "", "timeout"
        lines = {l.strip() for l in out.splitlines()}
        ok = {"key absent", "block clean", "ctrl ctrl-ok", "tckeyenv done"} <= lines
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  tckeyenv {exe}.exe: exit {rc}, {sorted(l for l in lines if l)}")
    if not ran:
        print(f"FAIL  tckeyenv: no tckeyenv executable in {drive_c}")
        failures += 1
    return failures


def sendbuf_probe(wine, run_env, drive_c):
    """Patch 0090: a background send outlives the thread that queued it (tests/engine/sendbuf.c)."""
    failures = 0
    rounds = os.environ.get("VMMATE_SENDBUF_ROUNDS", "20")
    for exe in variants("sendbuf"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("sendbuf", exe)
            continue
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe", rounds], env=run_env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=600)
            got, out = r.returncode, r.stdout.decode(errors="replace")
        except subprocess.TimeoutExpired:
            got, out = "timeout", ""
        bad = [l.strip() for l in out.splitlines() if l.startswith(("ended early", "STUCK")) or "lost data" in l]
        ok = got == 0 and "sendbuf ok" in out
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  sendbuf {exe}.exe: exit {got}, {rounds} rounds" + (f"; {bad[0]}" if bad else ""))
    return failures


def host_identity():
    """What must never reach a Windows program: the Mac's host name (and its first
    label), its interface names, every IPv4/IPv6 address on them except loopback, and its DNS servers.
    {value: kind}, kind one of hostname, interface, mac, address, dns (reports name kinds, never values)."""
    secret = {}
    name = subprocess.run(["/bin/hostname"], capture_output=True, text=True).stdout.strip()
    if name:
        secret[name.lower()] = secret[name.split(".")[0].lower()] = "hostname"
    out = subprocess.run(["/sbin/ifconfig"], capture_output=True, text=True).stdout
    for ln in out.splitlines():
        m = re.match(r"^(\w+): flags", ln)
        if m and m.group(1) != "lo0":
            secret[m.group(1).lower()] = "interface"
        # MAC addresses (hostleak prints GetAdaptersAddresses' as "mac aa:bb:..."), lower-case with leading
        # zeros, as ifconfig prints them
        m = re.match(r"^\s+ether ([0-9a-fA-F:]{17})", ln)
        if m and m.group(1).lower() != "00:00:00:00:00:00":
            secret[m.group(1).lower()] = "mac"
        # every address but lo0's own (exact values: a prefix test once skipped every fe80::1xxx link-local
        # address of en0, review 2026-10-21); a scope suffix (%en0) is cut, programs print the bare address
        m = re.match(r"^\s+inet6? ([0-9a-fA-F:.]+)", ln)
        if m and m.group(1).lower() not in ("::1", "fe80::1") and not m.group(1).startswith("127."):
            secret[m.group(1).lower()] = "address"
    dns = subprocess.run(["/usr/sbin/scutil", "--dns"], capture_output=True, text=True).stdout
    for m in re.findall(r"nameserver\[\d+\] : (\S+)", dns):
        # a local resolver (dnsmasq, a VPN client) listens on loopback: not the Mac's, and every loopback line would
        # count as a leak
        if not m.startswith("127.") and m.lower() not in ("::1", "fe80::1"):
            secret.setdefault(m.lower(), "dns")
    # the LAN gateway (route_nexthop, adapterinfo_gateway, a TTL-limited ping's reply)
    route = subprocess.run(["/sbin/route", "-n", "get", "default"], capture_output=True, text=True).stdout
    for m in re.findall(r"gateway: (\S+)", route):
        if not m.startswith("127.") and m.lower() not in ("::1", "fe80::1"):
            secret.setdefault(m.lower(), "gateway")
    return {x: k for x, k in secret.items() if len(x) > 2}


def hostleak_leaks(lines, secret):
    """The hostleak.exe lines that leak, every one once: a value of the Mac's (host_identity), or any echo reply
    (hostleak.exe pings only off-machine addresses, 8.8.8.8 with TTL 1 and 224.0.0.1, which the environment never
    answers: a reply, whoever sends it, means a packet reached the LAN)."""
    return list(dict.fromkeys(ln for ln in lines
                              if ln.startswith("icmp_reply ") or any(x in ln.lower() for x in secret)))


def hostleak_kind(line, secret):
    """(route, kind) of a leaked line, never its value."""
    if line.startswith("icmp_reply "):
        return ("icmp_reply", "echo reply")
    return (line.split(" ", 1)[0], next(secret[x] for x in secret if x in line.lower()))


def secret_ok(secret):
    """host_identity() read enough to check against: the host name and at least one interface (an empty set, from
    a run where hostname/ifconfig are unreadable, would let every probe pass)."""
    kinds = set(secret.values())
    return "hostname" in kinds and "interface" in kinds


def hostleak_probe(wine, run_env, drive_c, services):
    """Privacy: with the loopback namespace and the environment's own name, no name, address or DNS
    server a Windows program can read (gethostname, GetComputerNameEx, GetAdaptersAddresses, GetNetworkParams,
    SIO_GET_INTERFACE_LIST, getaddrinfo of its own name) is the Mac's (tests/engine/hostleak.c).
    The interface list check ("the namespace's view": loopback and the virtual adapter 192.0.2.2) is
    SIO_GET_INTERFACE_LIST's (engine patch 0142), in every services profile. Under "lean" or "wine" Wine's
    nsiproxy.sys answered NSI from the host's getifaddrs, which this unsandboxed run can read (measured
    2026-10-20 and 2026-10-21: every interface name, MAC, address and the LAN gateway through
    GetAdaptersAddresses/Info, GetIpAddrTable, GetIpForwardTable, SIO_ADDRESS_LIST_QUERY and gethostbyname("")):
    with the namespace on it now shows only loopback (board-fix5), and hostleak_confined_probe runs this probe
    in an environment of every profile, unconfined and through the controller."""
    failures = 0
    # An engine built before patches 0137-0143 has no environment host name (0141) or namespace interface
    # list (0142): skip, as every probe does for a missing patch, rather than fail on the reference engine.
    libdir = os.path.join(os.path.dirname(os.path.dirname(wine)), "lib", "wine")
    marked = False
    for sub in ("aarch64-unix", "x86_64-unix"):
        try:
            with open(os.path.join(libdir, sub, "ws2_32.so"), "rb") as fh:
                marked = marked or b"VMMATE_HOSTNAME" in fh.read()
        except OSError:
            continue
    if not marked:
        # The reference engine must carry it once the series has it (review of batch q): a ref1 left
        # behind the series would otherwise pass this gate by skipping it. VMMATE_HOSTLEAK_OLD_REF=1 is the
        # stopgap until ref1 is rebuilt.
        app = os.path.realpath(os.path.join(os.path.dirname(wine), "..", "..", "..", ".."))  # .../<engine>/Wine.app
        reference = os.path.basename(os.path.dirname(app)) in ("wine-arm64x-wow-ref1", os.environ.get("VMMATE_GATE_ENGINE"))
        in_series = any(n.startswith("0141-") for n in os.listdir(os.path.join(ROOT, "engine", "patches")))
        if reference and in_series and os.environ.get("VMMATE_HOSTLEAK_OLD_REF") != "1":
            print("FAIL  hostleak: the reference engine lacks the environment host name (patch 0141): rebuild ref1")
            return 1
        print("SKIP  hostleak: engine without the environment host name (patch 0141)")
        return 0
    secret = host_identity()
    if not secret_ok(secret):
        print(f"FAIL  hostleak: the Mac's identity is unreadable ({len(secret)} values): nothing to check against")
        return 1
    env = {**run_env, "VMMATE_NETNS": "1", "VMMATE_HOSTNAME": "VMMATE-PROBE1"}
    ran = 0
    for exe in variants("hostleak"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("hostleak", exe)
            continue
        ran += 1
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe"], env=env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=300)
            out, rc = r.stdout.decode(errors="replace"), r.returncode
        except subprocess.TimeoutExpired:
            out, rc = "", "timeout"
        lines = [l.strip() for l in out.splitlines() if l.strip()]
        leaks = hostleak_leaks(lines, secret)
        kind = lambda l: hostleak_kind(l, secret)  # noqa: E731
        names = [l for l in lines if l.startswith("gethostname ")]
        # the namespace is on: the interface list is the environment's (loopback and the virtual adapter), not
        # the host's (a namespace silently off would list the Mac's interfaces: a check.sh gate runs this probe)
        view = {"interface 127.0.0.1", "interface 192.0.2.2"} <= set(lines)
        ok = "hostleak done" in out and not leaks and names == ["gethostname VMMATE-PROBE1"] * len(names) and names and view
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  hostleak {exe}.exe: exit {rc}, services {services}, {len(lines)} values, "
              f"{len(secret)} host values checked"
              # every leak, by route and kind of value, never the value itself (check.sh logs)
              + (f"; {len(leaks)} leaked: {sorted({kind(l) for l in leaks})}" if leaks else "")
              # ... the leaked lines themselves only on request (a local debugging run)
              + (f"; values: {leaks}" if leaks and os.environ.get("VMMATE_HOSTLEAK_SHOW") == "1" else "")
              + ("" if names else "; no gethostname")
              + ("" if view else "; interface list is not the namespace's (SIO_GET_INTERFACE_LIST, patch 0142)"))
    if not ran:
        print(f"FAIL  hostleak: no hostleak executable in {drive_c}")
        failures += 1
    return failures


def hostleak_egress_probe(s, base, work):
    """Privacy in an egress environment (docs/designs/steam.md; board-fix5, 2026-10-21): the controller's proxy
    hands the app a connected host TCP socket in place of the namespace one, so hostleak.exe keeps a connection to an
    allowed Valve host open while it reads every route, including that socket's own name and the TCP table. No value
    may be the Mac's. Without the internet the connection fails: then the rest is still checked and the connected
    part is reported as not checked (SKIP), never passed."""
    secret = host_identity()
    if not secret_ok(secret):
        print(f"FAIL  hostleak-egress: the Mac's identity is unreadable ({len(secret)} values)")
        return 1
    exes = [exe for exe in variants("hostleak") if os.path.exists(os.path.join(work, f"{exe}.exe"))]
    if not exes:
        print(f"FAIL  hostleak-egress: no hostleak executable was built in {work}")
        return 1
    # an egress steam environment from a base without a Steam client is the harness's alone: an agent's controller
    # refuses it (T9 input guard), so this probe gets a controller of its own started with
    # VMMATE_STEAM_UNGUARDED=1, like games-v1's no-input steps
    saved = os.environ.get("VMMATE_STEAM_UNGUARDED")
    os.environ["VMMATE_STEAM_UNGUARDED"] = "1"
    try:
        s = compat.Session("openwine", os.path.join(work, "egress-mcp.err"))
    finally:
        if saved is None:
            os.environ.pop("VMMATE_STEAM_UNGUARDED", None)
        else:
            os.environ["VMMATE_STEAM_UNGUARDED"] = saved
    try:
        return _hostleak_egress_run(s, base, work, exes, secret)
    finally:
        s.close()


def _hostleak_egress_run(s, base, work, exes, secret):
    ok, env, _ = s.call("env_create", base=base, egress="steam")
    if not ok:
        print(f"FAIL  hostleak-egress: env_create failed: {env}"[:400])
        return 1
    failures = 0
    try:
        drive_c = os.path.join(os.path.realpath(env["dir"]), "drive_c")
        for exe in exes:
            shutil.copy(os.path.join(work, f"{exe}.exe"), drive_c)
            rok, res, _ = s.call("run", env=env["env"], exe=f"C:\\{exe}.exe",
                                 args=["store.steampowered.com", "443"], timeout_ms=180000)
            out = (res.get("output") or "") if isinstance(res, dict) else ""
            if not rok and isinstance(res, dict):
                out = ((res.get("error") or {}).get("report") or {}).get("output") or out
            lines = [ln.strip() for ln in out.replace("\r", "").splitlines() if ln.strip()]
            leaks = hostleak_leaks(lines, secret)
            connected = any(ln.startswith("tcp_connected ") for ln in lines)
            passed = rok and "hostleak done" in out and not leaks
            failures += not passed
            # kinds, never values, in check.sh logs (the socket's own address only on request)
            print(f"{'PASS' if passed else 'FAIL'}  hostleak-egress {exe}.exe: {len(lines)} values, "
                  f"{len(secret)} host values checked, connection {'made' if connected else 'not made'}"
                  + (f"; {len(leaks)} leaked: {sorted({ln.split(' ', 1)[0] for ln in leaks})}" if leaks else "")
                  + (f"; values: {leaks}" if leaks and os.environ.get("VMMATE_HOSTLEAK_SHOW") == "1" else ""))
            if not connected:
                print(f"SKIP  hostleak-egress {exe}.exe connected socket: no connection to the allowed host (offline?)")
            if os.environ.get("VMMATE_HOSTLEAK_SHOW") == "2":
                print("      " + "; ".join(lines))
    finally:
        s.cleanup_call("env_destroy", env=env["env"])
    return failures


HOSTLEAK_PROFILES = tuple(os.environ.get("VMMATE_HOSTLEAK_PROFILES", "lean,wine,rust").split(","))


def hostleak_confined_probe(s, base, work, wine=None, run_env=None):
    """Privacy, the product path (board-fix5, 2026-10-21): hostleak.exe run through the controller's `run`
    (confined: the environment's sandbox profile, the controller's environment), in a fresh environment of every
    services profile. hostleak_probe runs unconfined, where Wine's nsiproxy (lean, wine) reads the Mac's interfaces
    unless the engine hides them itself. Every name and address must be the environment's. It fails, never passes
    vacuously (review 2026-10-21), when an environment's profile is not the one asked for or was not applied (no
    vmmate-svchost build: rust falls back to lean; services `skipped`), no probe executable exists, the unconfined
    half cannot run, or the Mac's identity could not be read (secret_ok)."""
    failures = 0
    secret = host_identity()
    if not secret_ok(secret):
        print(f"FAIL  hostleak-confined: the Mac's identity is unreadable ({len(secret)} values): nothing to check against")
        return 1
    if not wine or run_env is None:
        print("FAIL  hostleak-confined: no engine wine or run environment for the unconfined half")
        failures += 1
    exes = [exe for exe in variants("hostleak") if os.path.exists(os.path.join(work, f"{exe}.exe"))]
    if not exes:
        print(f"FAIL  hostleak-confined: no hostleak executable was built in {work}")
        return failures + 1
    for profile in HOSTLEAK_PROFILES:
        ok, env, _ = s.call("env_create", base=base, services=profile)
        if not ok:
            print(f"FAIL  hostleak-confined services {profile}: env_create failed: {env}"[:400])
            failures += 1
            continue
        svc = env.get("services")
        got_profile = svc.get("profile") if isinstance(svc, dict) else svc
        skipped = svc.get("skipped") if isinstance(svc, dict) else None
        try:
            if got_profile != profile or skipped or env.get("services_fallback"):
                print(f"FAIL  hostleak-confined services {profile}: the environment runs {got_profile!r}"
                      + (f" (not applied: {skipped})" if skipped else "")
                      + (f" (fallback: {env['services_fallback']})" if env.get("services_fallback") else ""))
                failures += 1
                continue
            prefix = os.path.realpath(env["dir"])
            drive_c = os.path.join(prefix, "drive_c")
            for exe in exes:
                shutil.copy(os.path.join(work, f"{exe}.exe"), drive_c)
            if wine and run_env is not None:
                # the same environment unconfined first (its own wineserver and services, started by the probe:
                # nothing but the engine itself hides the Mac there), then stopped for the confined runs
                s.cleanup_call("stop", env=env["env"])
                failures += hostleak_probe(wine, {**run_env, "WINEPREFIX": prefix}, drive_c, f"{profile} (unconfined)")
                subprocess.run([os.path.join(os.path.dirname(wine), "wineserver"), "-k"], env={"WINEPREFIX": prefix},
                               timeout=60, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            for exe in exes:
                rok, res, _ = s.call("run", env=env["env"], exe=f"C:\\{exe}.exe", timeout_ms=180000)
                out = (res.get("output") or "") if isinstance(res, dict) else ""
                if not rok and isinstance(res, dict):
                    out = ((res.get("error") or {}).get("report") or {}).get("output") or out
                lines = [ln.strip() for ln in out.replace("\r", "").splitlines() if ln.strip()]
                leaks = hostleak_leaks(lines, secret)
                kind = lambda ln: hostleak_kind(ln, secret)  # noqa: E731
                done = "hostleak done" in out
                passed = rok and done and not leaks
                failures += not passed
                print(f"{'PASS' if passed else 'FAIL'}  hostleak-confined services {profile}"
                      + f" {exe}.exe: {'ran' if rok else 'run failed'}, {len(lines)} values, {len(secret)} host values checked"
                      + ("" if done else "; no 'hostleak done' (hang or crash)")
                      + (f"; {len(leaks)} leaked: {sorted({kind(ln) for ln in leaks})}" if leaks else "")
                      + (f"; values: {leaks}" if leaks and os.environ.get("VMMATE_HOSTLEAK_SHOW") == "1" else ""))
                if os.environ.get("VMMATE_HOSTLEAK_SHOW") == "2":  # a local debugging run: every value
                    print("      " + "; ".join(lines))
        finally:
            s.cleanup_call("env_destroy", env=env["env"])
    return failures


# winecoreaudio's render gate (patch 0155): its refusal reason, present only in an engine with the gate
RENDER_GATE_MARK = b"a device with input streams (no microphone grant)"


def mac_audio_devices():
    """The Mac's audio devices as system_profiler lists them: [(name, input channels, output channels, default
    output)]. Device properties only (no I/O), so nothing here reaches TCC; [] when unreadable."""
    def channels(v):
        try:
            return int(v or 0)
        except (TypeError, ValueError):
            return 1  # unreadable counts as present (the conservative answer for input)

    try:
        out = subprocess.run(["/usr/sbin/system_profiler", "-json", "SPAudioDataType"], capture_output=True,
                             timeout=60).stdout
        items = [i for top in json.loads(out).get("SPAudioDataType", []) for i in top.get("_items", [])]
        return [(str(i.get("_name", "")), channels(i.get("coreaudio_device_input")),
                 channels(i.get("coreaudio_device_output")),
                 i.get("coreaudio_default_audio_output_device") == "spaudio_yes") for i in items]
    except Exception:
        return []


def winecoreaudio_bytes(wine):
    libdir = os.path.join(os.path.dirname(os.path.dirname(wine)), "lib", "wine")
    so = b""
    for sub in ("aarch64-unix", "x86_64-unix"):
        for name in ("winecoreaudio.so", "winecoreaudio_wine.so"):
            try:
                with open(os.path.join(libdir, sub, name), "rb") as fh:
                    so += fh.read()
            except OSError:
                continue
    return so


def capdev_probe(wine, run_env, drive_c):
    """Design 1.4: without the microphone grant (no "mic" in VMMATE_CAPTURE, which no test run sets) a Windows program
    sees no capture device; render devices stay. Patch 0155 (2026-10-20: Audacity's output probe of the
    "Microsoft Teams Audio" device, 2 in and 2 out, raised the Microphone prompt): coreaudiod asks macOS for the
    Microphone, on the client's behalf, whenever a client makes an IOProc on a device with input streams, so without
    the grant no render device may be one that has input streams on the Mac, and while the Mac's default output
    device has input streams (every output unit's constructor binds it) there is none at all. capdev only enumerates
    endpoints (never a stream), so the probe cannot reach TCC on any engine. Runs only on an engine with the capture
    gate (earlier engines list capture endpoints); the render check only on one with the render gate."""
    so = winecoreaudio_bytes(wine)
    if b"VMMATE_CAPTURE" not in so:
        return lacks("capdev: engine without the capture gate")
    render_gate = RENDER_GATE_MARK in so
    devices = mac_audio_devices()
    with_input = {n for n, i, o, _ in devices if i > 0 and o > 0}
    default_has_input = any(d and i > 0 for _, i, _, d in devices)
    failures = 0
    env = {k: v for k, v in run_env.items() if k != "VMMATE_CAPTURE"}
    for exe in variants("capdev"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("capdev", exe)
            continue
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe"], env=env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=120)
            out = r.stdout.decode(errors="replace")
        except subprocess.TimeoutExpired:
            out = ""
        lines = [l.strip() for l in out.replace("\r", "").splitlines()]
        got = dict(l.split(" ", 1) for l in lines if " " in l and not l.startswith("rendername "))
        names = [l.split(" ", 1)[1] for l in lines if l.startswith("rendername ")]
        ok = got.get("capture") == "0" and got.get("wavein") == "0" and "render" in got
        why = ""
        if render_gate and ok:
            bad = sorted(set(names) & with_input)
            if bad:
                ok, why = False, f"; render devices with input streams: {bad}"
            elif default_has_input and got.get("render") != "0":
                ok, why = False, "; render devices while the default output device has input streams"
            elif not devices:
                why = "; Mac device list unreadable, names unchecked"
        elif not render_gate and set(names) & with_input:
            why = f"; render devices with input streams listed: {sorted(set(names) & with_input)} (opening one reaches TCC)"
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  capdev {exe}.exe{'' if render_gate else ' (no render gate)'}: "
              f"{' '.join(out.split())}{why}")
    return failures


def screen_locked():
    """IOConsoleLocked from the IORegistry root (no privacy query): CoreAudio's HAL units do not open while it is
    true (2026-10-20)."""
    try:
        out = subprocess.run(["/usr/sbin/ioreg", "-n", "Root", "-d1", "-a"], capture_output=True, timeout=10).stdout
        return bool(plistlib.loads(out).get("IOConsoleLocked", False))
    except Exception:
        return False


def audioinit_probe(wine, run_env, drive_c):
    """Engine patch 0153 (audio-resilience lane patch 0001 before the merge): winecoreaudio's
    AudioUnit calls are bounded (2 s), so opening the default render endpoint never hangs a program. Each IsFormatSupported, Initialize and Release must return within 3 s; with
    the screen unlocked, Initialize must succeed too (with it locked, AUDCLNT_E_DEVICE_INVALIDATED is the bounded
    answer). Render only: never a capture device. Runs only on an engine with the bound (on one without it, a locked
    screen hangs the probe until its timeout). An engine built with the test hook (VMMATE_AUDIO_TEST_STALL, never a
    release) also runs the late paths: a probe, an open and a close each held 4 s by the hook, and an open that never
    returns; each must answer in about 2 s and the process must still exit (only when the plain runs opened their units)."""
    so = winecoreaudio_bytes(wine)
    if b"CoreAudio did not answer in" not in so:
        return lacks("audioinit: engine without bounded AudioUnit calls")
    # patch 0155: an output unit binds the default output device in its constructor; with input streams on it,
    # coreaudiod would ask macOS for the Microphone (an engine with the render gate refuses; one without would ask)
    devices = mac_audio_devices()
    if any(d and i > 0 for _, i, _, d in devices):
        print("SKIP  audioinit: the Mac's default output device has input streams (no output unit may be made)")
        return 0
    if not any(d for _, _, _, d in devices) and RENDER_GATE_MARK not in so:
        print("SKIP  audioinit: the Mac's default output device is unknown and the engine has no render gate")
        return 0
    failures = 0

    def run(exe, args, extra=None, timeout=120):
        env = {k: v for k, v in run_env.items() if k != "VMMATE_CAPTURE"}
        env.update(extra or {})
        t = time.monotonic()
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe", *args], env=env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=timeout)
            out = r.stdout.decode(errors="replace").replace("\r", "")
        except subprocess.TimeoutExpired:
            out = "timeout"
        rounds = [l.split() for l in out.splitlines() if l.startswith("round ") and len(l.split()) == 12]
        # round N isfmt HR MS init HR MS start HR release MS
        rows = [{"isfmt": int(r[3], 16), "isfmt_ms": float(r[4]), "init": int(r[6], 16), "init_ms": float(r[7]),
                 "release_ms": float(r[11])} for r in rounds]
        return out, rows, time.monotonic() - t

    def bounded(rows):
        return all(r["isfmt_ms"] < 3000 and r["init_ms"] < 3000 and r["release_ms"] < 3000 for r in rows)

    invalidated = 0x88890004  # AUDCLNT_E_DEVICE_INVALIDATED
    responsive = True  # CoreAudio opened every unit (the late cases below need a responsive host to time against)
    for exe in variants("audioinit"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("audioinit", exe)
            continue
        locked = screen_locked()
        out, rows, _ = run(exe, ["2"])
        ok = "audioinit done" in out and len(rows) == 2 and bounded(rows) and (
            locked or all(r["init"] == 0 and r["isfmt"] == 0 for r in rows))
        failures += not ok
        responsive = responsive and len(rows) == 2 and all(r["init"] == 0 for r in rows)
        print(f"{'PASS' if ok else 'FAIL'}  audioinit {exe}.exe{' (screen locked)' if locked else ''}: "
              f"{' | '.join(out.split(chr(10)))}")
    if b"VMMATE_AUDIO_TEST_STALL" not in so:
        return failures
    if not responsive:
        print("SKIP  audioinit late paths: CoreAudio did not open units in the plain run")
        return failures
    exe = variants("audioinit")[0]
    if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
        return failures + unbuilt("audioinit late paths", exe)
    # (hook, rounds, gap ms, check of the rounds); the gap lets the 4 s late job return before the next round. While a
    # job is late, GetMixFormat fails too (audioinit then uses the first round's format).
    cases = [
        ("4000,1,p", ["2", "3000"], lambda r: r[0]["isfmt"] == invalidated and 1800 < r[0]["isfmt_ms"] < 3000
         and r[0]["init"] == invalidated and r[0]["init_ms"] < 500 and r[1]["isfmt"] == 0
         and r[1]["init"] == 0 if len(r) == 2 else False),
        ("4000,1,o", ["2", "3000"], lambda r: r[0]["isfmt"] == 0 and r[0]["init"] == invalidated
         and 1800 < r[0]["init_ms"] < 3000 and r[1]["init"] == 0 if len(r) == 2 else False),
        ("4000,1,c", ["2", "3000"], lambda r: r[0]["init"] == 0 and 1800 < r[0]["release_ms"] < 3000
         and r[1]["init"] == 0 if len(r) == 2 else False),
        ("100000000,1,o", ["2", "0"], lambda r: r[0]["init"] == invalidated and 1800 < r[0]["init_ms"] < 3000
         and r[1]["isfmt"] == invalidated and r[1]["init"] == invalidated and r[1]["isfmt_ms"] < 500
         and r[1]["init_ms"] < 500 if len(r) == 2 else False),
    ]
    # every job ends right at its deadline (either side of it, both ownership hand-overs), with freed memory scribbled
    cases.append(("1998", ["8", "2100"], lambda r: len(r) == 8 and bounded(r)))
    for hook, args, check in cases:
        out, rows, secs = run(exe, args, {"VMMATE_AUDIO_TEST_STALL": hook, "MallocScribble": "1",
                                          "MallocGuardEdges": "1"}, timeout=120)
        ok = "audioinit done" in out and check(rows) and secs < 90
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  audioinit late {hook} ({secs:.1f} s): {' | '.join(out.split(chr(10)))}")
    return failures


def sendexit_probe(wine, run_env, drive_c):
    """Patch 0090: completions of pending send remainders outlive their thread (tests/engine/sendexit.c)."""
    failures = 0
    for exe in variants("sendexit"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("sendexit", exe)
            continue
        res = {}
        for mode in ("thread", "race", "teardown", "race", "thread"):
            try:
                r = subprocess.run([wine, f"C:\\{exe}.exe", mode], env=run_env, cwd=drive_c, stdout=subprocess.PIPE,
                                   stderr=subprocess.DEVNULL, timeout=120)
                got, out = r.returncode, r.stdout.decode(errors="replace")
            except subprocess.TimeoutExpired:
                got, out = "timeout", ""
            res.setdefault(mode, []).append((got, out))
        thread_ok = all(g == 0 and "sendexit ok" in o for g, o in res["thread"] + res["race"])
        tear_ok = all(g == 0 and "sendexit teardown" in o for g, o in res["teardown"])
        short = [l.strip() for g, o in res["thread"] + res["race"] for l in o.splitlines() if "SHORT" in l]
        ok = thread_ok and tear_ok
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  sendexit {exe}.exe: thread exits {[g for g, _ in res['thread']]}, "
              f"race exits {[g for g, _ in res['race']]}, "
              f"teardown exit {res['teardown'][0][0]}" + (f"; {short[0]}" if short else ""))
    return failures


def cancelio_probe(wine, run_env, drive_c):
    """Patch 0092: cancels run no user APC; a path through a file is not found as a path (tests/engine/cancelio.c)."""
    failures = 0
    for exe in variants("cancelio"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("cancelio", exe)
            continue
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe"], env=run_env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=120)
            got, out = r.returncode, r.stdout.decode(errors="replace")
        except subprocess.TimeoutExpired:
            got, out = "timeout", ""
        ok = got == 0 and "cancelio ok" in out
        failures += not ok
        bad = [l.strip() for l in out.splitlines() if l.startswith("FAIL")]
        print(f"{'PASS' if ok else 'FAIL'}  cancelio {exe}.exe: exit {got}" + (f"; {bad[0]} (+{len(bad) - 1})" if bad else ""))
    return failures


def npipe_probe(wine, run_env, drive_c):
    """NPIPE (patches-arm64ec 0069): pipes in the in-process ring answer as Wine's server path (tests/engine/npipe.c),
    with the ring (the default) and with VMMATE_NPIPE_INPROC=0; the bench line of each is printed, never checked."""
    failures = 0
    for exe in variants("npipe"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("npipe", exe)
            continue
        for label, extra in (("ring", {}), ("off", {"VMMATE_NPIPE_INPROC": "0"})):
            try:
                r = subprocess.run([wine, f"C:\\{exe}.exe"], env={**run_env, **extra}, cwd=drive_c, stdout=subprocess.PIPE,
                                   stderr=subprocess.DEVNULL, timeout=300)
                got, out = r.returncode, r.stdout.decode(errors="replace")
            except subprocess.TimeoutExpired as e:
                got, out = "timeout", (e.stdout or b"").decode(errors="replace")
                last = [l.strip() for l in out.splitlines() if l.strip()][-3:]
                print(f"      timed out after: {' | '.join(last) or 'no output'}")
            ok = got == 0 and "npipe ok" in out
            failures += not ok
            bad = [l.strip() for l in out.splitlines() if l.startswith("FAIL")]
            bench = next((l.strip().removeprefix("npipe bench ") for l in out.splitlines() if l.startswith("npipe bench")), "no bench line")
            print(f"{'PASS' if ok else 'FAIL'}  npipe {exe}.exe ({label}): exit {got}; {bench}" + (f"; {bad[0]} (+{len(bad) - 1})" if bad else ""))
    return failures


def uhandles_probe(wine, run_env, drive_c):
    """Patch 0110: icon handle pool, kept frees of user handles, GetCursor from shared memory
    (tests/engine/uhandles.c), with the pool and the kept requests on and off."""
    failures = 0
    for exe in variants("uhandles"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("uhandles", exe)
            continue
        for mode, extra in (("on", {}), ("nopool", {"VMMATE_ICON_POOL": "0"}), ("nobatch", {"VMMATE_BATCH": "0"})):
            try:
                r = subprocess.run([wine, f"C:\\{exe}.exe"], env={**run_env, **extra}, cwd=drive_c,
                                   stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=180)
                got, out = r.returncode, r.stdout.decode(errors="replace")
            except subprocess.TimeoutExpired:
                got, out = "timeout", ""
            ok = got == 0 and "uhandles ok" in out
            failures += not ok
            bad = [l.strip() for l in out.splitlines() if l.startswith("FAIL")]
            print(f"{'PASS' if ok else 'FAIL'}  uhandles {exe}.exe {mode:7}: exit {got}" + (f"; {bad[0]} (+{len(bad) - 1})" if bad else ""))
    return failures


def iocpfile_probe(wine, run_env, drive_c, prefix):
    """U4 and cring: overlapped regular-file I/O on a completion port (tests/engine/iocpfile.c) prints
    IOCPFILE PASS with the defaults, with VMMATE_NT_OFF=io_post and with VMMATE_NT_OFF=cring (the wineserver is
    restarted before each mode: cring's server side reads the wineserver's environment). io.post_local counts U4's
    in-process posts: > 0 by default, 0 with either switch off (k4-file-io.md U4: cring off turns U4 off)."""
    import ntfiles  # noqa: PLC0415 - scripts/ntfiles.py
    failures = 0
    ws = wine.replace("bin/wine", "bin/wineserver")
    off = run_env.get("VMMATE_NT_OFF", "")
    for exe in variants("iocpfile"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("iocpfile", exe)
            continue
        for mode, sw in (("default", ""), ("io_post-off", "io_post"), ("cring-off", "cring")):
            stats_dir = os.path.join(prefix, f"iocp-{exe}-{mode}")
            shutil.rmtree(stats_dir, ignore_errors=True)
            env = {**run_env, "VMMATE_NT_STATS": stats_dir}
            if sw:
                env["VMMATE_NT_OFF"] = ",".join(x for x in (off, sw) if x)
            stuck, got, out = [], "not run", ""
            try:
                subprocess.run([ws, "-w"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=120)
            except subprocess.TimeoutExpired:
                stuck.append("wineserver -w timed out after 120 s before the run")
            if not stuck:
                try:
                    r = subprocess.run([wine, f"C:\\{exe}.exe"], env=env, cwd=drive_c, stdout=subprocess.PIPE,
                                       stderr=subprocess.DEVNULL, timeout=240)
                    got, out = r.returncode, r.stdout.decode(errors="replace").replace("\r", "")
                except subprocess.TimeoutExpired:
                    got = "timeout"
                try:
                    subprocess.run([ws, "-w"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=120)
                except subprocess.TimeoutExpired:
                    stuck.append("wineserver -w timed out after 120 s after the run")
            posts = {}
            for f in ntfiles.stats_files([stats_dir]):
                try:
                    rec = ntfiles.read_stats(f)
                except (OSError, ValueError) as e:
                    print(f"      {f}: {e}")
                    continue
                for ident, row in rec["counts"].items():
                    name = ntfiles.name_of(rec, ident)
                    if name.startswith(("io.post_", "io.bind_dup", "io.pool_take")):
                        posts[name] = posts.get(name, 0) + row[0]
            local = posts.get("io.post_local", 0)
            lines = out.strip().splitlines()
            ok = got == 0 and bool(lines) and lines[-1].strip() == "IOCPFILE PASS" and not stuck
            counted = local > 0 if mode == "default" else local == 0
            failures += not (ok and counted)
            bad = [l.strip() for l in lines if l.startswith(("FAIL", "WARN"))]
            info = "; ".join(l.strip()[len("iocpfile info "):] for l in lines if l.startswith("iocpfile info"))
            print(f"{'PASS' if ok and counted else 'FAIL'}  iocpfile {exe}.exe {mode:11}: exit {got}, "
                  f"{lines[-1].strip() if lines else 'no output'}; counters "
                  f"{', '.join(f'{k} {v}' for k, v in sorted(posts.items())) or 'none'}"
                  + ("" if counted else f" (io.post_local {local}, want {'> 0' if mode == 'default' else '0'})")
                  + (f"; {bad[0]} (+{len(bad) - 1})" if bad else "") + "".join(f"; {s}" for s in stuck))
            print(f"      {exe} {mode}: {info}")
    return failures


def kapcstress_probe(wine, run_env, drive_c, prefix):
    """K6e: system APCs (another process mapping views and allocating memory in this one) reach busy threads by
    SIGUSR1; they must never run on top of host library code the signal interrupted (tests/engine/kapcstress.c).
    Runs with WINEDEBUG=+syscall and the request log (<prefix>/.vmmate-reqlog), as the census does: every
    system call then formats with snprintf, the window the old engine crashed in."""
    failures = 0
    secs = os.environ.get("VMMATE_KAPCSTRESS_SECS", "15")
    reqlog = os.path.join(prefix, ".vmmate-reqlog")
    made = not os.path.isdir(reqlog)
    os.makedirs(reqlog, exist_ok=True)
    env = {**run_env, "WINEDEBUG": "+syscall"}
    try:
        for exe in variants("kapcstress"):
            if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
                failures += unbuilt("kapcstress", exe)
                continue
            try:
                r = subprocess.run([wine, f"C:\\{exe}.exe", secs, "3"], env=env, cwd=drive_c, stdout=subprocess.PIPE,
                                   stderr=subprocess.DEVNULL, timeout=int(secs) + 120)
                got, out = r.returncode, r.stdout.decode(errors="replace").strip().splitlines()
            except subprocess.TimeoutExpired:
                got, out = "timeout", []
            ok = got == 0 and bool(out) and out[-1].startswith("kapcstress ok")
            failures += not ok
            print(f"{'PASS' if ok else 'FAIL'}  kapcstress {exe}.exe: exit {got}; {out[-1].strip() if out else ''}")
    finally:
        if made:
            shutil.rmtree(reqlog, ignore_errors=True)
    return failures


def kapcinject_probe(wine, run_env, drive_c):
    """K6f: remote calls on a suspended target (VirtualAllocEx, WriteProcessMemory, VirtualProtectEx, a mapped
    view, DuplicateHandle, CreateRemoteThread) are answered before ResumeThread, also when the target's only
    thread was suspended inside host library code (tests/engine/kapcinject.c, 10 s)."""
    failures = 0
    for exe in variants("kapcinject"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("kapcinject", exe)
            continue
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe", "10"], env=run_env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=150)
            got, out = r.returncode, r.stdout.decode(errors="replace").strip().splitlines()
        except subprocess.TimeoutExpired:
            got, out = "timeout", []
        ok = got == 0 and bool(out) and out[-1].startswith("kapcinject ok")
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  kapcinject {exe}.exe: exit {got}; {out[-1].strip() if out else ''}")
    return failures


def kapcunix_probe(wine, run_env, drive_c):
    """K6h: a thread that deferred its system APCs and went back into a long unix-library wait must not hold up
    another process's remote calls (tests/engine/kapcunix.c, 8 s each): Wine's in-place path, then
    VMMATE_NT_KAPC=all (every deferral, no poll: the wait stands for a unix library's). K6i: each also with a
    real unix-library wait first (`midi`: mmdevapi's MIDI notify thread in winecoreaudio.so's pthread_cond_wait);
    every remote call within 1 s."""
    failures = 0
    for exe in variants("kapcunix"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("kapcunix", exe)
            continue
        for mode, midi in (("", ""), ("all", ""), ("", "midi"), ("all", "midi")):
            env = {**run_env, "VMMATE_NT_KAPC": mode} if mode else run_env
            try:
                r = subprocess.run([wine, f"C:\\{exe}.exe", "8", *([midi] if midi else [])], env=env, cwd=drive_c, stdout=subprocess.PIPE,
                                   stderr=subprocess.DEVNULL, timeout=120)
                got, out = r.returncode, r.stdout.decode(errors="replace").strip().splitlines()
            except subprocess.TimeoutExpired:
                got, out = "timeout", []
            ok = got == 0 and bool(out) and out[-1].startswith("kapcunix ok")
            failures += not ok
            print(f"{'PASS' if ok else 'FAIL'}  kapcunix {exe}.exe{' (KAPC=all)' if mode else ''}{' midi' if midi else ''}: exit {got}; "
                  f"{out[-1].strip() if out else ''}")
        # K6k: a process-wide system APC parked on a deferring thread survives that thread's termination
        # (KAPC=all: every child thread defers; it must have been parked, else the run proves nothing)
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe", "exitpark"], env={**run_env, "VMMATE_NT_KAPC": "all"},
                               cwd=drive_c, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=120)
            got, out = r.returncode, r.stdout.decode(errors="replace").strip().splitlines()
        except subprocess.TimeoutExpired:
            got, out = "timeout", []
        ok = got == 0 and bool(out) and out[-1].startswith("kapcunix ok: exitpark (parked")
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  kapcunix {exe}.exe exitpark (KAPC=all): exit {got}; "
              f"{out[-1].strip() if out else ''}")
    return failures


def dirapc_probe(wine, run_env, drive_c):
    """vmmate patch 0128: a system APC (a view mapped in by the parent) reaching NtClose while the thread
    lists its own directory under dir_mutex (tests/engine/dirapc.c); the old engine deadlocked. Runs in
    both states: default (listing cache off by default: the re-entry is not exercised) and file_inproc
    (VMMATE_NT_ON=file_inproc, which turns the listing cache on so the re-entry runs)."""
    failures = 0
    for exe in variants("dirapc"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("dirapc", exe)
            continue
        for mode, extra in (("default", {}), ("file_inproc", file_inproc(run_env))):
            try:
                r = subprocess.run([wine, f"C:\\{exe}.exe", "3000"], env={**run_env, **extra}, cwd=drive_c,
                                   stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=150)
                got, out = r.returncode, r.stdout.decode(errors="replace")
            except subprocess.TimeoutExpired:
                got, out = "timeout", ""
            ok = got == 0 and "dirapc ok" in out
            failures += not ok
            tail = out.strip().splitlines()[-1] if out.strip() else ""
            note = "; listing cache off by default: the re-entry is not exercised" if mode == "default" else ""
            print(f"{'PASS' if ok else 'FAIL'}  dirapc {exe}.exe {mode}: exit {got}; {tail}{note}")
    return failures


def wmtrims_probe(wine, run_env, drive_c):
    """vmmate patch 0129: RegisterClassEx of an existing class and GetLayeredWindowAttributes of a window
    that is not layered, refused without the wineserver (tests/engine/wmtrims.c)."""
    failures = 0
    for exe in variants("wmtrims"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("wmtrims", exe)
            continue
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe"], env=run_env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=120)
            got, out = r.returncode, r.stdout.decode(errors="replace")
        except subprocess.TimeoutExpired:
            got, out = "timeout", ""
        ok = got == 0 and "wmtrims ok" in out
        failures += not ok
        bad = [l.strip() for l in out.splitlines() if l.startswith("FAIL")]
        print(f"{'PASS' if ok else 'FAIL'}  wmtrims {exe}.exe: exit {got}" + (f"; {bad[0]} (+{len(bad) - 1})" if bad else ""))
    return failures


def winlist_probe(wine, run_env, drive_c):
    """Engine patch 0259: window list requests naming a window that
    is not in its parent's Z order yet (in WM_NCCREATE) are answered, not spun on by the wineserver
    (tests/engine/winlist.c). A broken engine never answers: its environment's wineserver is stopped."""
    failures = 0
    ws = wine.replace("bin/wine", "bin/wineserver")
    for exe in variants("winlist"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("winlist", exe)
            continue
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe"], env=run_env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=60)
            got, out = r.returncode, r.stdout.decode(errors="replace")
        except subprocess.TimeoutExpired:
            got, out = "timeout (the wineserver spins)", ""
            subprocess.run([ws, "-k"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=60)
        ok = got == 0 and "winlist ok" in out
        failures += not ok
        bad = [l.strip() for l in out.splitlines() if l.startswith("FAIL")]
        print(f"{'PASS' if ok else 'FAIL'}  winlist {exe}.exe: exit {got}" + (f"; {bad[0]} (+{len(bad) - 1})" if bad else ""))
    return failures


def uhfull_probe(wine, run_env, drive_c):
    """Engine patch arm64ec 0063: a full USER handle table fails the allocation
    (ERROR_NOT_ENOUGH_MEMORY) and the wineserver survives it (tests/engine/uhfull.c). A broken engine's
    wineserver dies at the first failing CreateWindowEx: the probe exits non-zero."""
    failures = 0
    ws = wine.replace("bin/wine", "bin/wineserver")
    for exe in variants("uhfull"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("uhfull", exe)
            continue
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe"], env=run_env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=180)
            got, out = r.returncode, r.stdout.decode(errors="replace")
        except subprocess.TimeoutExpired:
            got, out = "timeout", ""
            subprocess.run([ws, "-k"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=60)
        ok = got == 0 and "uhfull ok" in out
        failures += not ok
        bad = [l.strip() for l in out.splitlines() if l.startswith("FAIL")]
        print(f"{'PASS' if ok else 'FAIL'}  uhfull {exe}.exe: exit {got}" + (f"; {bad[0]} (+{len(bad) - 1})" if bad else ""))
    return failures


SIGNAL_SKIPPED = "*signal skipped, process exiting*"


def exitsignal_present(wine):
    """The wineserver must hold the debug line of patch arm64ec/0097. This shows that the patch is built in, not that
    a signal was skipped: that depends on when a process ends, so no case here can force it."""
    with open(wine.replace("bin/wine", "bin/wineserver"), "rb") as fh:
        found = SIGNAL_SKIPPED.encode() in fh.read()
    if not found:
        return lacks("exitsignal patch: arm64ec/0097 is not in this wineserver")
    print("PASS  exitsignal patch: arm64ec/0097 is in this wineserver")
    return 0


def exitsignal_probe(wine, run_env, drive_c):
    """Avoid signalling a process that is exiting (tests/engine/exitsignal.c): exit codes, TerminateProcess
    on busy, suspended, self and debugged children, overlapped I/O during ExitProcess detach, ExitThread while
    sibling threads keep running, and SuspendThread/ResumeThread on a live child. These cases only guard
    against regressions; exitsignal_present fails when the patch is missing."""
    failures = exitsignal_present(wine)
    ws = wine.replace("bin/wine", "bin/wineserver")
    for exe in variants("exitsignal"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("exitsignal", exe)
            continue
        so, se = os.path.join(drive_c, f"{exe}.out"), os.path.join(drive_c, f"{exe}.err")
        with open(so, "w") as fo, open(se, "w") as fe:
            try:
                got = subprocess.run([wine, f"C:\\{exe}.exe"], env=run_env, cwd=drive_c,
                                     stdout=fo, stderr=fe, timeout=120).returncode
            except subprocess.TimeoutExpired:
                got = "timeout"
        lines = open(so, errors="replace").read().replace("\r", "").strip().splitlines()
        bad = [ln for ln in lines if " FAIL " in ln]
        for ln in bad[:20]:
            print(f"FAIL  exitsignal {exe}.exe: {ln}")
        summary = lines[-1] if lines else "no output"
        m = re.fullmatch(r"exitsignal cases (\d+) ok (\d+)", summary)
        if got == "timeout":
            subprocess.run([ws, "-k"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=60)
            settled = False
        else:
            try:
                subprocess.run([ws, "-w"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=60)
                settled = True
            except subprocess.TimeoutExpired:
                subprocess.run([ws, "-k"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=60)
                settled = False
        ok = (got == 0 and settled and not bad and m is not None
              and int(m.group(1)) > 0 and m.group(1) == m.group(2))
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  exitsignal {exe}.exe: exit {got}, {summary}; settled {settled}")
    return failures


def exitstress_probe(wine, run_env, drive_c):
    """Patch 0068 (early K6): ExitProcess while threads wait everywhere and others call ExitThread must
    end every child with its exit code, leave no process behind and write no crash report."""
    failures = 0
    ws = wine.replace("bin/wine", "bin/wineserver")
    runs = os.environ.get("VMMATE_EXITSTRESS_RUNS", "100")
    only = os.environ.get("VMMATE_EXITSTRESS_ONLY")
    # VMMATE_EXIT_PARK=0 (threads killed by ExitProcess unwind as before 0068) passes through for comparisons
    park = {k: os.environ[k] for k in ("VMMATE_EXIT_PARK",) if k in os.environ}
    for exe in variants("exitstress"):
        if only and exe not in only.split(","):
            continue
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("exitstress", exe)
            continue
        before = crash_reports()
        t0 = time.time()
        # output to files: a child left behind must not hold a pipe this script reads to its end
        so, se = os.path.join(drive_c, f"{exe}.out"), os.path.join(drive_c, f"{exe}.err")
        with open(so, "w") as fo, open(se, "w") as fe:
            try:
                got = subprocess.run([wine, f"C:\\{exe}.exe", runs], env={**run_env, **park}, cwd=drive_c,
                                     stdout=fo, stderr=fe, timeout=60 + 30 * int(runs)).returncode
            except subprocess.TimeoutExpired:
                got = "timeout"
        out = open(so, errors="replace").read().strip()
        for ln in open(se, errors="replace").read().splitlines():
            if ln.startswith("run "):
                print(f"      {exe}: {ln}", flush=True)
        try:
            subprocess.run([ws, "-w"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=120)
            settled = True
        except subprocess.TimeoutExpired:
            subprocess.run([ws, "-k"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=60)
            settled = False
        time.sleep(3)  # ReportCrash writes a moment after the process died
        new = [f for f, m in crash_reports().items() if f not in before and m >= t0 - 1]
        ours = [f for f in new if our_crash(f)]
        ok = got == 0 and settled and not ours
        # (the i386 side's rare ExitProcess stall, 1 child in 75-250 with the emulator of
        # K3's 0068 build, is gone with lane B's emulator from 7b6e770 on: 0 in 3,600 children;
        # no known-open allowance any more.)
        known = False
        failures += not ok and not known
        tag = "PASS" if ok else "XFAIL" if known else "FAIL"
        print(f"{tag:5} exitstress {exe}.exe: exit {got}, {out}; processes settled {settled}; "
              f"new crash reports {len(ours)}" + (f" {ours[:4]}" if ours else "") + f" ({time.time() - t0:.0f} s)")
    return failures


def x87cw_probe(wine, run_env, drive_c):
    """x86 emulator lane (x86-emulator.md 10.18): GetThreadContext from another thread reports
    the x87 control word a running x86 thread set with FLDCW (x64: the emulator's per-thread
    word through the ARM64EC CPU area; i386: wow64's context)."""
    failures = 0
    for exe in variants("x87cw"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("x87cw", exe)
            continue
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe"], env=run_env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=120)
            got, out = r.returncode, r.stdout.decode(errors="replace").strip().splitlines()
        except subprocess.TimeoutExpired:
            got, out = "timeout", []
        ok = got == 0
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  x87cw {exe}.exe: exit {got}, {out[-1] if out else ''}")
    return failures


def x87mf_probe(wine, run_env, drive_c):
    """Wukong's c000008f at Mono's Math.Sqrt: x87 exceptions reach a program only when its control
    word unmasks them, also after an exception the thread continued from and after Get/SetThreadContext
    (tests/engine/x87_mf.c), x64 and i386, with the default VMMATE_X86_FP_EXCEPTIONS (on). Each side exits 0 and
    ends with "X87MF <arch>: N passed, 0 failed"; a side not built (native arm64) is skipped."""
    failures = 0
    for exe in variants("x87mf") + variants("x87uw"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            if not (ARCH == "arm64" and exe in ("x87mf", "x87uw")):
                failures += unbuilt("x87mf", exe)
            continue
        arch = "i386" if exe.endswith("32") else "x64"
        tag = "X87UW" if exe.startswith("x87uw") else "X87MF"
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe"], env=run_env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=120)
            got, out = r.returncode, r.stdout.decode(errors="replace").replace("\r", "").strip().splitlines()
        except subprocess.TimeoutExpired:
            got, out = "timeout", []
        for ln in [ln for ln in out if ln.startswith(("FAIL", "INFO"))][:20]:
            print(f"{ln[:4]}  x87mf {exe}.exe: {ln}")
        summary = out[-1] if out else "no output"
        ok = got == 0 and re.fullmatch(rf"{tag} {arch}: \d+ passed, 0 failed", summary) is not None
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  x87mf {exe}.exe: exit {got}, {summary}")
    return failures


FPX_ALLOWED_DE_FAIL = "FAIL unmasked3.sse.denormal.mxcsr_sticky_flags got 0x0 want 0x2"


def fpx_probe(wine, run_env, drive_c):
    """X86-ABI-3 (audit D4 M6): unmasked x86 floating-point exceptions (#XM from SSE, #MF from x87) as a
    Windows program sees them (tests/engine/fpx_engine.c), x64 and i386, run with VMMATE_X86_FP_EXCEPTIONS=1
    (with the switch off they are not delivered, by design: no off run). Each side runs twice:
    - default: MXCSR.DE is a documented approximation of generated code (Config::exact_de,
      crates/vmmate-x86/src/jit/mod.rs), so exactly the line
      "FAIL unmasked3.sse.denormal.mxcsr_sticky_flags got 0x0 want 0x2" is printed as XFAIL and any other failure
      or XDIFF is FAIL;
    - VMMATE_X86_EXACT_DE=1: everything must pass, no FAIL or XDIFF allowed (exit 0 and
      "FPX-ENGINE <arch>: N passed, 0 failed, 0 expected to differ").
    The native arm64 side is not built by design and stays silent; any other missing side fails."""
    failures = 0
    base_env = {**run_env, "VMMATE_X86_FP_EXCEPTIONS": "1"}
    base_env.pop("VMMATE_X86_EXACT_DE", None)
    for exe in variants("fpx"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            if not (ARCH == "arm64" and exe == "fpx"):
                failures += unbuilt("fpx", exe)
            continue
        arch = "i386" if exe.endswith("32") else "x64"
        for label, exact_de in (("default", False), ("exact_de", True)):
            env = {**base_env, "VMMATE_X86_EXACT_DE": "1"} if exact_de else base_env
            try:
                r = subprocess.run([wine, f"C:\\{exe}.exe"], env=env, cwd=drive_c, stdout=subprocess.PIPE,
                                   stderr=subprocess.DEVNULL, timeout=120)
                got, out = r.returncode, r.stdout.decode(errors="replace").replace("\r", "").strip().splitlines()
            except subprocess.TimeoutExpired:
                got, out = "timeout", []
            raw_bad = [ln for ln in out if ln.startswith(("FAIL", "XDIFF"))]
            xfails = [ln for ln in raw_bad if not exact_de and ln == FPX_ALLOWED_DE_FAIL]
            bad = [ln for ln in raw_bad if exact_de or ln != FPX_ALLOWED_DE_FAIL]
            for ln in xfails:
                print(f"XFAIL fpx {exe}.exe ({label}): {ln}")
            for ln in bad[:20]:
                print(f"FAIL  fpx {exe}.exe ({label}): {ln}")
            summary = out[-1] if out else "no output"
            want_fail = len(xfails)
            want_rc = 1 if want_fail else 0
            ok = (got == want_rc and not bad and len(xfails) <= 1
                  and re.fullmatch(rf"FPX-ENGINE {arch}: \d+ passed, {want_fail} failed, 0 expected to differ",
                                   summary) is not None)
            failures += not ok
            print(f"{'PASS' if ok else 'FAIL'}  fpx {exe}.exe ({label}): exit {got}, {summary}")
    return failures


def livectx_probe(wine, run_env, drive_c):
    """x86 emulator lane (x86-emulator.md 10.20): Get/SetThreadContext on a running x86 thread
    (no SuspendThread, as ntdll:exception test_set_live_context) report the IP just set, never a
    host address of the emulator, and the thread ends normally after."""
    failures = 0
    for exe in variants("livectx"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("livectx", exe)
            continue
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe"], env=run_env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=120)
            got, out = r.returncode, r.stdout.decode(errors="replace").strip().splitlines()
        except subprocess.TimeoutExpired:
            got, out = "timeout", []
        ok = got == 0
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  livectx {exe}.exe: exit {got}, {out[-1] if out else ''}")
    return failures


def suspstart_probe(wine, run_env, drive_c):
    """Engine patch 0156, games-steam.md finding 1: every parent side starts every child side suspended, round-trips its
    context and resumes it (see the module doc); each parent prints one line per case."""
    failures = 0
    for exe in variants("suspstart"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("suspstart", exe)
            continue
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe"], env=run_env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=600)
            got, out = r.returncode, r.stdout.decode(errors="replace").replace("\r", "").strip().splitlines()
        except subprocess.TimeoutExpired:
            got, out = "timeout", []
        for ln in out:
            if ln.startswith(("PASS", "FAIL", "SKIP", "XPASS", "XFAIL")):
                tag, _, rest = ln.partition(" ")
                print(f"{tag:5} suspstart {exe}.exe: {rest.strip()}")
        ok = got == 0
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  suspstart {exe}.exe: exit {got}, {out[-1] if out else 'no output'}")
    return failures


def lowimage_probe(wine, run_env, drive_c):
    """K7e (docs/designs/k7e-two-stage-loader.md): lowimagex64.exe, linked at 0x100000000 without
    relocations, runs at its base with VMMATE_NT_ON=low_image (stage-2 loader, 8 GB page zero); the
    run without the switch is reported (INFO), not counted: stage 1 cannot place it."""
    if not os.path.exists(os.path.join(drive_c, "lowimagex64.exe")):
        return unbuilt("lowimage", "lowimagex64")
    failures = 0
    for label, on in (("on", True), ("off", False)):
        env = dict(run_env)
        others = [v for v in env.get("VMMATE_NT_ON", "").split(",") if v.strip() and v.strip() != "low_image"]
        if on:
            others.append("low_image")
        if others:
            env["VMMATE_NT_ON"] = ",".join(others)
        else:
            env.pop("VMMATE_NT_ON", None)
        try:
            r = subprocess.run([wine, "C:\\lowimagex64.exe"], env=env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=120)
            got, out = r.returncode, r.stdout.decode(errors="replace").replace("\r", "").strip()
        except subprocess.TimeoutExpired:
            got, out = "timeout", ""
        ok = got == 0 and "base 0000000100000000" in out
        if on:
            failures += not ok
            print(f"{'PASS' if ok else 'FAIL'}  lowimage lowimagex64.exe switch on: exit {got}, {out or 'no output'}")
        else:
            print(f"INFO  lowimage lowimagex64.exe switch off: exit {got}, {out or 'no output'}")
    return failures


def fpcunwind_probe(wine, run_env, drive_c):
    """Lane ecunwind (patches-arm64ec 0027): a Free Pascal local unwind (tests/engine/fpcunwind.c) keeps the
    target frame, which lies inside the unwinder's CONTEXT buffer, intact (PeaZip 11.4). An
    intermediate frame's unwind handler that writes into those bytes keeps its write."""
    failures = 0
    for exe in (("fpcunwindx64",) if ARCH == "arm64" else ("fpcunwind",)):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("fpcunwind", exe)
            continue
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe"], env=run_env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=120)
            got, out = r.returncode, r.stdout.decode(errors="replace").replace("\r", "").strip().splitlines()
        except subprocess.TimeoutExpired:
            got, out = "timeout", []
        ok = got == 0 and "fpcunwind: OK" in out
        if exe == "fpcunwind" and "fpcunwind: case 1 OK, case 2 FAIL" in out:
            # x86_64 Wine (Rosetta baselines, frozen) copies the whole context back after each frame: case 2
            # (patches-arm64ec 0028) is ARM64EC only
            ok = True
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  fpcunwind {exe}.exe: exit {got}, {'; '.join(out[:2]) if out else 'no output'}")
    return failures


def lifestall_probe(wine, run_env, drive_c):
    """K8a: a TerminateThread victim slow to end (stalled 2 s in abort_thread) does not hold later thread
    creates: lifebench term, 2 rounds (200 victims), within 60 s."""
    failures = 0
    for exe in variants("lifebench"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("lifestall", exe)
            continue
        env = dict(run_env, VMMATE_TEST_ABORT_STALL_MS="2000")
        t0 = time.time()
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe", "2", "term"], env=env, cwd=drive_c, capture_output=True,
                               text=True, errors="replace", timeout=180)
            got, out = r.returncode, r.stdout.splitlines()
        except subprocess.TimeoutExpired:
            got, out = "timeout", []
        took = time.time() - t0
        bad = [ln for ln in out if "check failed" in ln][:3]
        ok = got == 0 and took < 60
        # a thread whose start address is 1, killed before it ran: the main thread's ExitThread ends the process
        t1 = time.time()
        try:
            got2 = subprocess.run([wine, f"C:\\{exe}.exe", "badstart"], env=run_env, cwd=drive_c, capture_output=True,
                                  text=True, errors="replace", timeout=60).returncode
        except subprocess.TimeoutExpired:
            got2 = "timeout (process never ended)"
        ok = ok and got2 == 0
        took = f"{took:.1f} s (limit 60); badstart exit {got2} in {time.time() - t1:.1f} s"
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  lifestall {exe}.exe: exit {got}, {took}" +
              (f", {bad}" if bad else ""))
    return failures


def lifeterm_plan(run_env):
    """lifeterm's tests, run env and whether lifetime is on (the kill-safety tests need it)."""
    tests = "thread,term,heldseq,heldx"
    on = "lifetime" not in re.split(r"[, ]+", run_env.get("VMMATE_NT_OFF", ""))
    if not on:
        return tests, run_env, on
    # K9: with VMMATE_DEBUG_KILL=1 ntdll reports a thread that ended inside its unix locks
    # ("thread ended holding") and a lock that stayed held after it ("lock left held", not repairable).
    # The second fails the probe. The first is by design when a victim is in a request inside a
    # signal-blocked section (server_enter_uninterrupted_section) at its kill: the server's hang-up ends
    # it there and its repairable locks are released (termnow aarch64: ~16 % of its kills); it is counted.
    # rustkill: vmmate-nt sleeps 100 us under its dispatcher lock in each NtSetEvent, so most
    # of rustkill's kills land inside it (a run env that sets the sleep keeps its own value)
    env = {"VMMATE_TEST_LOCK_SLEEP_US": "100", **run_env, "VMMATE_DEBUG_KILL": "1"}
    return tests + ",termnow,flkill,exitlock,wwkill,rustkill", env, on


def lifeterm_probe(wine, run_env, drive_c):
    """K8a (docs/designs/k8a-lifetime.md): lifebench's thread and term tests with every result checked, no
    nested fault on a signal stack, and no host thread left behind by a thread killed before it started."""
    failures = 0
    for exe in variants("lifebench"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("lifeterm", exe)
            continue
        rounds = os.environ.get("VMMATE_LIFETERM_ROUNDS", "40")
        # K8e: the kill-safety tests (termnow, flkill, exitlock, wwkill, rustkill) need lifetime (default on,
        # VMMATE_NT_OFF=lifetime turns it off); off is Wine's behaviour again (a kill inside ntdll's unix locks
        # leaves them held, ref1 hangs there too)
        tests, env, on = lifeterm_plan(run_env)
        se = os.path.join(drive_c, f"{exe}.lifeterm.err")
        threads, out, got = None, [], "timeout"
        with open(se, "w") as fe:
            p = subprocess.Popen([wine, f"C:\\{exe}.exe", rounds, tests, "hold"], env=env, cwd=drive_c,
                                 stdout=subprocess.PIPE, stderr=fe, text=True, errors="replace")
            deadline = time.time() + 600
            # K9: a hung run writes nothing, so the line loop below never reaches its deadline check: kill it then
            # (a lifeterm x64 run waited 15 min in a PE lock left by a killed victim). K9b: a hung
            # grandchild (termnow1, exitlock's children) keeps the pipe open after the kill, so the watchdog also
            # stops this probe's own prefix (wineserver -k with its WINEPREFIX only): every writer of the pipe ends,
            # the line loop reads EOF, and the pipe is closed below (not from this thread: the reader holds its lock)
            dogged = threading.Event()

            def watchdog():
                dogged.set()
                p.kill()
                try:
                    # (k9b review: the whole run env, so it reaches this run's server: same prefix, engine, switches)
                    subprocess.run([wine.replace("bin/wine", "bin/wineserver"), "-k"], env={**run_env}, timeout=60)
                except (subprocess.TimeoutExpired, OSError):
                    pass

            dog = threading.Timer(600, watchdog)
            dog.daemon = True
            dog.start()
            try:
                for ln in p.stdout:
                    out.append(ln.rstrip())
                    if ln.startswith("lifebench hold"):
                        # the process holds 5 s: count its host threads (ps -M lists one line per thread)
                        ps = subprocess.run(["ps", "-axo", "pid=,command="], capture_output=True, text=True).stdout
                        pids = [ln2.split()[0] for ln2 in ps.splitlines()
                                if ln2.split(None, 1)[1:] and ln2.split(None, 1)[1].startswith(f"C:\\{exe}.exe {rounds} {tests} hold")]
                        if pids:
                            m = subprocess.run(["ps", "-M", "-p", pids[0]], capture_output=True, text=True).stdout
                            threads = max(0, len(m.splitlines()) - 1)
                    if time.time() > deadline:
                        break
                got = p.wait(timeout=max(1, deadline - time.time()))
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait()
            finally:
                dog.cancel()
                p.stdout.close()
            if dogged.is_set():
                got = "timeout"  # (killed by the watchdog)
                p.wait(timeout=60)
        errlines = open(se, errors="replace").read().splitlines()
        nested = sum("nested exception on signal stack" in ln for ln in errlines)
        held = sum("thread ended holding" in ln for ln in errlines) if on else 0
        left = sum("lock left held" in ln for ln in errlines) if on else 0
        bad = [ln for ln in out if "check failed" in ln][:3]
        ok = got == 0 and nested == 0 and left == 0 and threads is not None and threads <= 30
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  lifeterm {exe}.exe: exit {got}, host threads after the loop {threads}, "
              f"nested faults {nested}" + (f", ended holding {held} (released), locks left held {left}" if on else "") + (f", {bad}" if bad else "") +
              "".join(f"; {ln.split(None, 1)[1]}" for ln in out if ln.startswith("lifebench t")))
    return failures


def apcinit_probe(wine, run_env, drive_c):
    """x86 emulator lane (x86-emulator.md 10.21): another process maps sections into children
    while their emulators set up (system APCs run from SIGUSR1 on top of the emulator's host
    runtime): no child dies (a malloc re-entered from the handler aborted it) and no map hangs."""
    failures = 0
    for exe in variants("apcinit"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("apcinit", exe)
            continue
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe", "60"], env=run_env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=600)
            got, out = r.returncode, r.stdout.decode(errors="replace").strip().splitlines()
        except subprocess.TimeoutExpired:
            got, out = "timeout", []
        ok = got == 0
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  apcinit {exe}.exe: exit {got}, {out[-1] if out else ''}")
    return failures


def x64_smc_probe(wine, run_env, drive_c):
    """The x86 emulator's self-modifying-code tracking (tests/engine/x64_smc.c; emu-11, emu-12): every case
    line says "ok" and each side exits 0. The x64 and i386 sides start the native x64_smc.exe as the other
    process of the remote-commit case (skipped, not failed, when it is missing)."""
    failures = 0
    for exe in variants("x64_smc"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("x64_smc", exe)
            continue
        try:
            r = subprocess.run([wine, f"C:\\{exe}.exe"], env=run_env, cwd=drive_c, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=300)
            got, out = r.returncode, r.stdout.decode(errors="replace").replace("\r", "").strip().splitlines()
        except subprocess.TimeoutExpired:
            got, out = "timeout", []
        bad = [ln for ln in out if ln.endswith("FAILED") and not ln.startswith("x64 smc:")]
        for ln in bad:
            print(f"FAIL  x64_smc {exe}.exe: {ln}")
        ok = got == 0 and not bad and bool(out) and out[-1].startswith("x64 smc: OK")
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  x64_smc {exe}.exe: exit {got}, {len(out)} lines, {out[-1] if out else 'no output'}")
    return failures


def faultrules_probe(wine, run_env, drive_c):
    """Own runtime K6 (engine patch arm64ec/0014): faultrules.exe's result lines must be identical with Wine's
    fault rules, vmmate-nt's (VMMATE_NT_FAULT=1) and verify mode, which must log no mismatch. Prints
    each mode's "time" lines (ns per fault round trip)."""
    failures = 0
    ws = wine.replace("bin/wine", "bin/wineserver")
    iters = os.environ.get("VMMATE_FAULTRULES_ITERS", "2000")
    for exe in variants("faultrules"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("faultrules", exe)
            continue
        outs = {}
        for mode, extra in (("wine", {"VMMATE_NT_FAULT": "0"}), ("rust", {"VMMATE_NT_FAULT": "1"}),
                            ("verify", {"VMMATE_NT_FAULT": "verify"})):
            res = os.path.join(drive_c, f"fr-{exe}-{mode}.txt")
            try:
                r = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\fr-{exe}-{mode}.txt", iters],
                                   env={**run_env, "WINEDEBUG": "-all", **extra}, cwd=drive_c,
                                   capture_output=True, timeout=600)
                got, out, err = r.returncode, r.stdout.decode(errors="replace"), r.stderr.decode(errors="replace")
            except subprocess.TimeoutExpired:
                got, out, err = "timeout", "", ""
            subprocess.run([ws, "-w"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=120)
            text = open(res, errors="replace").read() if os.path.exists(res) else ""
            outs[mode] = (got, text, err)
            times = " ".join(f"{m.group(1)} {m.group(2)}" for m in re.finditer(r"time (\w+) ([\d.]+)", out))
            print(f"INFO  faultrules {exe}.exe {mode}: exit {got}, ns per iteration: {times}")
        ref = outs["wine"][1]
        for mode, (got, text, err) in outs.items():
            oks = sum(1 for line in text.splitlines() if line.startswith("ok "))
            ok = got == 0 and text == ref and "FAIL" not in text and oks >= 7
            failures += not ok
            print(f"{'PASS' if ok else 'FAIL'}  faultrules {exe}.exe {mode}: exit {got}, {oks} checks" +
                  ("" if text == ref else ", result lines differ from Wine's rules") +
                  "".join(f"\n      {line}" for line in text.splitlines() if not line.startswith("ok ")))
        mism = [line for line in outs["verify"][2].splitlines() if "fault rule mismatch" in line]
        failures += bool(mism)
        print(f"{'PASS' if not mism else 'FAIL'}  faultrules {exe}.exe verify: {len(mism)} mismatches" +
              "".join(f"\n      {line}" for line in mism[:5]))
    return failures


def k3sync_probe(wine, run_env, drive_c, prefix):
    """Patch 0064 (own runtime K3): k3sync.exe's result lines must be identical with vmmate-nt's
    in-process sync objects (default), without them (VMMATE_NT_SYNC=0: Wine's objects, K3's waits
    and sleeps), without K2's local handle table (VMMATE_NT_OFF=local_handles: no local objects) and
    with every call on Wine (VMMATE_NT=0); the counters must show that K3 created
    the objects and served the waits in the first mode and nothing in the last. Prints each mode's
    benchmark lines (VMMATE_K3SYNC_ITERS, default 20000), 64-bit and WoW64."""
    import ntfiles  # noqa: PLC0415 - scripts/ntfiles.py
    failures = 0
    ws = wine.replace("bin/wine", "bin/wineserver")
    iters = os.environ.get("VMMATE_K3SYNC_ITERS", "20000")
    for exe in variants("k3sync"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("k3sync", exe)
            continue
        base = os.path.join(prefix, f"k3-{exe}")
        modes = [("k3", {}), ("sync0", {"VMMATE_NT_SYNC": "0"}), ("nolocal", {"VMMATE_NT_OFF": "local_handles"}),
                 ("nofeed", {"VMMATE_NT_PORTFEED": "0"}), ("wine", {"VMMATE_NT": "0"})]
        outs, served = {}, {}
        for mode, extra in modes:
            stats_dir = f"{base}-{mode}"
            shutil.rmtree(stats_dir, ignore_errors=True)
            res = os.path.join(drive_c, f"k3-{exe}-{mode}.txt")
            log = os.path.join(drive_c, f"k3-{exe}-{mode}.log")
            with open(log, "w") as fh:
                try:
                    r = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\k3-{exe}-{mode}.txt", iters],
                                       env={**run_env, "VMMATE_NT_STATS": stats_dir, **extra}, cwd=drive_c,
                                       stdout=subprocess.PIPE, stderr=fh, timeout=900)
                    got, stdout = r.returncode, r.stdout.decode(errors="replace")
                except subprocess.TimeoutExpired:
                    got, stdout = "timeout", ""
            subprocess.run([ws, "-w"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=120)
            text = open(res, "rb").read() if os.path.exists(res) else b""
            outs[mode] = (got, text)
            counts = {}
            for f in ntfiles.stats_files([stats_dir]):
                try:
                    rec = ntfiles.read_stats(f)
                except (OSError, ValueError) as e:
                    print(f"      {f}: {e}")
                    continue
                for ident, row in rec["counts"].items():
                    c = counts.setdefault(ntfiles.name_of(rec, ident), [0, 0])
                    c[0] += row[1]
                    c[1] += row[2]
            served[mode] = counts
            bench = " ".join(f"{m.group(1)}={m.group(2)}" for m in re.finditer(r"(?:time|info) (\w+) (-?[\w.]+)", stdout))
            print(f"      {exe} {mode}: exit {got}, {text.count(b'\n')} lines; {bench}")
        ref_got, ref = outs["k3"]
        for mode, (got, text) in outs.items():
            ok = got == 0 and text == ref and ref.rstrip().endswith(b"== end")
            if text != ref:
                a, b = ref.decode(errors="replace").splitlines(), text.decode(errors="replace").splitlines()
                diff = [f"  k3:   {x}\n  {mode}: {y}" for x, y in zip(a, b) if x != y][:8]
                print("\n".join(diff) or f"  lengths differ: {len(a)} vs {len(b)}")
            failures += not ok
            print(f"{'PASS' if ok else 'FAIL'}  k3sync {exe}.exe {mode}: exit {got}, "
                  f"{'identical to' if text == ref else 'DIFFERENT from'} k3" + ("" if ref.rstrip().endswith(b"== end") else " (no end line)"))
        k3 = served["k3"]
        rust = {n: c[0] for n, c in k3.items() if c[0]}
        ok = rust.get("NtCreateEvent", 0) > 0 and rust.get("NtWaitForSingleObject", 0) > 0 and \
            not any(c[0] for c in served["wine"].values()) and \
            served["nolocal"].get("NtCreateEvent", [0, 0])[0] == 0
        failures += not ok
        top = ", ".join(f"{n} {c}" for n, c in sorted(rust.items(), key=lambda x: -x[1])[:8])
        print(f"{'PASS' if ok else 'FAIL'}  k3sync {exe}.exe counters: served by K3: {top}; local_handles off created "
              f"{served['nolocal'].get('NtCreateEvent', [0, 0])[0]}; VMMATE_NT=0 served "
              f"{sum(c[0] for c in served['wine'].values())}")
    return failures


def ntdisp_probe(wine, run_env, drive_c, prefix):
    """Patch 0059 (the vmmate-nt dispatcher, K1): ntdisp.exe's result lines must be identical in every
    routing mode, the routing must be the one asked for (VMMATE_NT_LOG lines), the counters must
    match the calls, verify mode must find 0 differences and the tracer must record the calls.
    Prints each mode's ns per call (Rust, Wine, forced fallback = the fall-through cost, counting
    every call = the hook cost, tracing), 64-bit and WoW64."""
    import ntfiles  # noqa: PLC0415 - scripts/ntfiles.py
    failures = 0
    ws = wine.replace("bin/wine", "bin/wineserver")
    iters = os.environ.get("VMMATE_NTDISP_ITERS", "200000")
    for exe in variants("ntdisp"):
        if not os.path.exists(os.path.join(drive_c, f"{exe}.exe")):
            failures += unbuilt("ntdisp", exe)
            continue
        base = os.path.join(prefix, f"nt-{exe}")
        modes = [
            ("rust", {}, iters),
            ("wine", {"VMMATE_NT": "0"}, iters),
            ("fallback", {"VMMATE_NT_FALLBACK": "all"}, iters),
            ("verify", {"VMMATE_NT_VERIFY": "all", "VMMATE_NT_STATS": base + "-verify"}, iters),
            ("count", {"VMMATE_NT_STATS": base + "-count", "VMMATE_NT_COUNT": "1"}, iters),
            ("trace", {"VMMATE_NT_TRACE": base + "-trace", "VMMATE_NT_TRACE_MB": "64"}, "2000"),
        ]
        outs, times, logs = {}, {}, {}
        for mode, extra, n in modes:
            for d in extra.values():
                if d.startswith(base):
                    shutil.rmtree(d, ignore_errors=True)
            log = os.path.join(drive_c, f"nt-{exe}-{mode}.log")
            res = os.path.join(drive_c, f"nt-{exe}-{mode}.txt")
            with open(log, "w") as fh:
                try:
                    r = subprocess.run([wine, f"C:\\{exe}.exe", f"C:\\nt-{exe}-{mode}.txt", n],
                                       env={**run_env, "VMMATE_NT_LOG": "1", **extra}, cwd=drive_c,
                                       stdout=subprocess.PIPE, stderr=fh, timeout=600)
                    got, stdout = r.returncode, r.stdout.decode(errors="replace")
                except subprocess.TimeoutExpired:
                    got, stdout = "timeout", ""
            subprocess.run([ws, "-w"], env={"WINEPREFIX": run_env["WINEPREFIX"]}, timeout=120)
            text = open(res, "rb").read() if os.path.exists(res) else b""
            outs[mode] = (got, text)
            times[mode] = {m.group(1): float(m.group(2)) for m in re.finditer(r"time (\w+) ([\d.]+)", stdout)}
            logs[mode] = open(log, errors="replace").read()

        def check(name, ok, detail=""):
            nonlocal failures
            failures += not ok
            print(f"{'PASS' if ok else 'FAIL'}  ntdisp {exe}.exe {name}" + (f": {detail}" if detail else ""))

        if "vmmate-nt: table 0" not in logs["rust"]:
            failures += lacks(f"ntdisp {exe}.exe: engine without patch 0059")
            continue
        ref = outs["rust"][1]
        for mode, (got, text) in outs.items():
            same = text == ref
            check(f"{mode:8} results", got == 0 and same and text.rstrip().endswith(b"== end"),
                  f"exit {got}, {text.count(b'\n')} lines {'identical' if same else 'DIFFERENT'}")
            if not same:
                a, b = ref.decode(errors="replace").splitlines(), text.decode(errors="replace").splitlines()
                print("      " + "\n      ".join(f"rust: {x} | {mode}: {y}" for x, y in zip(a, b) if x != y)[:1500])
        served = re.search(r"table 0: \d+ calls, (\d+) served by Rust", logs["rust"])
        check("routing", served is not None and int(served.group(1)) >= 3
              and re.search(r"table 0: \d+ calls, 0 served by Rust.*VMMATE_NT=0", logs["wine"]) is not None
              and "(forced fallback to Wine)" in logs["fallback"] and "(verified against Wine)" in logs["verify"],
              f"rust {served.group(1) if served else '?'} served")
        # counters: the probe's process only (Wine's helper processes count too)
        def mine(d):
            for f in ntfiles.stats_files([d]):
                rec = ntfiles.read_stats(f)
                if rec["image"].lower().startswith(exe):
                    return rec
            return None
        cnt = mine(base + "-count")
        if cnt:
            by = {ntfiles.name_of(cnt, i): c for i, c in cnt["counts"].items()}
            rows = [(n, by.get(n, [0, 0, 0, 0])) for n in NT_SERVED]
            ok = all(c[0] > 0 and c[0] == c[1] and c[2] == 0 for _, c in rows) and len(by) > 10
            check("counters", ok, ", ".join(f"{n} calls {c[0]} rust {c[1]}" for n, c in rows)
                  + f"; {len(by)} distinct calls, {sum(c[0] for c in by.values())} in all")
        else:
            check("counters", False, "no counters file for the probe")
        ver = mine(base + "-verify")
        if ver:
            by = {ntfiles.name_of(ver, i): c for i, c in ver["counts"].items()}
            vd = sum(by.get(n, [0] * 4)[3] for n in NT_SERVED)
            check("verify", vd == 0 and all(by.get(n, [0] * 4)[1] > 0 for n in NT_SERVED),
                  f"{vd} differences over " + ", ".join(f"{by.get(n, [0] * 4)[1]} {n}" for n in NT_SERVED))
        else:
            check("verify", False, "no counters file for the probe")
        tr = [ntfiles.read_trace(f) for f in ntfiles.trace_files([base + "-trace"])]
        tr = [t for t in tr if t["image"].lower().startswith(exe)]
        if tr:
            t = tr[0]
            qpc = [i for i, n in t["names"].items() if n == "NtQueryPerformanceCounter"]
            enters = sum(1 for recs in t["threads"].values() for r in recs if r[0] == "enter" and r[1] in qpc)
            exits = sum(1 for recs in t["threads"].values() for r in recs if r[0] == "exit" and r[1] in qpc)
            check("trace", enters > 100000 and exits == enters and t["dropped"] == 0,
                  f"{len(t['threads'])} threads, NtQueryPerformanceCounter {enters} entries / {exits} returns, dropped {t['dropped']}")
        else:
            check("trace", False, "no trace file for the probe")
        print(f"      ns per call ({exe}.exe, best of 5 x {iters}):")
        names = list(times["rust"]) or list(times["wine"])
        print("      " + f"{'call':30}" + "".join(f"{m:>10}" for m, _, _ in modes[:5]))
        for n in names:
            print("      " + f"{n:30}" + "".join(f"{times[m].get(n, float('nan')):10.1f}" for m, _, _ in modes[:5]))
        for d in (base + "-verify", base + "-count", base + "-trace"):
            shutil.rmtree(d, ignore_errors=True)
    return failures


def regstress_probe(wine, run_env, drive_c, prefix):
    """Patch 0046 (vmmate-server phase 2, the registry family on the native server): seeded
    sequences of creates, opens, sets, queries, enumerations, value and key deletes, renames,
    duplicates and notifications log the same statuses and reads on the native server and on
    Wine's registry (VMMATE_REGSERVER=0 for the wineserver), 64-bit and WoW64; then threads and
    a child process writing, renaming and deleting while others wait on notifications: every
    read-back matches, every notification arrives, nothing hangs."""
    server = os.path.join(os.path.dirname(wine), "vmmate-server")
    if not os.path.exists(server):
        return lacks("regstress: engine without the native vmmate-server (patch 0046)")
    failures = 0
    ws = wine.replace("bin/wine", "bin/wineserver")

    def restart():
        subprocess.run([ws, "-k"], env={"WINEPREFIX": prefix}, timeout=60)
        subprocess.run([ws, "-w"], env={"WINEPREFIX": prefix}, timeout=60)

    def run(exe, args, extra):
        log = os.path.join(drive_c, "regstress.log")
        with open(log, "w") as fh:
            got = subprocess.run([wine, f"C:\\{exe}.exe", "C:\\regstress.txt", *args],
                                 env={**run_env, **extra, "VMMATE_REGFAST_STATS": "1"}, cwd=drive_c,
                                 stdout=subprocess.DEVNULL, stderr=fh, timeout=600).returncode
        native = sum(int(n) for n in re.findall(r" native=(\d+)", open(log, errors="replace").read()))
        p = os.path.join(drive_c, "regstress.txt")
        return got, (open(p, errors="replace").read() if os.path.exists(p) else ""), native

    for exe in variants("regstress"):
        for seed in ("3", "11"):
            restart()
            g1, o1, n1 = run(exe, ["seq", seed, "4000"], {})
            restart()
            g2, o2, n2 = run(exe, ["seq", seed, "4000"], {"VMMATE_REGSERVER": "0"})
            ok = g1 == 0 and g2 == 0 and o1 == o2 and o1 and n1 > 0 and n2 == 0
            failures += not ok
            if o1 != o2:
                diff = [f"  native: {x}\n  wine:   {y}" for x, y in zip(o1.splitlines(), o2.splitlines()) if x != y][:6]
                print("\n".join(diff))
            print(f"{'PASS' if ok else 'FAIL'}  regstress {exe}.exe seq {seed}: {o1.count(chr(10))} lines "
                  f"{'identical' if o1 == o2 else 'DIFFERENT'} native/wine, native requests {n1}/{n2}, exit {g1}/{g2}")
        restart()
        g, o, n = run(exe, ["mt", "8", "3000"], {})
        ok = g == 0 and "errors=0" in o and n > 0
        failures += not ok
        print(f"{'PASS' if ok else 'FAIL'}  regstress {exe}.exe mt: {o.strip()} (native requests {n}, exit {g})")
    restart()
    return failures


def main():
    if sys.argv[1:] == ["--selftest"]:
        crash_reports_selftest()
        msgq_attach_selftest()
        return tz_selftest()
    only = None
    if "--only" in sys.argv:
        at = sys.argv.index("--only") + 1
        only = sys.argv[at].split(",") if at < len(sys.argv) else [""]
        unknown = [n for n in only if n not in ONLY_NAMES]
        if unknown:
            print("engine-probes: unknown --only probe name(s): " + ", ".join(map(repr, unknown)), file=sys.stderr)
            print("known probe names: " + ", ".join(sorted(ONLY_NAMES)), file=sys.stderr)
            sys.exit(2)
    # Native engines by default (2026-10-16 native-only directive); Rosetta ones only when named.
    app = os.environ.get("VMMATE_WINE_APP") or next(
        (p for p in (os.path.expanduser(f"~/.vmmate/engines/{n}/Wine.app")
                     for n in (os.environ.get("VMMATE_GATE_ENGINE") or "wine-arm64x-wow-ref1", "wine-arm64x-wow-dev")) if os.path.isdir(p)), None)
    if not app:
        sys.exit("no native engine under ~/.vmmate/engines: set VMMATE_WINE_APP to the engine's Wine.app")
    os.environ["VMMATE_WINE_APP"] = app
    wine = os.path.join(app, "Contents/Resources/wine/bin/wine")
    unitrun.no_lan(wine)  # never the Mac's local network (no privacy prompt)
    manifest = compat.json.load(open(os.path.join(app, "Contents/Resources/vmmate-engine.json")))
    engine_env = dict(manifest.get("env", {}))
    set_arch(manifest.get("arch", "x86_64"), manifest.get("pe_archs", ()))
    work = tempfile.mkdtemp(prefix="vmmate-probes-")
    s = compat.Session("openwine", os.path.join(work, "mcp.err"))
    base = (sys.argv[sys.argv.index("--base") + 1] if "--base" in sys.argv
            else os.environ.get("VMMATE_GATE_BASE") or "win64-ref1")
    # VMMATE_SERVICES=wine: Wine's default services instead of VMMate's lean set.
    svc = os.environ.get("VMMATE_SERVICES")
    ok, env, _ = s.call("env_create", base=base, **({"services": svc} if svc else {}))
    if not ok:
        sys.exit(f"env_create failed: {env}")
    prefix = os.path.realpath(env["dir"])
    failures = 0
    summary = RunSummary(list(dict.fromkeys(only)) if only else default_probes(ARCH), only=bool(only))
    incomplete = False

    def run_probe(name, fn, *args, **kwargs):
        with summary.probe(name):
            return fn(*args, **kwargs)

    try:
        with summary.capture():
            build(work)
            drive_c = os.path.join(prefix, "drive_c")
            for f in sorted(os.listdir(work)):  # every PE file this engine's sides built
                if f.endswith((".exe", ".dll")):
                    shutil.copy(os.path.join(work, f), drive_c)
            run_env = {"WINEPREFIX": prefix, "WINEDEBUG": "-all", "VMMATE_AGENT": "1",
                       # this run is outside the sandbox: never load guest-written host code (security review
                       # 2026-10-18, V1); a run may set VMMATE_X86_TC again in its own env
                       "VMMATE_X86_TC": "0", "VMMATE_DISPLAY": "null",
                       "PATH": "/usr/bin:/bin", "HOME": os.environ["HOME"], **engine_env}
            # VMMATE_PROBE_WINE_ENV="K=V K=V": extra environment for every wine run (A/B of a switch)
            run_env.update(kv.split("=", 1) for kv in os.environ.get("VMMATE_PROBE_WINE_ENV", "").split() if "=" in kv)
            print(f"engine arch {ARCH}: PE probes {', '.join(variants('<probe>'))}")
            for exe, args, want, known in (PROBES_ARM64 if ARCH == "arm64" else PROBES):
                pname = exe.removesuffix(".exe")
                if only and pname not in only:
                    continue
                with summary.probe(pname):
                    # Output goes to a file: Wine's service processes inherit the handles and would
                    # hold a pipe open past the probe's exit.
                    log = os.path.join(work, "probe.out")
                    with open(log, "w") as fh:
                        try:
                            got = subprocess.run([wine, "C:\\" + exe, *args], env=run_env, cwd=drive_c,
                                                 stdout=fh, stderr=subprocess.DEVNULL, timeout=TIMEOUT.get(exe, 120)).returncode
                        except subprocess.TimeoutExpired:
                            got = "timeout"
                    out = open(log, errors="replace").read().strip().replace("\r", "").replace("\n", "; ")
                    passed = got == want
                    if known:
                        tag = "XPASS" if passed else "XFAIL"
                    else:
                        failures += not passed
                        tag = "PASS" if passed else "FAIL"
                    print(f"{tag:5} {exe} {' '.join(args):18} exit={got} (want {want})  {out}" + (f"  [{known}]" if known else ""))
            # ntmem.exe's sections came from a shared layout (patch 0014), not private reads.
            if not only or "ntmem" in only:
                with summary.probe("ntmem"):
                    cache = os.path.join(prefix, ".vmmate-images")
                    layouts = [f for f in os.listdir(cache) if f.endswith(".img")] if os.path.isdir(cache) else []
                    ok = any(os.path.getsize(os.path.join(cache, f)) >= 3 << 20 for f in layouts)
                    failures += not ok
                    print(f"{'PASS' if ok else 'FAIL'}  ntmem.exe layout in .vmmate-images: {len(layouts)} layout(s)")
            if not only or "faces" in only:
                failures += run_probe("faces", faces_probe, wine, run_env, drive_c)
            if not only or "regfonts" in only:
                failures += run_probe("regfonts", regfonts_probe, wine, run_env, drive_c)
            if not only or "tzcache" in only:
                failures += run_probe("tzcache", tz_probe, wine, run_env, drive_c)
            if not only or "spawn" in only:
                failures += run_probe("spawn", spawn_probe, wine, run_env, drive_c, s, env["env"])
            if not only or "ifchange" in only:
                failures += run_probe("ifchange", ifchange_probe, wine, run_env, drive_c, s, env["env"])
            if not only or "mcast6" in only:
                failures += run_probe("mcast6", mcast6_probe, wine, run_env, drive_c, s, env["env"])
            if not only or "vfwenum" in only:
                failures += run_probe("vfwenum", vfwenum_probe, drive_c, s, env["env"])
            if not only or "theme" in only:
                failures += run_probe("theme", theme_probe, wine, run_env, drive_c)
            if not only or "reloc" in only:
                failures += run_probe("reloc", reloc_probe, wine, run_env, drive_c, prefix)
            if not only or "volinfo" in only:
                failures += run_probe("volinfo", volinfo_probe, wine, run_env, drive_c)
            if not only or "fontindex" in only:
                failures += run_probe("fontindex", fontindex_probe, wine, run_env, drive_c, s, env["env"], app)
            if not only or "scrollpaint" in only:
                failures += run_probe("scrollpaint", scrollpaint_probe, wine, run_env, drive_c)
            if not only or "vfs" in only:
                failures += run_probe("vfs", vfs_probe, wine, run_env, drive_c, prefix)
            if not only or "reparse0" in only:
                failures += run_probe("reparse0", reparse0_probe, wine, run_env, drive_c, prefix)
            if not only or "imgtail" in only:
                failures += run_probe("imgtail", imgtail_probe, wine, run_env, drive_c, prefix)
            if not only or "stdinwake" in only:
                failures += run_probe("stdinwake", stdinwake_probe, wine, run_env, drive_c, prefix)
            if not only or "timeres" in only:
                failures += run_probe("timeres", timeres_probe, wine, run_env, drive_c)
            if not only or "sleeppace" in only:
                failures += run_probe("sleeppace", sleeppace_probe, wine, run_env, drive_c)
            if not only or "yieldlat" in only:
                failures += run_probe("yieldlat", yieldlat_probe, wine, run_env, drive_c)
            if not only or "pecores" in only:
                failures += run_probe("pecores", pecores_probe, wine, run_env, drive_c)
            if not only or "hitcache" in only:
                failures += run_probe("hitcache", hitcache_probe, wine, run_env, drive_c)
            if not only or "msgqattach" in only:
                failures += run_probe("msgqattach", msgqattach_probe, wine, run_env, drive_c)
            if not only or "msgqshared" in only:
                failures += run_probe("msgqshared", msgqattach_probe, wine, run_env, drive_c, shared=True)
            if not only or "cputopo" in only:
                failures += run_probe("cputopo", cputopo_probe, wine, run_env, drive_c)
            if not only or "dmpath" in only:
                failures += run_probe("dmpath", dmpath_probe, wine, run_env, drive_c)
            if not only or "regread" in only:
                failures += run_probe("regread", regread_probe, wine, run_env, drive_c)
            if not only or "wmread" in only:
                failures += run_probe("wmread", wmread_probe, wine, run_env, drive_c)
            if not only or "regstress" in only:
                failures += run_probe("regstress", regstress_probe, wine, run_env, drive_c, prefix)
            if not only or "evrecycle" in only:
                failures += run_probe("evrecycle", evrecycle_probe, wine, run_env, drive_c)
            if not only or "wmstress" in only:
                failures += run_probe("wmstress", wmstress_probe, wine, run_env, drive_c)
            if not only or "svcstart" in only:
                failures += run_probe("svcstart", svcstart_probe, wine, run_env, drive_c)
            if not only or "suspwait" in only:
                failures += run_probe("suspwait", suspwait_probe, wine, run_env, drive_c)
            if not only or "suspack" in only:
                failures += run_probe("suspack", suspack_probe, wine, run_env, drive_c)
            if not only or "cvwakeall" in only:
                failures += run_probe("cvwakeall", suspwait_probe, wine, run_env, drive_c, "cvwakeall")
            if only and "tpidle" in only:
                failures += run_probe("tpidle", tpidle_probe, wine, run_env, drive_c)
            if only and "tppost" in only:
                failures += run_probe("tppost", tppost_probe, wine, run_env, drive_c)
            if not only or "instsetup" in only:
                failures += run_probe("instsetup", instsetup_probe, wine, run_env, drive_c)
            if not only or "debuggee" in only:
                failures += run_probe("debuggee", debuggee_probe, wine, run_env, drive_c)
            if not only or "x86faults" in only:
                failures += run_probe("x86faults", debuggee_probe, wine, run_env, drive_c, "x86faults", "faults ok")
            if not only or "x86atomics" in only:
                failures += run_probe("x86atomics", debuggee_probe, wine, run_env, drive_c, "x86atomics", "atomics ok")
            if not only or "x86suspend" in only:
                failures += run_probe("x86suspend", debuggee_probe, wine, run_env, drive_c, "x86suspend", "suspend ok")
            if not only or "lsusholds" in only:
                failures += run_probe("lsusholds", lsusholds_probe, wine, run_env, drive_c,
                                      require_both=bool(only and "lsusholds" in only))
            if not only or "x86smc" in only:
                failures += run_probe("x86smc", debuggee_probe, wine, run_env, drive_c, "x86smc", "x64 smc: OK")
            if not only or "ndllperf" in only:
                failures += run_probe("ndllperf", ndllperf_probe, wine, run_env, drive_c)
            if not only or "ntdisp" in only:
                failures += run_probe("ntdisp", ntdisp_probe, wine, run_env, drive_c, prefix)
            if not only or "handles" in only:
                failures += run_probe("handles", handles_probe, wine, run_env, drive_c)
            if not only or "msyncmap" in only:
                failures += run_probe("msyncmap", msyncmap_probe, wine, run_env, drive_c)
            if not only or "fsnotify" in only:
                failures += run_probe("fsnotify", fsnotify_probe, wine, run_env, drive_c)
            if not only or "exitstress" in only:
                failures += run_probe("exitstress", exitstress_probe, wine, run_env, drive_c)
            if not only or "hostpipe" in only:
                failures += run_probe("hostpipe", hostpipe_probe, wine, run_env, drive_c)
            if not only or "httpfull" in only:
                failures += run_probe("httpfull", httpfull_probe, wine, run_env, drive_c)
            if not only or "sendbuf" in only:
                failures += run_probe("sendbuf", sendbuf_probe, wine, run_env, drive_c)
            if not only or "tckeyenv" in only:
                failures += run_probe("tckeyenv", tckeyenv_probe, wine, run_env, drive_c)
            if not only or "hostleak" in only:
                svc_value = env.get("services")
                failures += run_probe("hostleak", hostleak_probe, wine, run_env, drive_c,
                                      svc_value.get("profile") if isinstance(svc_value, dict) else svc_value)
            if not only or "hostleak" in only or "hostleak-confined" in only:
                failures += run_probe("hostleak-confined" if (not only or "hostleak-confined" in only) else "hostleak",
                                      hostleak_confined_probe, s, base, work, wine, run_env)
            if not only or "hostleak" in only or "hostleak-egress" in only:
                failures += run_probe("hostleak-egress" if (not only or "hostleak-egress" in only) else "hostleak",
                                      hostleak_egress_probe, s, base, work)
            if not only or "capdev" in only:
                failures += run_probe("capdev", capdev_probe, wine, run_env, drive_c)
            if not only or "audioinit" in only:
                failures += run_probe("audioinit", audioinit_probe, wine, run_env, drive_c)
            if not only or "sendexit" in only:
                failures += run_probe("sendexit", sendexit_probe, wine, run_env, drive_c)
            if not only or "fileio" in only:
                failures += run_probe("fileio", fileio_probe, wine, run_env, drive_c)
            if not only or "fileshare" in only:
                failures += run_probe("fileshare", fileshare_probe, wine, run_env, drive_c)
            if not only or "cancelio" in only:
                failures += run_probe("cancelio", cancelio_probe, wine, run_env, drive_c)
            if not only or "iocpfile" in only:
                failures += run_probe("iocpfile", iocpfile_probe, wine, run_env, drive_c, prefix)
            if not only or "npipe" in only:
                failures += run_probe("npipe", npipe_probe, wine, run_env, drive_c)
            if not only or "dirapc" in only:
                failures += run_probe("dirapc", dirapc_probe, wine, run_env, drive_c)
            if not only or "kapcstress" in only:
                failures += run_probe("kapcstress", kapcstress_probe, wine, run_env, drive_c, prefix)
            if not only or "kapcinject" in only:
                failures += run_probe("kapcinject", kapcinject_probe, wine, run_env, drive_c)
            if not only or "kapcunix" in only:
                failures += run_probe("kapcunix", kapcunix_probe, wine, run_env, drive_c)
            if not only or "uhandles" in only:
                failures += run_probe("uhandles", uhandles_probe, wine, run_env, drive_c)
            if not only or "wmtrims" in only:
                failures += run_probe("wmtrims", wmtrims_probe, wine, run_env, drive_c)
            if not only or "winlist" in only:
                failures += run_probe("winlist", winlist_probe, wine, run_env, drive_c)
            if not only or "uhfull" in only:
                failures += run_probe("uhfull", uhfull_probe, wine, run_env, drive_c)
            if not only or "k3sync" in only:
                failures += run_probe("k3sync", k3sync_probe, wine, run_env, drive_c, prefix)
            if not only or "faultrules" in only:
                failures += run_probe("faultrules", faultrules_probe, wine, run_env, drive_c)
            if not only or "x87cw" in only:
                failures += run_probe("x87cw", x87cw_probe, wine, run_env, drive_c)
            if not only or "fpx" in only:
                failures += run_probe("fpx", fpx_probe, wine, run_env, drive_c)
            if not only or "x87mf" in only:
                failures += run_probe("x87mf", x87mf_probe, wine, run_env, drive_c)
            if not only or "livectx" in only:
                failures += run_probe("livectx", livectx_probe, wine, run_env, drive_c)
            if not only or "suspstart" in only:
                failures += run_probe("suspstart", suspstart_probe, wine, run_env, drive_c)
            if not only or "lowimage" in only:
                failures += run_probe("lowimage", lowimage_probe, wine, run_env, drive_c)
            if not only or "fpcunwind" in only:
                failures += run_probe("fpcunwind", fpcunwind_probe, wine, run_env, drive_c)
            if not only or "exitsignal" in only:
                failures += run_probe("exitsignal", exitsignal_probe, wine, run_env, drive_c)
            if not only or "lifeterm" in only:
                failures += run_probe("lifeterm", lifeterm_probe, wine, run_env, drive_c)
            if not only or "lifestall" in only:
                failures += run_probe("lifestall", lifestall_probe, wine, run_env, drive_c)
            if not only or "apcinit" in only:
                failures += run_probe("apcinit", apcinit_probe, wine, run_env, drive_c)
            if not only or "x64_smc" in only:
                failures += run_probe("x64_smc", x64_smc_probe, wine, run_env, drive_c)
            # opt-in (--only faithful) until FAITHFUL_KNOWN holds ref1's open ids and the WoW64 execute-fault fix lands
            if only and "faithful" in only:
                failures += run_probe("faithful", faithful_probe, wine, run_env, drive_c)
            # opt-in (--only fundv): its timing rows depend on host load
            if only and "fundv" in only:
                failures += run_probe("fundv", fundv_probe, wine, run_env, drive_c)
            if not only or "sections" in only:
                failures += run_probe("sections", sections_probe, wine, run_env, drive_c)
            subprocess.run([wine.replace("bin/wine", "bin/wineserver"), "-k"], env={"WINEPREFIX": prefix}, timeout=60)
            # VMMATE_PROBES_KEEP=<dir>: the probes' result files (drive_c's *.txt / *.out / *.log / *.err),
            # copied out before the environment goes (golden captures, docs/compat/golden).
            keep = os.environ.get("VMMATE_PROBES_KEEP")
            if keep:
                os.makedirs(keep, exist_ok=True)
                for f in sorted(os.listdir(drive_c)):
                    if f.endswith((".txt", ".out", ".log", ".err")) and os.path.isfile(os.path.join(drive_c, f)):
                        shutil.copy(os.path.join(drive_c, f), keep)
                print(f"kept probe results in {keep}")
    except BaseException:
        incomplete = True
        raise
    finally:
        s.call("env_destroy", env=env["env"])
        s.close()
        shutil.rmtree(work, ignore_errors=True)
        summary.print_report(incomplete=incomplete)
    sys.exit(summary.exit_code(failures))


if __name__ == "__main__":
    main()
