# vmmate-rtlsync Wine oracle

The family's subtests of Wine 11.0's own sync tests (CrossOver 26.3 sources), run three ways in the same process
layout under the host's Linux Wine 9.0: over Wine 11.0's `dlls/ntdll/sync.c` (w11), over vmmate-rtlsync through
the glue's entry points (vmr), and over that sync.c patched the way the engine patch patches it (vmp: sync.c's
own exports route to the glue and the crate, `vmr_decide` at attach). Only the family's implementation
differs, so a check that fails on one side alone is a behaviour difference to triage; vmr and vmp must agree.
Both build the glue with `VMR_SHIM`, so the glue's ntdll-only parts never run here: the environment switches
(the shim reads only the sub-switches and always routes critical sections), `NtAlertMultipleThreadByThreadId`
batching and its fallback, the loader.c hooks, the stats line and the weak `rust_eh_personality` in ntdll's link.
Those, and the critical-section semaphore-handle path, wait for the Mac engine run.

```
oracle/build.sh <wine 11.0 / cx 26.3 source> <out>     # mingw-w64 + the x86_64-pc-windows-gnu Rust target
ARCH=i686 oracle/build.sh <source> <out32>             # 32-bit set: run with wine (WoW64 prefix)
cd <out>/w11 && wine64 ntsync.exe sync; wine64 k32sync.exe sync    # and the same in vmr/, vmp/
cd <out>/w11 && wine64 bench.exe <threads> <hold> <ms> [cs|srw|cv]  # and vmp/ (VMMATE_RTLSYNC_* sub-switches apply)
```

- `sx.c`: the sync DLL front (the kernel32 wrappers as in Wine 11.0 kernelbase/sync.c, `sx_GetProcAddress` for the
  tests' lookups). `-DSX=w11_` links Wine's sync.c up to its SList section with the routed exports renamed
  (`w11_rename.h`, `dbgstub.c`); `-DSX=vmr_ -DSX_VMR` links `glue/vmmate_rtlsync_glue.c` built with `VMR_SHIM` and the
  crate's staticlib; `-DSX=w11_ -DSX_VMP` links the sync.c that `glue/mkpatch.py` generates over the same glue and
  staticlib. vmr and vmp print the crate's counters on stderr at exit (proof the run went through it).
- `mkfront.py` writes the test fronts: Wine's test file with `redirect.h` (EnterCriticalSection, LeaveCriticalSection,
  TryEnterCriticalSection and GetProcAddress go to sx.dll) and a `func_sync` that does the test's own set-up and runs
  only the family's subtests: ntdll `test_wait_on_address`; kernel32 `test_initonce`, `test_condvars_base` (aligned and
  unaligned), `test_condvars_consumer_producer`, `test_srwlock_base` (aligned, and unaligned on x86), `test_srwlock_quirk`,
  `test_srwlock_example`, `test_crit_section`. The other subtests exercise the host Wine 9.0's events, timers and APCs:
  some hang there (test_WaitForSingleObject) or call exports 9.0 lacks (NtSetEventBoostPriority).
- `dbgstub.c` also supplies `NtAlertMultipleThreadByThreadId`, which Wine 9.0 lacks (one alert per id).
- Limits: x86_64 and i686 only (no aarch64/ARM64EC face here); the host Wine is 9.0, so section init and delete
  (`InitializeCriticalSection*`) and every object wait are 9.0's; WFE and the vmmate-nt park are not exercised.

## Result (2026-11-06)

| face | test | w11 | vmr | vmp |
|---|---|---|---|---|
| x86_64 | ntdll sync (wait_on_address) | 17 checks, 0 failures | same | same |
| x86_64 | kernel32 sync (family subtests) | 178 checks, 4 failures | same 4 | same 4 |
| i686 | ntdll sync | 17 checks, 0 failures | same | same |
| i686 | kernel32 sync | 178 checks, 4 failures | same 4 | same 4 |

The 4 kernel32 failures are the same lines on every side (sync.c:3300, 3314, 3324, 3329: `test_crit_section`'s
DebugInfo pointer after Wine 9.0's `InitializeCriticalSection`, which is not routed): no difference to triage.
Ten repeated runs of w11 and vmp on both faces gave the same counts every time. Crate counters in a vmp kernel32
run (x86_64): queued 1654, parked 1654, alerts sent 798, timed out 856 (the tests' own timed condvar waits),
lock spins won 1802, lost 485.

## Bench (bench.c; 4-vCPU x86_64 cloud VM, Linux Wine 9.0; median of 5 interleaved reps, ops/ms)

`<hold>` busy iterations inside and outside the lock per op; cv-pingpong is two threads passing a token through
one condition variable and one critical section. vmp is the patched sync.c over the crate (as in ntdll), switch
defaults (SpinCount 0 sections do not spin; 4 µs waiter spin elsewhere). SRW has its own table below.

| case | threads | hold | Wine 11 sync.c | vmmate-rtlsync | ratio |
|---|---|---|---|---|---|
| cs | 1 | 0 | 171834 | 122391 | 0.71 |
| cs | 1 | 50 | 25780 | 26484 | 1.03 |
| cs | 1 | 500 | 3031 | 2990 | 0.99 |
| cs | 2 | 0 | 28760 | 19957 | 0.69 |
| cs | 2 | 50 | 9685 | 13150 | 1.36 |
| cs | 2 | 500 | 2789 | 1345 | 0.48 |
| cs | 4 | 0 | 13327 | 9476 | 0.71 |
| cs | 4 | 50 | 7121 | 5190 | 0.73 |
| cs | 4 | 500 | 1802 | 1578 | 0.88 |
| cv-pingpong | 2 | 0 | 193 | 4524 | 23.48 |
| cv-pingpong | 2 | 50 | 270 | 4596 | 17.03 |
| cv-pingpong | 2 | 500 | 224 | 5108 | 22.76 |

SRW (spinning off by default; same VM, 5 interleaved reps, bench-srw): spin on is
`VMMATE_RTLSYNC_SRW_SPIN=1`, the old default.

| threads | hold | Wine 11 sync.c | crate, no spin | ratio | crate, SRW_SPIN=1 | ratio |
|---|---|---|---|---|---|---|
| 1 | 0 | 42502 | 64371 | 1.51 | 81929 | 1.93 |
| 1 | 50 | 19774 | 21850 | 1.11 | 22129 | 1.12 |
| 1 | 500 | 2834 | 2928 | 1.03 | 2846 | 1.00 |
| 2 | 0 | 8474 | 9491 | 1.12 | 9342 | 1.10 |
| 2 | 50 | 6822 | 7448 | 1.09 | 8486 | 1.24 |
| 2 | 500 | 1726 | 2308 | 1.34 | 3330 | 1.93 |
| 4 | 0 | 8173 | 10772 | 1.32 | 7134 | 0.87 |
| 4 | 50 | 6594 | 7379 | 1.12 | 6096 | 0.92 |
| 4 | 500 | 1619 | 1944 | 1.20 | 2726 | 1.68 |

Reading it: the condition-variable hand-off gains 17-23x (the waiter catches the wake while it spins instead of a
sleep and an alert syscall), SRW without spinning is at or above Wine in every cell (the release skips the empty hub); spinning adds up to
1.9x where the hold is long enough for the spin to bridge and loses at 4 threads on 4 vCPUs with short holds
(spinners compete with the owner for the CPUs), so it stays an A/B switch. Critical sections are behind Wine in most contended cells and 0.71x uncontended (~2.4 ns per enter/leave pair more);
the likely cause of the uncontended gap is the extra calls (the routed export, the C ABI entry, the thread id through
the OS table; not profiled, the VM has no perf), the contended cause is not yet found. Before this bench a waiter of a non-spinning section also spun in the hub (0.28x at 4 threads,
zero hold), `RecursionCount` was a locked read-modify-write and the woken waiter always relocked its bucket; all three
are fixed. These are x86 numbers under Wine 9.0 on a shared VM (runs vary ±20 %): the Mac A/B decides defaults.
