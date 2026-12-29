//! Native system-DLL exports for i386 guests: the binding mechanism of `docs/designs/native-dlls.md`
//! (on by default since 2026-10-17; `VMMATE_X86_NDLL=0` turns it off for the process).
//!
//! An export of an i386 system DLL is *bound* when its guest address is registered as an exit of
//! the process's translation cache: guest control reaching it (a call, a jump, a tail call)
//! leaves generated code, and [`dispatch`] runs a native implementation on the guest's arguments
//! instead of emulating Wine's x86 code. The guest's memory is never changed: code that reads or
//! hooks the export sees Wine's bytes, and a binding whose entry bytes change (a hot patch,
//! Detours, an overlay) stops matching and the guest's new code runs.
//!
//! Every implementation may *decline* before it changes any state: the emulator then executes
//! the export's first instruction itself and continues in Wine's x86 code, so a slow path (a
//! wait, a wake-up, an unusual argument) costs nothing to support.
//!
//! Where implementations come from (native-dlls.md section 7):
//! - **providers**: dynamic libraries loaded at run time through a small C ABI
//!   ([`NdllCall`], `vmm_ndll_abi` / `vmm_ndll_exports` / `vmm_ndll_call`). The fast paths that
//!   share Wine's own lock protocol (critical sections, SRW locks) are the LGPL provider
//!   `vmmate_ndll_wine.so` (crates/vmmate-ndll-wine), never linked into this GPL library;
//! - **built-ins** here: families implemented from documented behaviour (kernel32's
//!   `Interlocked*`).
//!
//! `VMMATE_X86_NDLL_CENSUS=1` instead binds every code export of every i386 image and only counts
//! calls (each one declined): the call census behind the design's target ranking.
//!
//! Switches: `VMMATE_X86_NDLL=0` off (default on); `VMMATE_X86_NDLL_OFF=<module!export>,...` per export;
//! `VMMATE_X86_NDLL_WINE_LIB=<path>` another provider build; statistics at process exit with
//! `VMMATE_X86_NDLL_STATS=1` or `VMMATE_X86_STATS=1`; `VMMATE_X86_NDLL_TRACE=1` module bases;
//! `VMMATE_X86_NDLL_LIST=1` each bound export as it is bound.
//!
//! Written for VMMate from the PE/COFF specification and Windows' documented behaviour of the
//! built-in functions.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use vmmate_x86::CpuState;
use vmmate_x86::jit::native::{Intrinsic, NativeBind, NativeRet};
use vmmate_x86::state::reg;

use crate::{ncrt, nheap, nini, nkbase, nnls, nwcs};

/// What a handler did.
pub enum Outcome {
    /// Native result: EAX, then return to the caller popping `pop` argument bytes (stdcall).
    Return { eax: u32, pop: u32 },
    /// Run the export's x86 code (nothing was changed).
    Decline,
    /// Continue the guest at `target` with the same stack (a stdcall tail call whose argument
    /// slot 0 was rewritten to `arg0`).
    Tail { target: u32, arg0: u32 },
    /// Continue the guest at `target` with the stack untouched (a slot-1 provider's tail call:
    /// its wait and access-violation stubs re-issue the same call, so `This` must stay).
    Jump { target: u32 },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
enum Kind {
    Count = 0,
    /// a provider's handler (`Binding::pid`)
    Provider,
    IlInc,
    IlDec,
    IlXchg,
    IlCmpXchg,
    IlXadd,
    // N3, the native heap (crate::nheap)
    HAlloc,
    HFree,
    HReAlloc,
    HSize,
    HValidate,
    HDestroy,
    HUserInfo,
    HSetValue,
    HSetFlags,
    /// only an inline fast path (T0); its slow path is the x86 body
    Body,
    // N4, CRT memory/string/format functions (crate::ncrt), all cdecl
    CMemmove,
    CMemset,
    CMemcmp,
    CMemchr,
    CStrlen,
    CStrcmp,
    CStrncmpDiff,
    CStrncmpSign,
    CStrchr,
    CStrrchr,
    CStrcpy,
    CStrcat,
    CSprintf,
    CVsprintf,
    CSnprintf,
    CVsnprintf,
    CUcrtVsprintf,
    /// GetLastError / RtlGetLastWin32Error: the TEB's LastErrorValue
    LastErr,
    // the CRTs' malloc family straight on the native heap (cdecl; aux[0] = the DLL's
    // `_get_heap_handle`, aux[1] = the heap-handle variable it reads)
    MMalloc,
    MFree,
    MCalloc,
    MRealloc,
    MMsize,
    // N5 (crate::nkbase): the performance counter from user space, SLists
    /// `QueryPerformanceCounter` / `RtlQueryPerformanceCounter` (stdcall, 1 argument)
    KQpc,
    KSlPush,
    KSlPop,
    KSlFlush,
    /// RtlWalkHeap: the native part of a heap, then Wine's walk (crate::nheap)
    HWalk,
    // the wide printf family (cdecl): legacy `swprintf(buf, fmt, ...)`, `vswprintf(buf, fmt,
    // va)`, `_snwprintf`, `_vsnwprintf`, ucrtbase's `__stdio_common_vswprintf`
    CSwprintf,
    CVswprintf,
    CSnwprintf,
    CVsnwprintf,
    CUcrtVswprintf,
    // observers (always decline after noting the call): `setlocale`, `_wsetlocale`,
    // `_set_output_format` change state the float conversions depend on (ncrt::FLOAT_OFF)
    CObsLocale,
    CObsWLocale,
    CObsOutFmt,
    // N8 (crate::nnls): kernelbase's string comparison, ASCII in the locales it serves
    /// `CompareStringA` / `CompareStringW` (stdcall, 6 arguments)
    KCmpA,
    KCmpW,
    /// `CompareStringEx` (stdcall, 9 arguments)
    KCmpEx,
    /// `lstrcmpA` / `lstrcmpiA` / `lstrcmpW` / `lstrcmpiW` (stdcall, 2 arguments)
    KLstrA,
    KLstriA,
    KLstrW,
    KLstriW,
    // N9 (crate::nwcs): wide-string comparison; the CRT ones cdecl
    CWcslen,
    /// `wcscmp` returning -1/0/1 (the CRTs) / the unit difference (ntdll)
    CWcscmpSign,
    CWcscmpDiff,
    CWcsncmp,
    CWcsicmp,
    CWcsnicmp,
    /// `CompareStringOrdinal` (stdcall, 5 arguments)
    KCmpOrd,
    /// `RtlCompareUnicodeStrings` (stdcall, 5 arguments)
    KRtlCmpUs,
    // N10 (crate::nini): kernel32's INI reads (stdcall)
    /// `GetPrivateProfileStringA` / `W` (6 arguments)
    KIniStrA,
    KIniStrW,
    /// `GetPrivateProfileIntA` / `W` (4 arguments)
    KIniIntA,
    KIniIntW,
    // ncrt::strnicmp: the CRTs' case-insensitive narrow comparison (cdecl), ASCII in
    // every locale
    /// `_stricmp(a, b)` / `_stricmp_l(a, b, locale)` (and `_strcmpi`, the same address)
    CStricmp,
    /// `_strnicmp(a, b, n)` / `_strnicmp_l(a, b, n, locale)`
    CStrnicmp,
    /// vmmate's dsound mixing kernel (crates/vmmate-dsmix): the i386 vmmate_dsound_x86.dll's
    /// `vmmate_dsound_mix(job)` (cdecl, 1 argument), run natively
    DsMix,
    /// i386 FAudio's kernels (OPT-PLAT-RT item 7, vmmate-dsmix `faudio`): vmmate_faudio_x86.dll's
    /// `vmmate_faudio_kernel(job)` (cdecl, 1 argument), run natively
    FaMix,
    /// a slot-1 provider's handler (ABI 2, the closed D3D provider): it serves objects only it
    /// holds, so it is never unbound ([`adapt`]), never switched off per export and served
    /// under the trap flag too; its declines are counted
    ProviderOwned,
}

const KINDS: [Kind; 77] = [
    Kind::Count,
    Kind::Provider,
    Kind::IlInc,
    Kind::IlDec,
    Kind::IlXchg,
    Kind::IlCmpXchg,
    Kind::IlXadd,
    Kind::HAlloc,
    Kind::HFree,
    Kind::HReAlloc,
    Kind::HSize,
    Kind::HValidate,
    Kind::HDestroy,
    Kind::HUserInfo,
    Kind::HSetValue,
    Kind::HSetFlags,
    Kind::Body,
    Kind::CMemmove,
    Kind::CMemset,
    Kind::CMemcmp,
    Kind::CMemchr,
    Kind::CStrlen,
    Kind::CStrcmp,
    Kind::CStrncmpDiff,
    Kind::CStrncmpSign,
    Kind::CStrchr,
    Kind::CStrrchr,
    Kind::CStrcpy,
    Kind::CStrcat,
    Kind::CSprintf,
    Kind::CVsprintf,
    Kind::CSnprintf,
    Kind::CVsnprintf,
    Kind::CUcrtVsprintf,
    Kind::LastErr,
    Kind::MMalloc,
    Kind::MFree,
    Kind::MCalloc,
    Kind::MRealloc,
    Kind::MMsize,
    Kind::KQpc,
    Kind::KSlPush,
    Kind::KSlPop,
    Kind::KSlFlush,
    Kind::HWalk,
    Kind::CSwprintf,
    Kind::CVswprintf,
    Kind::CSnwprintf,
    Kind::CVsnwprintf,
    Kind::CUcrtVswprintf,
    Kind::CObsLocale,
    Kind::CObsWLocale,
    Kind::CObsOutFmt,
    Kind::KCmpA,
    Kind::KCmpW,
    Kind::KCmpEx,
    Kind::KLstrA,
    Kind::KLstriA,
    Kind::KLstrW,
    Kind::KLstriW,
    Kind::CWcslen,
    Kind::CWcscmpSign,
    Kind::CWcscmpDiff,
    Kind::CWcsncmp,
    Kind::CWcsicmp,
    Kind::CWcsnicmp,
    Kind::KCmpOrd,
    Kind::KRtlCmpUs,
    Kind::KIniStrA,
    Kind::KIniStrW,
    Kind::KIniIntA,
    Kind::KIniIntW,
    Kind::CStricmp,
    Kind::CStrnicmp,
    Kind::DsMix,
    Kind::FaMix,
    Kind::ProviderOwned,
];

/// Inline fast paths (jit::native::Intrinsic) by export: closed, written from documented
/// behaviour (Interlocked*: the Win32 API reference; critical sections: the public
/// RTL_CRITICAL_SECTION layout, native-dlls.md section 7).
fn intrinsic(module: &str, name: &str) -> Intrinsic {
    match (module, name) {
        ("kernel32.dll", "InterlockedIncrement") => Intrinsic::InterlockedIncrement,
        ("kernel32.dll", "InterlockedDecrement") => Intrinsic::InterlockedDecrement,
        ("kernel32.dll", "InterlockedExchange") => Intrinsic::InterlockedExchange,
        ("kernel32.dll", "InterlockedExchangeAdd") => Intrinsic::InterlockedExchangeAdd,
        ("ntdll.dll", "RtlEnterCriticalSection") => Intrinsic::EnterCriticalSection,
        ("ntdll.dll", "RtlLeaveCriticalSection") => Intrinsic::LeaveCriticalSection,
        ("ntdll.dll", "RtlTryEnterCriticalSection") => Intrinsic::TryEnterCriticalSection,
        ("ntdll.dll", "RtlGetLastWin32Error")
        | ("kernel32.dll" | "kernelbase.dll", "GetLastError") => Intrinsic::GetLastError,
        ("kernel32.dll" | "kernelbase.dll", "TlsGetValue") => Intrinsic::TlsGetValue,
        ("kernel32.dll" | "kernelbase.dll", "TlsSetValue") => Intrinsic::TlsSetValue,
        ("kernel32.dll" | "kernelbase.dll", "SetLastError")
        | ("ntdll.dll", "RtlSetLastWin32Error" | "RtlRestoreLastWin32Error") => {
            Intrinsic::SetLastError
        }
        ("ntdll.dll", "RtlQueryDepthSList") => Intrinsic::SListDepth,
        ("ntdll.dll", "RtlInterlockedFlushSList") => Intrinsic::SListFlushEmpty,
        (m, "memset") if CRT.contains(&m) => Intrinsic::Memset,
        (m, "memcpy" | "memmove") if CRT.contains(&m) => Intrinsic::Memmove,
        (m, "strlen") if CRT.contains(&m) => Intrinsic::Strlen,
        (m, "memcmp") if CRT.contains(&m) => Intrinsic::Memcmp,
        (m, "memchr") if CRT.contains(&m) => Intrinsic::Memchr,
        (m, "strncmp") if CRT.contains(&m) => Intrinsic::CrtCount0,
        (m, "_strnicmp" | "_strnicmp_l") if CRT_NO_NT.contains(&m) => Intrinsic::CrtCount0,
        (m, "strcmp") if CRT.contains(&m) => Intrinsic::Strcmp,
        (m, "strchr") if CRT.contains(&m) => Intrinsic::Strchr,
        (m, "strrchr") if CRT.contains(&m) => Intrinsic::Strrchr,
        (m, "strcpy") if CRT.contains(&m) => Intrinsic::Strcpy,
        (m, "strcat") if CRT.contains(&m) => Intrinsic::Strcat,
        (m, "wcslen") if CRT.contains(&m) => Intrinsic::Wcslen,
        ("ntdll.dll", "wcscmp") => Intrinsic::WcscmpDiff,
        (m, "wcscmp") if CRT_NO_NT.contains(&m) => Intrinsic::WcscmpSign,
        (m, "_wcsnicmp") if CRT.contains(&m) => Intrinsic::Wcsnicmp,
        // the native heap's inline malloc/free (fast block; lane B's emitters, nheap::model)
        ("ntdll.dll", "RtlAllocateHeap") if hfb_on() => Intrinsic::HeapAlloc,
        ("ntdll.dll", "RtlFreeHeap") if hfb_on() => Intrinsic::HeapFree,
        // the exports that take a block and decline every block that is not native: a Wine
        // block goes straight to the x86 body after the span-map peek, without the T1 call
        // (HeapSize of a Wine block was 33 against 27 ns emulated: the perf gate's
        // HeapSize_wine_block). Only with the native heap: a provider binding of these names
        // (heap family off) must not be cut off by a peek of an empty span map
        (
            "ntdll.dll",
            "RtlSizeHeap"
            | "RtlReAllocateHeap"
            | "RtlGetUserInfoHeap"
            | "RtlSetUserValueHeap"
            | "RtlSetUserFlagsHeap",
        ) if family_on(Family::Heap) => Intrinsic::PeekNativeArg2,
        (m, "malloc") if hfb_on() && CRT_MALLOC.contains(&m) => Intrinsic::CrtMalloc,
        (m, "free") if hfb_on() && CRT_MALLOC.contains(&m) => Intrinsic::CrtFree,
        _ => Intrinsic::None,
    }
}

/// Critical-section exports with an inline fast path even without the provider.
const CS_T0: &[&str] = &[
    "RtlEnterCriticalSection",
    "RtlLeaveCriticalSection",
    "RtlTryEnterCriticalSection",
];

/// N5's TEB helpers (`VMMATE_X86_NDLL_TEB=0` turns them off): inline only (T0), the x86 body
/// for the rest. kernel32's exports are Wine's import thunks (`jmp [iat]` into kernelbase or
/// ntdll); bound like lane B's `GetLastError`, a direct call skips the thunk too.
const TEB_T0: &[(&str, &str)] = &[
    ("kernel32.dll", "TlsGetValue"),
    ("kernelbase.dll", "TlsGetValue"),
    ("kernel32.dll", "TlsSetValue"),
    ("kernelbase.dll", "TlsSetValue"),
    ("kernel32.dll", "SetLastError"),
    ("kernelbase.dll", "SetLastError"),
    ("ntdll.dll", "RtlSetLastWin32Error"),
    ("ntdll.dll", "RtlRestoreLastWin32Error"),
];

/// N5's inline SList read (the SList family's switch): `QueryDepthSList` is one load, which
/// a T1 call cannot beat (2.8 ns emulated).
const SLIST_T0: &[(&str, &str)] = &[("ntdll.dll", "RtlQueryDepthSList")];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    Core,
    /// N3 (`VMMATE_X86_NDLL_HEAP=0` turns it off)
    Heap,
    /// N4 (`VMMATE_X86_NDLL_CRT=0` turns it off)
    Crt,
    /// N4's `memcpy`/`memmove`/`memset`: the inline T0 path up to 64 bytes (lane B's
    /// intrinsics) and this T1 path above it beat the emulated code at every size measured
    /// (native-dlls.md 4.2). `VMMATE_X86_NDLL_CRT_MEM=0` turns them off.
    CrtMem,
    /// N4's scanning functions that win from the empty input up: `memcmp`, `strlen` (T0
    /// below 64 bytes), `strncmp`. `VMMATE_X86_NDLL_CRT_SCAN=0` turns them off.
    CrtScan,
    /// `memchr`, `strcmp`, `strchr`, `strrchr`, `strcpy`, `strcat`: lane B's inline paths
    /// (`memchr` with n = 0, the string functions completely) make them faster than the
    /// emulated code from empty input up; `memchr` with n != 0 is this T1 path (up to 300x).
    /// `VMMATE_X86_NDLL_CRT_SHORT=0` turns them off.
    CrtShort,
    /// `malloc`/`free`/`calloc`/`realloc`/`_msize` of the CRTs straight on the native heap
    /// (the CRT's own heap, found through its `_get_heap_handle`), saving the emulated wrapper
    /// and the `HeapAlloc` hop. `VMMATE_X86_NDLL_CRT_HEAP=0` turns them off.
    CrtHeap,
    /// N5's performance counter (`VMMATE_X86_NDLL_QPC=0` turns it off)
    Qpc,
    /// N5's SLists (`VMMATE_X86_NDLL_SLIST=0` turns them off)
    SList,
    /// N8's string comparison (`VMMATE_X86_NDLL_NLS=0` turns it off)
    Nls,
    /// N9's wide-string functions of the CRTs and ntdll (`VMMATE_X86_NDLL_CRT_WIDE=0` turns
    /// them off; N9's `CompareStringOrdinal` and `RtlCompareUnicodeStrings` are in [`Self::Nls`],
    /// with N8, and follow `VMMATE_X86_NDLL_NLS`)
    CrtWide,
    /// Case-insensitive narrow comparison of the CRTs (`_stricmp`, `_strnicmp` and
    /// their `_l` forms; `VMMATE_X86_NDLL_CRT_FOLD=0` turns them off)
    CrtFold,
    /// N10's INI reads (`VMMATE_X86_NDLL_INI=0` turns them off)
    Ini,
    /// vmmate's own leaf kernels exported by vmmate's i386 DLLs (dsound's mixer;
    /// `VMMATE_X86_NDLL_AUDIO=0` turns them off)
    Audio,
}

impl Kind {
    /// Exports that must serve the blocks the native heap owns whatever the per-export switch
    /// says (declining would hand Wine's heap a block it never allocated): only new
    /// allocations (`RtlAllocateHeap`) follow `VMMATE_X86_NDLL_OFF`. And a slot-1 provider's
    /// exports (the objects behind them live only in the provider).
    fn owns_state(self) -> bool {
        (self.family() == Family::Heap && self != Kind::HAlloc) || self == Kind::ProviderOwned
    }

    /// Observers decline every call by design: never unbound, never switched off per export.
    fn observer(self) -> bool {
        matches!(
            self,
            Kind::CObsLocale | Kind::CObsWLocale | Kind::CObsOutFmt
        )
    }

    /// The printf family (declines what it does not format; the adaptive window watches it).
    fn printf(self) -> bool {
        matches!(
            self,
            Kind::CSprintf
                | Kind::CVsprintf
                | Kind::CSnprintf
                | Kind::CVsnprintf
                | Kind::CUcrtVsprintf
                | Kind::CSwprintf
                | Kind::CVswprintf
                | Kind::CSnwprintf
                | Kind::CVsnwprintf
                | Kind::CUcrtVswprintf
        )
    }

    /// Served by [`t1_fast`]: arguments straight from the guest stack, no binding-table walk
    /// on the call path (the hot heap pair and the memory/string functions).
    fn fast(self) -> bool {
        matches!(
            self,
            Kind::HAlloc
                | Kind::HFree
                | Kind::CMemmove
                | Kind::CMemset
                | Kind::CMemcmp
                | Kind::CMemchr
                | Kind::CStrlen
                | Kind::CStrcmp
                | Kind::CStrncmpDiff
                | Kind::CStrncmpSign
                | Kind::CStrchr
                | Kind::CStrrchr
                | Kind::CStrcpy
                | Kind::CStrcat
                | Kind::CSprintf
                | Kind::CVsprintf
                | Kind::CSnprintf
                | Kind::CVsnprintf
                | Kind::CUcrtVsprintf
                | Kind::CSwprintf
                | Kind::CVswprintf
                | Kind::CSnwprintf
                | Kind::CVsnwprintf
                | Kind::CUcrtVswprintf
                | Kind::MMalloc
                | Kind::MFree
                | Kind::MCalloc
                | Kind::MRealloc
                | Kind::MMsize
                | Kind::KQpc
                | Kind::KSlPush
                | Kind::KSlPop
                | Kind::KSlFlush
                | Kind::KCmpA
                | Kind::KCmpW
                | Kind::KCmpEx
                | Kind::KLstrA
                | Kind::KLstriA
                | Kind::KLstrW
                | Kind::KLstriW
                | Kind::CWcslen
                | Kind::CWcscmpSign
                | Kind::CWcscmpDiff
                | Kind::CWcsncmp
                | Kind::CWcsicmp
                | Kind::CWcsnicmp
                | Kind::KCmpOrd
                | Kind::KRtlCmpUs
                | Kind::KIniStrA
                | Kind::KIniStrW
                | Kind::KIniIntA
                | Kind::KIniIntW
                | Kind::CStricmp
                | Kind::CStrnicmp
        )
    }

    fn family(self) -> Family {
        match self {
            Kind::HAlloc
            | Kind::HFree
            | Kind::HReAlloc
            | Kind::HSize
            | Kind::HValidate
            | Kind::HDestroy
            | Kind::HUserInfo
            | Kind::HSetValue
            | Kind::HSetFlags
            | Kind::HWalk => Family::Heap,
            Kind::CMemmove | Kind::CMemset => Family::CrtMem,
            Kind::CMemcmp | Kind::CStrlen | Kind::CStrncmpDiff | Kind::CStrncmpSign => {
                Family::CrtScan
            }
            Kind::CMemchr
            | Kind::CStrcmp
            | Kind::CStrchr
            | Kind::CStrrchr
            | Kind::CStrcpy
            | Kind::CStrcat => Family::CrtShort,
            Kind::CSprintf
            | Kind::CVsprintf
            | Kind::CSnprintf
            | Kind::CVsnprintf
            | Kind::CUcrtVsprintf
            | Kind::CSwprintf
            | Kind::CVswprintf
            | Kind::CSnwprintf
            | Kind::CVsnwprintf
            | Kind::CUcrtVswprintf
            | Kind::CObsLocale
            | Kind::CObsWLocale
            | Kind::CObsOutFmt => Family::Crt,
            Kind::MMalloc | Kind::MFree | Kind::MCalloc | Kind::MRealloc | Kind::MMsize => {
                Family::CrtHeap
            }
            Kind::KQpc => Family::Qpc,
            Kind::KSlPush | Kind::KSlPop | Kind::KSlFlush => Family::SList,
            Kind::KCmpA
            | Kind::KCmpW
            | Kind::KCmpEx
            | Kind::KLstrA
            | Kind::KLstriA
            | Kind::KLstrW
            | Kind::KLstriW
            | Kind::KCmpOrd
            | Kind::KRtlCmpUs => Family::Nls,
            Kind::CWcslen
            | Kind::CWcscmpSign
            | Kind::CWcscmpDiff
            | Kind::CWcsncmp
            | Kind::CWcsicmp
            | Kind::CWcsnicmp => Family::CrtWide,
            Kind::KIniStrA | Kind::KIniStrW | Kind::KIniIntA | Kind::KIniIntW => Family::Ini,
            Kind::CStricmp | Kind::CStrnicmp => Family::CrtFold,
            Kind::DsMix | Kind::FaMix => Family::Audio,
            _ => Family::Core,
        }
    }
}

/// One built-in implementation (documented behaviour): the modules exporting it, the export,
/// the handler, and an export of the same module the handler needs (its address goes in
/// `Binding::aux[0]`).
struct Native {
    modules: &'static [&'static str],
    name: &'static str,
    kind: Kind,
    aux: Option<&'static str>,
}

const fn nat(
    modules: &'static [&'static str],
    name: &'static str,
    kind: Kind,
    aux: Option<&'static str>,
) -> Native {
    Native {
        modules,
        name,
        kind,
        aux,
    }
}

const K32: &[&str] = &["kernel32.dll"];
const K32_KB: &[&str] = &["kernel32.dll", "kernelbase.dll"];
const NT: &[&str] = &["ntdll.dll"];
const VMM_DSOUND: &[&str] = &["vmmate_dsound.dll", "vmmate_dsound_x86.dll"];
/// vmmate_faudio's i386 build (crates/vmmate-faudio): its export directory's name and the installed one
const VMM_FAUDIO: &[&str] = &["vmmate_faudio.dll", "vmmate_faudio_x86.dll"];
/// The CRT DLLs (and ntdll's CRT subset) whose exports N4 binds.
const CRT: &[&str] = &[
    "msvcrt.dll",
    "msvcrt20.dll",
    "msvcrt40.dll",
    "msvcrtd.dll",
    "msvcr70.dll",
    "msvcr71.dll",
    "msvcr80.dll",
    "msvcr90.dll",
    "msvcr100.dll",
    "msvcr110.dll",
    "msvcr120.dll",
    "msvcr120_app.dll",
    "ucrtbase.dll",
    "ntdll.dll",
];
/// The CRT DLLs without ntdll.
const CRT_NO_NT: &[&str] = &[
    "msvcrt.dll",
    "msvcrt20.dll",
    "msvcrt40.dll",
    "msvcrtd.dll",
    "msvcr70.dll",
    "msvcr71.dll",
    "msvcr80.dll",
    "msvcr90.dll",
    "msvcr100.dll",
    "msvcr110.dll",
    "msvcr120.dll",
    "msvcr120_app.dll",
    "ucrtbase.dll",
];
/// `strncmp` returns the byte difference here (observed per DLL), -1/0/1 in the others.
/// The printf family: the CRT DLLs, not ntdll, whose own `sprintf` emulates fast enough that
/// short formats lose through a T1 call (empty format 10 against 15 ns; native-dlls.md 4.2).
const CRT_PRINTF: &[&str] = &[
    "msvcrt.dll",
    "msvcrt20.dll",
    "msvcrt40.dll",
    "msvcrtd.dll",
    "msvcr70.dll",
    "msvcr71.dll",
    "msvcr80.dll",
    "msvcr90.dll",
    "msvcr100.dll",
    "msvcr110.dll",
    "msvcr120.dll",
    "msvcr120_app.dll",
];
/// The CRTs whose malloc family is bound: those exporting `_get_heap_handle`.
const CRT_MALLOC: &[&str] = &[
    "msvcrt.dll",
    "msvcr71.dll",
    "msvcr80.dll",
    "msvcr90.dll",
    "msvcr100.dll",
    "msvcr110.dll",
    "msvcr120.dll",
    "msvcr120_app.dll",
    "ucrtbase.dll",
];
const CRT_DIFF: &[&str] = &[
    "msvcrt.dll",
    "msvcrt20.dll",
    "msvcrt40.dll",
    "msvcrtd.dll",
    "msvcr80.dll",
    "msvcr90.dll",
    "msvcr100.dll",
    "ntdll.dll",
];
const CRT_SIGN: &[&str] = &[
    "msvcr70.dll",
    "msvcr71.dll",
    "msvcr110.dll",
    "msvcr120.dll",
    "msvcr120_app.dll",
    "ucrtbase.dll",
];

const NATIVE: &[Native] = &[
    nat(K32, "InterlockedIncrement", Kind::IlInc, None),
    nat(K32, "InterlockedDecrement", Kind::IlDec, None),
    nat(K32, "InterlockedExchange", Kind::IlXchg, None),
    // InterlockedCompareExchange is not bound: its inline CASAL path was no faster than the
    // translated `lock cmpxchg` (8.6-11.5 ns against 8.3-11.2 with bindings off, and 10.3 vs
    // 8.3 in one gate run): the never-slower rule leaves it to the x86 code.
    nat(K32, "InterlockedExchangeAdd", Kind::IlXadd, None),
    nat(NT, "RtlAllocateHeap", Kind::HAlloc, None),
    nat(NT, "RtlFreeHeap", Kind::HFree, None),
    nat(
        NT,
        "RtlReAllocateHeap",
        Kind::HReAlloc,
        Some("RtlRaiseStatus"),
    ),
    nat(NT, "RtlSizeHeap", Kind::HSize, None),
    nat(NT, "RtlValidateHeap", Kind::HValidate, None),
    nat(NT, "RtlDestroyHeap", Kind::HDestroy, None),
    nat(NT, "RtlGetUserInfoHeap", Kind::HUserInfo, None),
    nat(NT, "RtlSetUserValueHeap", Kind::HSetValue, None),
    nat(NT, "RtlSetUserFlagsHeap", Kind::HSetFlags, None),
    nat(NT, "RtlWalkHeap", Kind::HWalk, None),
    nat(CRT, "memcpy", Kind::CMemmove, None),
    nat(CRT, "memmove", Kind::CMemmove, None),
    nat(CRT, "memset", Kind::CMemset, None),
    nat(CRT, "memcmp", Kind::CMemcmp, None),
    nat(CRT, "memchr", Kind::CMemchr, None),
    nat(CRT, "strlen", Kind::CStrlen, None),
    nat(CRT, "strcmp", Kind::CStrcmp, None),
    nat(CRT_DIFF, "strncmp", Kind::CStrncmpDiff, None),
    nat(CRT_SIGN, "strncmp", Kind::CStrncmpSign, None),
    nat(CRT, "strchr", Kind::CStrchr, None),
    nat(CRT, "strrchr", Kind::CStrrchr, None),
    nat(CRT, "strcpy", Kind::CStrcpy, None),
    nat(CRT, "strcat", Kind::CStrcat, None),
    nat(CRT_PRINTF, "sprintf", Kind::CSprintf, None),
    nat(CRT_PRINTF, "vsprintf", Kind::CVsprintf, None),
    nat(CRT_PRINTF, "_snprintf", Kind::CSnprintf, None),
    nat(CRT_PRINTF, "_vsnprintf", Kind::CVsnprintf, None),
    nat(
        &["ucrtbase.dll"],
        "__stdio_common_vsprintf",
        Kind::CUcrtVsprintf,
        None,
    ),
    // msvcrt/msvcr70/71's `swprintf`/`vswprintf` and msvcr80+'s `_swprintf` are the legacy
    // forms without a count
    nat(CRT_PRINTF, "swprintf", Kind::CSwprintf, None),
    nat(CRT_PRINTF, "_swprintf", Kind::CSwprintf, None),
    nat(CRT_PRINTF, "vswprintf", Kind::CVswprintf, None),
    nat(CRT_PRINTF, "_snwprintf", Kind::CSnwprintf, None),
    nat(CRT_PRINTF, "_vsnwprintf", Kind::CVsnwprintf, None),
    nat(
        &["ucrtbase.dll"],
        "__stdio_common_vswprintf",
        Kind::CUcrtVswprintf,
        None,
    ),
    // every CRT whose printf family is bound (CRT_PRINTF, and ucrtbase)
    nat(CRT_PRINTF, "setlocale", Kind::CObsLocale, None),
    nat(CRT_PRINTF, "_wsetlocale", Kind::CObsWLocale, None),
    nat(&["ucrtbase.dll"], "setlocale", Kind::CObsLocale, None),
    nat(&["ucrtbase.dll"], "_wsetlocale", Kind::CObsWLocale, None),
    nat(CRT_PRINTF, "_set_output_format", Kind::CObsOutFmt, None),
    nat(
        CRT_MALLOC,
        "malloc",
        Kind::MMalloc,
        Some("_get_heap_handle"),
    ),
    nat(CRT_MALLOC, "free", Kind::MFree, Some("_get_heap_handle")),
    nat(
        CRT_MALLOC,
        "calloc",
        Kind::MCalloc,
        Some("_get_heap_handle"),
    ),
    nat(
        CRT_MALLOC,
        "realloc",
        Kind::MRealloc,
        Some("_get_heap_handle"),
    ),
    nat(CRT_MALLOC, "_msize", Kind::MMsize, Some("_get_heap_handle")),
    nat(NT, "RtlGetLastWin32Error", Kind::LastErr, None),
    nat(K32, "GetLastError", Kind::LastErr, None),
    nat(&["kernelbase.dll"], "GetLastError", Kind::LastErr, None),
    // N5: kernel32's are Wine's import thunks (jmp [iat]); the SList exports of kernel32 and
    // kernelbase are forwarders, so ntdll's are what every caller reaches
    nat(K32, "QueryPerformanceCounter", Kind::KQpc, None),
    // (NtQueryPerformanceCounter stays the system call: its bad-pointer statuses are the
    // kernel's, and it is the oracle the probe compares the native count with)
    nat(NT, "RtlQueryPerformanceCounter", Kind::KQpc, None),
    nat(NT, "RtlInterlockedPushEntrySList", Kind::KSlPush, None),
    nat(NT, "RtlInterlockedPopEntrySList", Kind::KSlPop, None),
    nat(NT, "RtlInterlockedFlushSList", Kind::KSlFlush, None),
    // N8: kernel32's are Wine's import thunks into kernelbase (bound like N5's)
    nat(K32_KB, "CompareStringA", Kind::KCmpA, None),
    nat(K32_KB, "CompareStringW", Kind::KCmpW, None),
    nat(K32_KB, "CompareStringEx", Kind::KCmpEx, None),
    nat(K32_KB, "lstrcmpA", Kind::KLstrA, None),
    nat(K32_KB, "lstrcmpiA", Kind::KLstriA, None),
    nat(K32_KB, "lstrcmpW", Kind::KLstrW, None),
    nat(K32_KB, "lstrcmpiW", Kind::KLstriW, None),
    // N9: wide strings (ntdll's wcscmp returns the difference, the CRTs' -1/0/1)
    nat(CRT, "wcslen", Kind::CWcslen, None),
    nat(NT, "wcscmp", Kind::CWcscmpDiff, None),
    nat(CRT_NO_NT, "wcscmp", Kind::CWcscmpSign, None),
    nat(CRT, "wcsncmp", Kind::CWcsncmp, None),
    nat(CRT, "_wcsicmp", Kind::CWcsicmp, None),
    nat(CRT, "_wcsnicmp", Kind::CWcsnicmp, None),
    nat(K32_KB, "CompareStringOrdinal", Kind::KCmpOrd, None),
    nat(NT, "RtlCompareUnicodeStrings", Kind::KRtlCmpUs, None),
    // N10: the INI reads are kernel32's own code
    nat(K32, "GetPrivateProfileStringA", Kind::KIniStrA, None),
    nat(K32, "GetPrivateProfileStringW", Kind::KIniStrW, None),
    nat(K32, "GetPrivateProfileIntA", Kind::KIniIntA, None),
    nat(K32, "GetPrivateProfileIntW", Kind::KIniIntW, None),
    // WX-2: `_strcmpi` and ucrtbase's `_o__stricmp`/`_o__strnicmp*` are the same addresses as
    // these (bound once, by address); ntdll's `_strnicmp` answers -1/0/1 on i386: not bound
    nat(CRT_NO_NT, "_stricmp", Kind::CStricmp, None),
    nat(CRT_NO_NT, "_stricmp_l", Kind::CStricmp, None),
    nat(CRT_NO_NT, "_strnicmp", Kind::CStrnicmp, None),
    nat(CRT_NO_NT, "_strnicmp_l", Kind::CStrnicmp, None),
    // vmmate's dsound (WX-7c): the export directory names the build (vmmate_dsound.dll),
    // build-module.py installs it as vmmate_dsound_x86.dll
    nat(VMM_DSOUND, "vmmate_dsound_mix", Kind::DsMix, None),
    // OPT-PLAT-RT item 7: i386 FAudio's kernels, reached through the glue of engine patch arm64ec/0082
    // (VMMATE_FAUDIO_NATIVE=1)
    nat(VMM_FAUDIO, "vmmate_faudio_kernel", Kind::FaMix, None),
];

/// Is a built-in family on? (read once; the heap family installs its memory backend)
fn family_on(f: Family) -> bool {
    static HEAP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static CRT_ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    match f {
        Family::Core => true,
        Family::Crt => {
            *CRT_ON.get_or_init(|| std::env::var("VMMATE_X86_NDLL_CRT").map_or(true, |v| v != "0"))
        }
        Family::CrtMem => {
            static MEM: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            family_on(Family::Crt)
                && *MEM.get_or_init(|| {
                    std::env::var("VMMATE_X86_NDLL_CRT_MEM").map_or(true, |v| v != "0")
                })
        }
        Family::CrtScan => {
            static SCAN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            family_on(Family::Crt)
                && *SCAN.get_or_init(|| {
                    std::env::var("VMMATE_X86_NDLL_CRT_SCAN").map_or(true, |v| v != "0")
                })
        }
        Family::CrtHeap => {
            static CH: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            family_on(Family::Heap)
                && *CH.get_or_init(|| {
                    std::env::var("VMMATE_X86_NDLL_CRT_HEAP").map_or(true, |v| v != "0")
                })
        }
        Family::CrtShort => {
            static SHORT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            family_on(Family::Crt)
                && *SHORT.get_or_init(|| {
                    std::env::var("VMMATE_X86_NDLL_CRT_SHORT").map_or(true, |v| v != "0")
                })
        }
        Family::Qpc => {
            static QPC: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *QPC.get_or_init(|| {
                let on = std::env::var("VMMATE_X86_NDLL_QPC").map_or(true, |v| v != "0");
                let f = if on {
                    ntdll_sym(c"NtQueryPerformanceCounter")
                } else {
                    0
                };
                crate::nkbase::set_nt_qpc(f);
                f != 0
            })
        }
        Family::Ini => {
            static INI: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *INI.get_or_init(|| {
                let on = std::env::var("VMMATE_X86_NDLL_INI").map_or(true, |v| v != "0");
                // the engine's DOS-to-unix name conversion (none: every call declines)
                let f = if on {
                    ntdll_sym(c"ntdll_get_unix_file_name")
                } else {
                    0
                };
                crate::nini::set_unix_name_fn(f);
                // the registry's IniFileMapping: files mapped there are declined
                if on {
                    crate::nini::init_windows_dir();
                    crate::nini::mapping::init(crate::nini::mapping::Fns {
                        open: ntdll_sym(c"NtOpenKeyEx"),
                        enumerate: ntdll_sym(c"NtEnumerateKey"),
                        set_info: ntdll_sym(c"NtSetInformationObject"),
                    });
                }
                on && f != 0
            })
        }
        Family::Audio => {
            static AUDIO: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *AUDIO.get_or_init(|| std::env::var("VMMATE_X86_NDLL_AUDIO").map_or(true, |v| v != "0"))
        }
        Family::CrtWide => {
            static WIDE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            family_on(Family::Crt)
                && *WIDE.get_or_init(|| {
                    std::env::var("VMMATE_X86_NDLL_CRT_WIDE").map_or(true, |v| v != "0")
                })
        }
        Family::CrtFold => {
            static FOLD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            family_on(Family::Crt)
                && *FOLD.get_or_init(|| {
                    std::env::var("VMMATE_X86_NDLL_CRT_FOLD").map_or(true, |v| v != "0")
                })
        }
        Family::Nls => {
            static NLS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *NLS.get_or_init(|| {
                if std::env::var("VMMATE_X86_NDLL_NLS").is_ok_and(|v| v == "0") {
                    return false;
                }
                // the process's default locales as ntdll.so keeps them (the user's decides
                // LOCALE_USER_DEFAULT; unknown: those calls decline)
                let f = ntdll_sym(c"NtQueryDefaultLocale");
                if f != 0 {
                    type NtQdl = unsafe extern "C" fn(u8, *mut u32) -> u32;
                    // SAFETY: ntdll.so's `NTSTATUS NtQueryDefaultLocale(BOOLEAN user, LCID *lcid)`
                    // (reads its process-wide defaults); host pointers.
                    let q = |user: u8| unsafe {
                        let f: NtQdl = std::mem::transmute(f as usize);
                        let mut l = 0u32;
                        if f(user, &mut l) == 0 { l } else { 0 }
                    };
                    crate::nnls::set_defaults(q(1), q(0));
                }
                true
            })
        }
        Family::SList => {
            static SL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *SL.get_or_init(|| std::env::var("VMMATE_X86_NDLL_SLIST").map_or(true, |v| v != "0"))
        }
        Family::Heap => *HEAP.get_or_init(|| {
            let on = std::env::var("VMMATE_X86_NDLL_HEAP").map_or(true, |v| v != "0");
            if on {
                crate::nheap::init(heap_vm());
            }
            on
        }),
    }
}

// ---- the native heap's virtual memory: the engine's ntdll.so (unix side, this process) ----

static NT_ALLOC: AtomicU64 = AtomicU64::new(0);
static NT_FREE: AtomicU64 = AtomicU64::new(0);
static NT_QUERY: AtomicU64 = AtomicU64::new(0);

/// A symbol of the engine's ntdll.so: in the global namespace, else in the loaded image whose
/// path ends in `/ntdll.so`. 0 if absent.
fn ntdll_sym(name: &std::ffi::CStr) -> u64 {
    // SAFETY: dyld queries and dlopen(RTLD_NOLOAD) of an image that is already loaded.
    unsafe {
        let mut f = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr());
        if f.is_null() {
            unsafe extern "C" {
                fn _dyld_image_count() -> u32;
                fn _dyld_get_image_name(i: u32) -> *const libc::c_char;
            }
            for i in 0.._dyld_image_count() {
                let p = _dyld_get_image_name(i);
                if p.is_null()
                    || !std::ffi::CStr::from_ptr(p)
                        .to_bytes()
                        .ends_with(b"/ntdll.so")
                {
                    continue;
                }
                let h = libc::dlopen(p, libc::RTLD_NOLOAD | libc::RTLD_LAZY);
                if !h.is_null() {
                    f = libc::dlsym(h, name.as_ptr());
                }
                break;
            }
        }
        f as u64
    }
}

type NtAlloc = unsafe extern "C" fn(usize, *mut usize, usize, *mut usize, u32, u32) -> u32;
type NtFree = unsafe extern "C" fn(usize, *mut usize, *mut usize, u32) -> u32;
type NtQuery = unsafe extern "C" fn(usize, usize, u32, *mut u8, usize, *mut usize) -> u32;
/// `GetCurrentProcess()`
const CURRENT_PROCESS: usize = usize::MAX;

fn heap_vm() -> crate::nheap::Vm {
    NT_ALLOC.store(ntdll_sym(c"NtAllocateVirtualMemory"), Ordering::Relaxed);
    NT_FREE.store(ntdll_sym(c"NtFreeVirtualMemory"), Ordering::Relaxed);
    NT_QUERY.store(ntdll_sym(c"NtQueryVirtualMemory"), Ordering::Relaxed);
    crate::nheap::Vm {
        alloc: |n| {
            let f = NT_ALLOC.load(Ordering::Relaxed);
            if f == 0 {
                return None;
            }
            // SAFETY: ntdll.so's NtAllocateVirtualMemory (the 64-bit unix entry point);
            // zero_bits 0x7fffffff keeps the region below 2 GiB, inside any i386 address space;
            // MEM_COMMIT|MEM_RESERVE, PAGE_READWRITE.
            unsafe {
                let f: NtAlloc = std::mem::transmute(f as usize);
                let (mut addr, mut size) = (0usize, n as usize);
                let st = f(
                    CURRENT_PROCESS,
                    &mut addr,
                    0x7fff_ffff,
                    &mut size,
                    0x3000,
                    0x04,
                );
                (st == 0 && addr != 0 && addr + size <= 1 << 31).then_some(addr as u32)
            }
        },
        free: |a| {
            let f = NT_FREE.load(Ordering::Relaxed);
            if f != 0 {
                // SAFETY: a region the alloc above returned (MEM_RELEASE).
                unsafe {
                    let f: NtFree = std::mem::transmute(f as usize);
                    let (mut addr, mut size) = (a as usize, 0usize);
                    f(CURRENT_PROCESS, &mut addr, &mut size, 0x8000);
                }
            }
        },
        readable: |a, n| guest_usable(u64::from(a), u64::from(n), false),
    }
}

/// Whether guest memory `[a, a + n)` is committed and readable (and writable when `write`) in
/// every region it spans: ntdll.so's NtQueryVirtualMemory, region by region (MemoryBasicInformation).
/// Readable: READONLY, READWRITE, EXECUTE_READ, EXECUTE_READWRITE; writable: READWRITE,
/// EXECUTE_READWRITE (not WRITECOPY); never NOACCESS or GUARD.
fn guest_usable(a: u64, n: u64, write: bool) -> bool {
    let mut f = NT_QUERY.load(Ordering::Relaxed);
    if f == 0 {
        f = ntdll_sym(c"NtQueryVirtualMemory");
        if f == 0 {
            return false;
        }
        NT_QUERY.store(f, Ordering::Relaxed);
    }
    let Some(end) = a.checked_add(n) else {
        return false;
    };
    // SAFETY: ntdll.so's NtQueryVirtualMemory.
    let query: NtQuery = unsafe { std::mem::transmute(f as usize) };
    let mut at = a;
    // a range spans a handful of regions at most (a heap block, a buffer across two
    // allocations); more is not a range a caller hands a native kernel
    for _ in 0..16 {
        // MEMORY_BASIC_INFORMATION (64-bit): BaseAddress, AllocationBase, AllocationProtect and
        // PartitionId, RegionSize (+24), State (+32), Protect (+36), Type (+40)
        let mut mbi = [0u8; 48];
        // SAFETY: as above, MemoryBasicInformation (class 0) into a 48-byte buffer.
        let st = unsafe {
            query(
                CURRENT_PROCESS,
                at as usize,
                0,
                mbi.as_mut_ptr(),
                48,
                std::ptr::null_mut(),
            )
        };
        let u64at = |o: usize| u64::from_le_bytes(mbi[o..o + 8].try_into().unwrap());
        let u32at = |o: usize| u32::from_le_bytes(mbi[o..o + 4].try_into().unwrap());
        let (base, size, state, prot) = (u64at(0), u64at(24), u32at(32), u32at(36));
        let mask = if write { 0x44 } else { 0x66 };
        if st != 0 || state != 0x1000 || prot & mask == 0 || prot & 0x101 != 0 {
            return false;
        }
        let Some(rend) = base.checked_add(size) else {
            return false;
        };
        if rend >= end {
            return true;
        }
        if rend <= at {
            return false;
        }
        at = rend;
    }
    false
}

/// A 32-bit guest's memory as the native dsound kernel reaches it (identity mapped): every
/// range probed through ntdll before use, copies of guest-written structures fault-safe
/// (vmmate-x86's xcopy), and no range past the guest's 4 GiB ever accepted.
struct GuestMem32;

impl vmmate_dsmix::Mem32 for GuestMem32 {
    fn read(&self, addr: u32, dst: &mut [u8]) -> bool {
        // inside a range probed by `usable` (the kernel's contract): the copy alone, fault-safe
        // should the guest unmap it meanwhile
        u64::from(addr) + dst.len() as u64 <= vmmate_dsmix::ADDR_END
            && vmmate_x86::jit::xcopy::copy(dst, u64::from(addr))
    }
    fn usable(&self, addr: u32, len: u32, write: bool) -> bool {
        u64::from(addr) + u64::from(len) <= vmmate_dsmix::ADDR_END
            && guest_usable(u64::from(addr), u64::from(len), write)
    }
    fn host(&self, addr: u32) -> *mut u8 {
        addr as usize as *mut u8
    }
}

// ---- providers: the C ABI of crates/vmmate-ndll-wine (LGPL), mirrored, never linked ----

/// ABI version this emulator speaks.
const PROVIDER_ABI: u32 = 1;
const NDLL_RETURN: u32 = 0;
const NDLL_TAIL: u32 = 2;

#[repr(C)]
struct NdllExport {
    module: *const std::ffi::c_char,
    name: *const std::ffi::c_char,
    id: u32,
    aux: [*const std::ffi::c_char; 2],
}

/// One call to a provider (layout shared with the provider's `NdllCall`).
#[repr(C)]
#[derive(Default)]
pub struct NdllCall {
    pub args: [u64; 4],
    pub teb32: u64,
    pub aux: [u64; 2],
    pub eax: u32,
    pub pop: u32,
    pub target: u64,
    pub arg0: u64,
    /// ABI 2: the guest ESP at the export's entry (it points at the return address; stack
    /// argument k at `esp + 4 + 4k`). A v1 provider reads the 80 bytes before it only.
    pub esp: u64,
    /// ABI 3: the slot-1 provider's per-thread block, as it left it on this thread's last call
    /// ([`ThreadHot`] keeps it; 0 for slot 0 and before the first call).
    pub thread: u64,
}

const _: () = {
    assert!(std::mem::size_of::<NdllCall>() == 96);
    assert!(std::mem::offset_of!(NdllCall, esp) == 80);
    assert!(std::mem::offset_of!(NdllCall, thread) == 88);
    assert!(std::mem::size_of::<NdllExport>() == 40);
    assert!(std::mem::size_of::<NdllHost>() == 40);
};

// ---- slot 1: the closed D3D provider (ABI 2; docs/designs/d3d-wow64-native.md item 5) ----

/// ABI version a slot-1 provider must speak.
const PROVIDER_ABI_OWN: u32 = 3;

/// What a slot-1 provider gets once at load (`vmm_ndll_host`, before any call): the only way it
/// touches guest memory. A guest access that faults comes back as -1 and unwinds the
/// provider's Rust normally (its locks released, its borrows ended), instead of leaving through
/// T1's landing pad past them.
#[repr(C)]
pub struct NdllHost {
    /// `size_of::<NdllHost>()`
    pub size: u32,
    /// `PROVIDER_ABI_OWN`
    pub abi: u32,
    /// Copy `n` guest bytes at `src` into `dst` (the provider's): 0, or -1 when a byte is not
    /// readable or the range is not below 4 GiB. A guard page stays armed (the fault is taken
    /// before Wine looks at it), so the guest's own touch raises it.
    pub copy_in: unsafe extern "C" fn(dst: *mut u8, src: u64, n: usize) -> i32,
    /// Copy `n` bytes at `src` (the provider's) into guest memory at `dst`: 0, or -1 when a
    /// byte is not writable or the range is not below 4 GiB. Wine resolves write watches,
    /// W^X flips and stack-guard growth first (and the JIT its write-protected code pages), so
    /// only a real access violation fails; bytes before it may be written.
    pub copy_out: unsafe extern "C" fn(dst: u64, src: *const u8, n: usize) -> i32,
    /// 1 when `addr` is a live slot-1 binding served natively (never dropped later), else 0:
    /// the device probe refuses native mode unless `vmm_w64_call` is.
    pub bound: unsafe extern "C" fn(addr: u64) -> i32,
    /// Slot-1 calls that never returned (a host fault outside the two copies landed on T1's
    /// pad, past the provider's frames, so its locks may still be held): non-zero from the
    /// faulting thread's next slot-1 call on. The provider checks it before taking any lock and
    /// then answers as a removed device.
    pub landed: unsafe extern "C" fn() -> u64,
}

static HOST: NdllHost = NdllHost {
    size: std::mem::size_of::<NdllHost>() as u32,
    abi: PROVIDER_ABI_OWN,
    copy_in: host_copy_in,
    copy_out: host_copy_out,
    bound: host_bound,
    landed: host_landed,
};

/// End of the guest addresses a provider's copy may reach (a 32-bit guest's 4 GiB; the host
/// heap of the unit tests lies above it).
#[cfg(not(test))]
const GUEST_END: u64 = 1 << 32;
#[cfg(test)]
const GUEST_END: u64 = u64::MAX;

/// A guest access that failed: not readable (writable), or not below the guest's end.
#[derive(Debug, PartialEq, Eq)]
pub struct GuestFault;

/// Fault-safe copy of guest memory `[src, src + dst.len())` below `end` into `dst`.
pub fn guest_copy_in(dst: &mut [u8], src: u64, end: u64) -> Result<(), GuestFault> {
    if src.checked_add(dst.len() as u64).is_none_or(|e| e > end) {
        return Err(GuestFault);
    }
    vmmate_x86::jit::xcopy::copy(dst, src)
        .then_some(())
        .ok_or(GuestFault)
}

/// Fault-safe copy of `src` into guest memory at `dst` below `end`.
pub fn guest_copy_out(dst: u64, src: &[u8], end: u64) -> Result<(), GuestFault> {
    if dst.checked_add(src.len() as u64).is_none_or(|e| e > end) {
        return Err(GuestFault);
    }
    vmmate_x86::jit::xcopy::store(dst, src)
        .then_some(())
        .ok_or(GuestFault)
}

/// Slot-1 calls: declined, landed on T1's pad (a fault outside the host copies), copies failed.
static OWN_DECLINES: AtomicU64 = AtomicU64::new(0);
static OWN_LANDINGS: AtomicU64 = AtomicU64::new(0);
static OWN_COPY_FAULTS: AtomicU64 = AtomicU64::new(0);

unsafe extern "C" fn host_copy_in(dst: *mut u8, src: u64, n: usize) -> i32 {
    if n == 0 {
        return 0;
    }
    if dst.is_null() {
        return -1;
    }
    // SAFETY: the provider's contract: `dst` is `n` writable bytes of its own.
    let d = unsafe { std::slice::from_raw_parts_mut(dst, n) };
    match guest_copy_in(d, src, GUEST_END) {
        Ok(()) => 0,
        Err(GuestFault) => {
            OWN_COPY_FAULTS.fetch_add(1, Ordering::Relaxed);
            -1
        }
    }
}

unsafe extern "C" fn host_copy_out(dst: u64, src: *const u8, n: usize) -> i32 {
    if n == 0 {
        return 0;
    }
    if src.is_null() {
        return -1;
    }
    // SAFETY: the provider's contract: `src` is `n` readable bytes of its own.
    let s = unsafe { std::slice::from_raw_parts(src, n) };
    match guest_copy_out(dst, s, GUEST_END) {
        Ok(()) => 0,
        Err(GuestFault) => {
            OWN_COPY_FAULTS.fetch_add(1, Ordering::Relaxed);
            -1
        }
    }
}

unsafe extern "C" fn host_landed() -> u64 {
    OWN_LANDINGS.load(Ordering::Relaxed)
}

unsafe extern "C" fn host_bound(addr: u64) -> i32 {
    (ON.load(Ordering::Relaxed)
        && lookup(addr).is_some_and(|b| {
            KINDS[b.kind.load(Ordering::Relaxed) as usize] == Kind::ProviderOwned
                && b.post.load(Ordering::Relaxed) == 0
                && !b.thunk.load(Ordering::Relaxed)
                && !b.dropped.load(Ordering::Relaxed)
        })) as i32
}

type ProviderCall = unsafe extern "C" fn(u32, *mut NdllCall) -> u32;

struct ProviderExport {
    module: String,
    name: String,
    id: u32,
    aux: [Option<String>; 2],
}

struct Provider {
    exports: Vec<ProviderExport>,
}

static PROVIDER: std::sync::OnceLock<Option<Provider>> = std::sync::OnceLock::new();
static PROVIDER_CALL: AtomicU64 = AtomicU64::new(0);

/// The directory this library was loaded from (the engine's lib/wine/aarch64-unix).
fn own_dir() -> Option<std::path::PathBuf> {
    // SAFETY: dladdr only reads loader data; the address is one of our functions.
    unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        if libc::dladdr(own_dir as *const () as *const libc::c_void, &mut info) == 0
            || info.dli_fname.is_null()
        {
            return None;
        }
        let f = std::ffi::CStr::from_ptr(info.dli_fname)
            .to_string_lossy()
            .into_owned();
        std::path::Path::new(&f).parent().map(|p| p.to_path_buf())
    }
}

fn cstring(p: *const std::ffi::c_char) -> Option<String> {
    // SAFETY: the provider's table holds NUL-terminated static strings (or null).
    (!p.is_null()).then(|| {
        // SAFETY: `p` is non-null here and the provider's strings are NUL-terminated statics
        unsafe { std::ffi::CStr::from_ptr(p) }
            .to_string_lossy()
            .into_owned()
    })
}

/// Load the LGPL provider (`vmmate_ndll_wine.so` beside this library). Absent or of another
/// ABI version: no provider bindings, everything else unchanged.
fn load_provider() -> Option<Provider> {
    let path = match std::env::var_os("VMMATE_X86_NDLL_WINE_LIB") {
        Some(p) => std::path::PathBuf::from(p),
        None => own_dir()?.join("vmmate_ndll_wine.so"),
    };
    let c = std::ffi::CString::new(path.to_string_lossy().as_bytes()).ok()?;
    // SAFETY: dlopen/dlsym of a library built for this ABI; symbols checked before use.
    unsafe {
        let h = libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        if h.is_null() {
            if TRACE.load(Ordering::Relaxed) {
                eprintln!("vmmate-x86: ndll: no provider at {}", path.display());
            }
            return None;
        }
        let sym = |n: &[u8]| libc::dlsym(h, n.as_ptr() as *const std::ffi::c_char);
        let (abi, exps, call) = (
            sym(b"vmm_ndll_abi\0"),
            sym(b"vmm_ndll_exports\0"),
            sym(b"vmm_ndll_call\0"),
        );
        if abi.is_null() || exps.is_null() || call.is_null() {
            return None;
        }
        let abi: extern "C" fn() -> u32 = std::mem::transmute(abi);
        if abi() != PROVIDER_ABI {
            eprintln!(
                "vmmate-x86: ndll: provider {} speaks ABI {}, not {PROVIDER_ABI}: not used",
                path.display(),
                abi()
            );
            return None;
        }
        let (n, exports) = read_exports(std::mem::transmute::<*mut libc::c_void, ExportsFn>(exps));
        let call: ProviderCall = std::mem::transmute(call);
        PROVIDER_CALL.store(call as usize as u64, Ordering::Relaxed);
        if TRACE.load(Ordering::Relaxed) {
            eprintln!(
                "vmmate-x86: ndll: provider {} ({n} exports)",
                path.display()
            );
        }
        Some(Provider { exports })
    }
}

fn provider() -> Option<&'static Provider> {
    PROVIDER.get_or_init(load_provider).as_ref()
}

type AbiFn = unsafe extern "C" fn() -> u32;
type ExportsFn = unsafe extern "C" fn(*mut u32) -> *const NdllExport;
type HostFn = unsafe extern "C" fn(*const NdllHost) -> u32;

/// A provider's export table (`vmm_ndll_exports`): its length and the rows with a module and a
/// name.
///
/// # Safety
/// `exps` is a provider's `vmm_ndll_exports`: `n` rows of NUL-terminated static strings.
unsafe fn read_exports(exps: ExportsFn) -> (u32, Vec<ProviderExport>) {
    let mut n = 0u32;
    // SAFETY: the caller's contract.
    let t = unsafe { exps(&mut n) };
    if t.is_null() {
        return (0, Vec::new());
    }
    let exports = (0..n as usize)
        .filter_map(|i| {
            // SAFETY: `n` rows (the caller's contract).
            let e = unsafe { &*t.add(i) };
            Some(ProviderExport {
                module: cstring(e.module)?.to_ascii_lowercase(),
                name: cstring(e.name)?,
                id: e.id,
                aux: [cstring(e.aux[0]), cstring(e.aux[1])],
            })
        })
        .collect();
    (n, exports)
}

/// Slot 1: the closed D3D provider (`libvmmate_d3d_ndll.dylib` beside this library, or
/// `VMMATE_X86_NDLL_D3D_LIB`), unless `VMMATE_D3D_WOW64_NATIVE=0` (default on). It is
/// dlopened like slot 0 and never linked: the LGPL slot-0 provider and the closed one share
/// nothing but this library's C ABI.
static PROVIDER_OWN: std::sync::OnceLock<Option<Provider>> = std::sync::OnceLock::new();
static PROVIDER_OWN_CALL: AtomicU64 = AtomicU64::new(0);

/// Instrumented builds only: have the loaded D3D provider write its PGO profile (its gen-only
/// `vmm_ndll_pgo_dump`; ProcessTerm, before Wine's _exit skips the profiler's own exit write).
#[cfg(all(vmmate_pgo_gen, target_os = "macos"))]
pub(crate) fn pgo_dump_provider() {
    let Some(path) = std::env::var_os("VMMATE_X86_NDLL_D3D_LIB")
        .map(std::path::PathBuf::from)
        .or_else(|| Some(own_dir()?.join("libvmmate_d3d_ndll.dylib")))
    else {
        return;
    };
    let Ok(c) = std::ffi::CString::new(path.to_string_lossy().as_bytes()) else {
        return;
    };
    // SAFETY: dlopen(RTLD_NOLOAD) of an image that is loaded or not (null then), and a symbol of type
    // extern "C" fn() when present.
    unsafe {
        let h = libc::dlopen(c.as_ptr(), libc::RTLD_NOLOAD | libc::RTLD_LAZY);
        if h.is_null() {
            return;
        }
        let f = libc::dlsym(h, c"vmm_ndll_pgo_dump".as_ptr());
        if !f.is_null() {
            std::mem::transmute::<*mut libc::c_void, extern "C" fn()>(f)();
        }
        libc::dlclose(h);
    }
}

fn load_own() -> Option<Provider> {
    if std::env::var("VMMATE_D3D_WOW64_NATIVE").is_ok_and(|v| v == "0") {
        return None;
    }
    let path = match std::env::var_os("VMMATE_X86_NDLL_D3D_LIB") {
        Some(p) => std::path::PathBuf::from(p),
        None => own_dir()?.join("libvmmate_d3d_ndll.dylib"),
    };
    let c = std::ffi::CString::new(path.to_string_lossy().as_bytes()).ok()?;
    // SAFETY: dlopen/dlsym of a library built for ABI 2; symbols checked before use, the ABI
    // version before any other call (own_from).
    unsafe {
        let h = libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        if h.is_null() {
            eprintln!("vmmate-x86: ndll: no D3D provider at {}", path.display());
            return None;
        }
        let sym = |n: &[u8]| libc::dlsym(h, n.as_ptr() as *const std::ffi::c_char);
        let s = [
            sym(b"vmm_ndll_abi\0"),
            sym(b"vmm_ndll_exports\0"),
            sym(b"vmm_ndll_call\0"),
            sym(b"vmm_ndll_host\0"),
        ];
        if s.iter().any(|p| p.is_null()) {
            eprintln!(
                "vmmate-x86: ndll: D3D provider {} lacks an vmm_ndll_* entry",
                path.display()
            );
            return None;
        }
        let p = own_from(
            std::mem::transmute::<*mut libc::c_void, AbiFn>(s[0]),
            std::mem::transmute::<*mut libc::c_void, ExportsFn>(s[1]),
            std::mem::transmute::<*mut libc::c_void, ProviderCall>(s[2]),
            std::mem::transmute::<*mut libc::c_void, HostFn>(s[3]),
        );
        if TRACE.load(Ordering::Relaxed) {
            eprintln!(
                "vmmate-x86: ndll: D3D provider {} ({} exports)",
                path.display(),
                p.as_ref().map_or(0, |p| p.exports.len())
            );
        }
        p
    }
}

/// Take a slot-1 provider from its four entry points: it must speak ABI 2 and accept [`HOST`];
/// otherwise nothing is registered.
///
/// # Safety
/// The four are one provider's `vmm_ndll_*` functions with the ABI 2 layouts.
unsafe fn own_from(
    abi: AbiFn,
    exps: ExportsFn,
    call: ProviderCall,
    host: HostFn,
) -> Option<Provider> {
    // SAFETY: the caller's contract.
    let v = unsafe { abi() };
    if v != PROVIDER_ABI_OWN {
        eprintln!(
            "vmmate-x86: ndll: D3D provider speaks ABI {v}, not {PROVIDER_ABI_OWN}: not used"
        );
        return None;
    }
    // SAFETY: as above; HOST is static.
    if unsafe { host(&HOST) } != 0 {
        eprintln!("vmmate-x86: ndll: D3D provider refused the host table: not used");
        return None;
    }
    // SAFETY: as above.
    let (_, exports) = unsafe { read_exports(exps) };
    PROVIDER_OWN_CALL.store(call as usize as u64, Ordering::Relaxed);
    Some(Provider { exports })
}

fn provider_own() -> Option<&'static Provider> {
    PROVIDER_OWN.get_or_init(load_own).as_ref()
}

/// A guest thread's state that its native calls read on every call, kept in its XtThread rather
/// than in thread-locals: a Mach-O thread-local access is a call into dyld (`_tlv_get_addr`,
/// visible in a game's samples). The call reaches it from the state pointer it has.
#[derive(Default)]
pub struct ThreadHot {
    /// Inside a slot-1 provider call: still set at the next call's entry means the last one
    /// never returned (a host fault outside the host copies landed on T1's pad).
    in_own: bool,
    /// The slot-1 provider's per-thread block for this thread ([`NdllCall::thread`]).
    provider: u64,
    /// This thread's native-heap cache ([`nheap::hfb`]; 0: not looked up yet, or looked up on an
    /// exiting thread, whose calls then go through the thread-local each time).
    heap: u64,
}

impl ThreadHot {
    /// This thread's native-heap cache: looked up once per thread, then a load.
    fn heap(&mut self) -> nheap::Tc {
        if self.heap == 0 {
            self.heap = nheap::hfb();
        }
        // SAFETY: 0 or what nheap::hfb returned on this thread (a ThreadHot is its thread's own).
        unsafe { nheap::Tc::from_hfb(self.heap) }
    }
}

/// One slot-1 call of binding `b` entered with guest ESP `esp` (the return address): the first
/// four stack arguments read fault-safe, the provider called with ABI 3's `NdllCall`.
fn own_call(b: &Binding, esp: u64, teb32: u64, hot: &mut ThreadHot) -> Outcome {
    if std::mem::replace(&mut hot.in_own, true) {
        OWN_LANDINGS.fetch_add(1, Ordering::Relaxed);
    }
    let r = own_call_in(b, esp, teb32, &mut hot.provider);
    hot.in_own = false;
    if matches!(r, Outcome::Decline) {
        OWN_DECLINES.fetch_add(1, Ordering::Relaxed);
    }
    r
}

fn own_call_in(b: &Binding, esp: u64, teb32: u64, provider: &mut u64) -> Outcome {
    let f = PROVIDER_OWN_CALL.load(Ordering::Relaxed);
    if f == 0 {
        return Outcome::Decline;
    }
    let Some(p) = esp.checked_add(4) else {
        return Outcome::Decline;
    };
    let mut a = [0u8; 16];
    if guest_copy_in(&mut a, p, GUEST_END).is_err() {
        // the stack may end within the four words (a method with fewer arguments at the top
        // of its stack): the words that are there, the rest 0; none at all declines
        a = [0; 16];
        for k in 0..4 {
            let w = &mut a[4 * k..4 * k + 4];
            if p.checked_add(4 * k as u64)
                .is_none_or(|q| guest_copy_in(w, q, GUEST_END).is_err())
            {
                if k == 0 {
                    return Outcome::Decline;
                }
                break;
            }
        }
    }
    let w = |k: usize| u32::from_le_bytes(a[4 * k..4 * k + 4].try_into().unwrap()) as u64;
    let mut c = NdllCall {
        args: [w(0), w(1), w(2), w(3)],
        teb32,
        aux: [
            b.aux[0].load(Ordering::Relaxed) as u64,
            b.aux[1].load(Ordering::Relaxed) as u64,
        ],
        esp,
        thread: *provider,
        ..Default::default()
    };
    // SAFETY: set from a slot-1 provider's `vmm_ndll_call` (ABI 3 checked, own_from); it
    // touches guest memory only through HOST.
    let r = unsafe {
        let f: ProviderCall = std::mem::transmute(f as usize);
        f(b.pid.load(Ordering::Relaxed), &mut c)
    };
    *provider = c.thread;
    match r {
        NDLL_RETURN => Outcome::Return {
            eax: c.eax,
            pop: c.pop,
        },
        NDLL_TAIL if c.target >> 32 == 0 && c.target != 0 => Outcome::Jump {
            target: c.target as u32,
        },
        _ => Outcome::Decline,
    }
}

/// One bound export. The entry window `[addr - PRE, addr + POST)` is compared with the bytes
/// it had when the image was mapped (relocated bytes masked out) before every native call.
struct Binding {
    addr: AtomicU32,
    kind: AtomicU32,
    /// the provider's handler id (`Kind::Provider`)
    pid: AtomicU32,
    /// addresses the implementation needs (the provider's `aux` exports)
    aux: [AtomicU32; 2],
    head: [AtomicU64; 2],
    mask: [AtomicU64; 2],
    off: AtomicBool,
    hits: AtomicU64,
    declines: AtomicU64,
    unbound: AtomicU64,
    /// the adaptive window ([`adapt`]): calls and declines since the last verdict
    win_calls: AtomicU32,
    win_declines: AtomicU32,
    /// unbound for the rest of the process (declined too often)
    dropped: AtomicBool,
    /// 0: the export's entry; 2: after its hot-patch `mov edi,edi` / 2-byte nop (a hot-patch
    /// hook calls the original there, the state is the entry's); 5: after `push ebp; mov ebp,
    /// esp` (a Detours-style trampoline jumps back there: the frame is set up)
    post: AtomicU32,
    /// an import thunk (its native code stands for the slot's bind-time export)
    thunk: AtomicBool,
}

const PRE: u32 = 5;
// the window is 16 bytes; first_bytes(PRE) shifts by 8 * PRE
const _: () = assert!(PRE < 16);
const CAP: usize = 1 << 16;
const SLOTS: usize = 1 << 18;

static ON: AtomicBool = AtomicBool::new(false);
static CENSUS: AtomicBool = AtomicBool::new(false);
static INIT: std::sync::Once = std::sync::Once::new();
/// Open-addressing table: guest address << 32 | (binding index + 1); 0 = empty.
static TABLE: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static BINDS: std::sync::OnceLock<Box<[Binding]>> = std::sync::OnceLock::new();
static COUNT: AtomicU32 = AtomicU32::new(0);
/// Names for the report, by binding index; registration only (never on the call path).
static NAMES: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Images already bound (base addresses).
static IMAGES: Mutex<Vec<(u32, String)>> = Mutex::new(Vec::new());
/// Exit addresses (T2) waiting to be registered with the translation cache, and native
/// bindings (T1/T0, `None`: an exit).
static PENDING: Mutex<Vec<(u64, Option<NativeBind>)>> = Mutex::new(Vec::new());
/// `VMMATE_X86_NDLL_T0=0`: T1 calls without the inline fast paths. (The PoC's run-loop
/// dispatch, T2, serves only the census now: it had no fault landing pad.)
static NO_T0: AtomicBool = AtomicBool::new(false);
static PENDING_ANY: AtomicBool = AtomicBool::new(false);

fn binds() -> &'static [Binding] {
    BINDS.get_or_init(|| {
        let v: Box<[Binding]> = (0..CAP)
            .map(|_| Binding {
                addr: AtomicU32::new(0),
                kind: AtomicU32::new(0),
                pid: AtomicU32::new(0),
                aux: [AtomicU32::new(0), AtomicU32::new(0)],
                head: [AtomicU64::new(0), AtomicU64::new(0)],
                mask: [AtomicU64::new(0), AtomicU64::new(0)],
                off: AtomicBool::new(false),
                hits: AtomicU64::new(0),
                declines: AtomicU64::new(0),
                unbound: AtomicU64::new(0),
                win_calls: AtomicU32::new(0),
                win_declines: AtomicU32::new(0),
                dropped: AtomicBool::new(false),
                post: AtomicU32::new(0),
                thunk: AtomicBool::new(false),
            })
            .collect();
        // aux words point into it: generated code may hold such addresses only relocated
        let lo = v.as_ptr() as u64;
        vmmate_x86::jit::hostscan::register_range(lo, lo + std::mem::size_of_val(&*v) as u64);
        v
    })
}

fn hash(a: u32) -> usize {
    ((a as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 46) as usize & (SLOTS - 1)
}

fn lookup(a: u64) -> Option<&'static Binding> {
    if a >> 32 != 0 {
        return None;
    }
    let a = a as u32;
    let mut i = hash(a);
    loop {
        let v = TABLE[i].load(Ordering::Acquire);
        if v == 0 {
            return None;
        }
        if (v >> 32) as u32 == a {
            return binds().get((v as u32 - 1) as usize);
        }
        i = (i + 1) & (SLOTS - 1);
    }
}

/// Is native binding (or the census) on? Reads the switches once.
pub fn enabled() -> bool {
    INIT.call_once(|| {
        let census = std::env::var("VMMATE_X86_NDLL_CENSUS").is_ok_and(|v| v == "1");
        let on = census || std::env::var("VMMATE_X86_NDLL").map_or(true, |v| v != "0");
        CENSUS.store(census, Ordering::Relaxed);
        ON.store(on, Ordering::Relaxed);
        TRACE.store(
            std::env::var_os("VMMATE_X86_NDLL_TRACE").is_some(),
            Ordering::Relaxed,
        );
        NO_T0.store(
            std::env::var("VMMATE_X86_NDLL_T0").is_ok_and(|v| v == "0"),
            Ordering::Relaxed,
        );
        COUNTING.store(
            census
                || std::env::var_os("VMMATE_X86_NDLL_STATS").is_some()
                || std::env::var_os("VMMATE_X86_STATS").is_some(),
            Ordering::Relaxed,
        );
    });
    ON.load(Ordering::Relaxed)
}

static TRACE: AtomicBool = AtomicBool::new(false);

/// Bindings or the image trace (`VMMATE_X86_NDLL_TRACE`) on.
pub fn active() -> bool {
    enabled() || TRACE.load(Ordering::Relaxed)
}

// ---- guest memory (guest pointers are host pointers in WoW64 processes) ----

fn rd32(a: u32) -> u32 {
    // SAFETY: callers pass addresses inside a mapped image or a guest object the guest handed
    // to the export (as the x86 code would dereference it).
    unsafe { std::ptr::read_unaligned(a as usize as *const u32) }
}
fn rd16(a: u32) -> u16 {
    // SAFETY: as rd32.
    unsafe { std::ptr::read_unaligned(a as usize as *const u16) }
}
fn rd8(a: u32) -> u8 {
    // SAFETY: as rd32.
    unsafe { *(a as usize as *const u8) }
}
fn wr32(a: u32, v: u32) {
    // SAFETY: as rd32 (a guest object the export writes).
    unsafe { std::ptr::write_unaligned(a as usize as *mut u32, v) }
}
fn atomic32(a: u32) -> &'static AtomicU32 {
    // SAFETY: 4-byte aligned (checked by callers) guest memory, live for the call.
    unsafe { AtomicU32::from_ptr(a as usize as *mut u32) }
}
/// Stack argument `k` of a stdcall/cdecl export entered with ESP = `sp` (the return address).
fn arg(sp: u32, k: u32) -> u32 {
    rd32(sp + 4 + 4 * k)
}

// ---- images ----

struct Export {
    name: String,
    rva: u32,
}

/// The module name and code exports of the i386 image at `base` (PE32; forwarders and exports
/// outside executable sections skipped).
fn exports(base: u32) -> Option<(String, Vec<Export>)> {
    if rd16(base) != 0x5a4d {
        return None;
    }
    let nt = base + rd32(base + 0x3c);
    if rd32(nt) != 0x4550 || rd16(nt + 4) != 0x14c {
        return None;
    }
    let nsec = rd16(nt + 6) as u32;
    let opt = nt + 24;
    let optsize = rd16(nt + 20) as u32;
    if rd16(opt) != 0x10b {
        return None;
    }
    let (edir, esize) = (rd32(opt + 96), rd32(opt + 100));
    if edir == 0 {
        return None;
    }
    let secs = opt + optsize;
    let exec = |rva: u32| {
        (0..nsec).any(|k| {
            let s = secs + 40 * k;
            let (va, vs, ch) = (rd32(s + 12), rd32(s + 8), rd32(s + 36));
            ch & 0x2000_0000 != 0 && rva >= va && rva < va + vs
        })
    };
    let e = base + edir;
    let cstr = |a: u32| {
        let mut s = Vec::new();
        let mut p = a;
        while s.len() < 256 {
            let c = rd8(p);
            if c == 0 {
                break;
            }
            s.push(c);
            p += 1;
        }
        String::from_utf8_lossy(&s).into_owned()
    };
    let module = cstr(base + rd32(e + 12)).to_ascii_lowercase();
    let (nnames, funcs, names, ords) = (rd32(e + 24), rd32(e + 28), rd32(e + 32), rd32(e + 36));
    let mut out = Vec::new();
    for k in 0..nnames.min(65536) {
        let name = cstr(base + rd32(base + names + 4 * k));
        let ord = rd16(base + ords + 2 * k) as u32;
        let rva = rd32(base + funcs + 4 * ord);
        if (rva >= edir && rva < edir + esize) || !exec(rva) {
            continue;
        }
        out.push(Export { name, rva });
    }
    Some((module, out))
}

/// The bits of the 16-byte window `[lo, hi)` (read as a little-endian u128, byte `k` at bits
/// `8k..8k+8`) that base relocations of the image at `base` may change.
fn reloc_mask(base: u32, lo: u32, hi: u32) -> u128 {
    let nt = base + rd32(base + 0x3c);
    let opt = nt + 24;
    let (rdir, rsize) = (rd32(opt + 136), rd32(opt + 140));
    let mut mask = 0u128;
    if rdir == 0 {
        return mask;
    }
    let mut p = base + rdir;
    let end = p + rsize;
    while p + 8 <= end {
        let (page, size) = (rd32(p), rd32(p + 4));
        if size < 8 {
            break;
        }
        if base + page + 0x1000 + 8 > lo && base + page < hi {
            for k in 0..(size - 8) / 2 {
                let e = rd16(p + 8 + 2 * k);
                if e >> 12 == 3 {
                    mask |= reloc_bits(lo, hi, base + page + (e & 0xfff) as u32);
                }
            }
        }
        p += size;
    }
    mask
}

/// The bits of byte `k` of an entry window (16 bytes read as a little-endian u128).
const fn byte_bits(k: u32) -> u128 {
    0xffu128 << (8 * k)
}

/// The bits of the first `n` (< 16) bytes of an entry window.
const fn first_bytes(n: u32) -> u128 {
    (1u128 << (8 * n)) - 1
}

/// The compare mask of a binding `post` bytes after the export's entry: the bytes relocations
/// leave alone (`reloc`: the bits they may change) and, after the entry, not the window's
/// first PRE bytes, which a hook rewrites (Detours' `E9 rel32` over entry..+4; a hot patch's
/// long jump at entry-5 and `EB F9` over the entry's 2-byte nop).
fn window_keep(reloc: u128, post: u32) -> u128 {
    if post == 0 {
        !reloc
    } else {
        !reloc & !first_bytes(PRE)
    }
}

/// The window bits (the window `[lo, hi)`, at most 16 bytes) that a HIGHLOW relocation of the
/// dword at `at` may change: 8 bits per byte of it inside the window.
fn reloc_bits(lo: u32, hi: u32, at: u32) -> u128 {
    (at..at.saturating_add(4))
        .filter(|&b| b >= lo && b < hi)
        .fold(0, |m, b| m | byte_bits(b - lo))
}

fn read_window(addr: u32) -> u128 {
    // SAFETY: the window lies in the mapped image (entry padding precedes every export).
    unsafe { std::ptr::read_unaligned((addr - PRE) as usize as *const u128) }
}

fn bind(base: u32, name: &str, rva: u32, kind: Kind, pid: u32, aux: [u32; 2], t0: Intrinsic) {
    bind_at(base, name, rva, kind, pid, aux, t0, 0);
}

/// The binding switches, read once per process: `bind_at` runs for every bound export at
/// launch, and each `std::env` read takes the environment lock and scans environ.
struct BindEnv {
    /// VMMATE_X86_NDLL_LIST set: print each bound export.
    list: bool,
    /// VMMATE_X86_NDLL_OFF: comma-separated export names bound off.
    off: Option<String>,
}

fn bind_env() -> &'static BindEnv {
    static ENV: std::sync::OnceLock<BindEnv> = std::sync::OnceLock::new();
    ENV.get_or_init(|| BindEnv {
        list: std::env::var_os("VMMATE_X86_NDLL_LIST").is_some(),
        off: std::env::var("VMMATE_X86_NDLL_OFF").ok(),
    })
}

#[allow(
    clippy::too_many_arguments,
    reason = "one binding record: its fields are independent values"
)]
fn bind_at(
    base: u32,
    name: &str,
    rva: u32,
    kind: Kind,
    pid: u32,
    aux: [u32; 2],
    t0: Intrinsic,
    post: u32,
) {
    let addr = base + rva;
    if lookup(addr as u64).is_some() {
        return;
    }
    let idx = COUNT.fetch_add(1, Ordering::Relaxed) as usize;
    let Some(b) = binds().get(idx) else {
        return;
    };
    let env = bind_env();
    // VMMATE_X86_NDLL_LIST=1: the bound exports (the perf gate compares only their lines)
    if env.list {
        eprintln!("vmmate-x86: ndll bound {name}");
    }
    // a post-prologue binding is reached through a hook's trampoline after the entry was
    // patched: only the bytes from the binding's own address on must be unchanged
    let keep = window_keep(reloc_mask(base, addr - PRE, addr - PRE + 16), post);
    let head = read_window(addr) & keep;
    b.addr.store(addr, Ordering::Relaxed);
    b.kind.store(kind as u32, Ordering::Relaxed);
    b.pid.store(pid, Ordering::Relaxed);
    b.aux[0].store(aux[0], Ordering::Relaxed);
    b.aux[1].store(aux[1], Ordering::Relaxed);
    b.head[0].store(head as u64, Ordering::Relaxed);
    b.head[1].store((head >> 64) as u64, Ordering::Relaxed);
    b.mask[0].store(keep as u64, Ordering::Relaxed);
    b.mask[1].store((keep >> 64) as u64, Ordering::Relaxed);
    let off = env
        .off
        .as_deref()
        .is_some_and(|v| v.split(',').any(|x| x == name));
    b.off.store(off, Ordering::Relaxed);
    b.post.store(post, Ordering::Relaxed);
    b.thunk.store(thunk_operand(addr) != 0, Ordering::Relaxed);
    {
        let mut n = NAMES.lock().unwrap();
        if n.len() <= idx {
            n.resize(idx + 1, String::new());
        }
        n[idx] = name.to_string();
    }
    let mut i = hash(addr);
    loop {
        if TABLE[i]
            .compare_exchange(
                0,
                (addr as u64) << 32 | (idx as u64 + 1),
                Ordering::Release,
                Ordering::Relaxed,
            )
            .is_ok()
        {
            break;
        }
        i = (i + 1) & (SLOTS - 1);
    }
    let native =
        (kind != Kind::Count && (!off || kind.owns_state() || kind.observer())).then(|| {
            let t0 = if NO_T0.load(Ordering::Relaxed) {
                Intrinsic::None
            } else {
                t0
            };
            // every implementation reads only its arguments and memory-resident state fields
            // (the lean stub still stores the guest GPRs, so `cpu.gpr` is current for reading);
            // the built-ins skip the binding table walk of t1_call. A post-prologue binding
            // after the frame pops it (EBP, ESP): the full stub, which reloads the registers.
            let leaf = post != 5;
            let builtin = matches!(
                kind,
                Kind::IlInc
                    | Kind::IlDec
                    | Kind::IlXchg
                    | Kind::IlCmpXchg
                    | Kind::IlXadd
                    | Kind::LastErr
            );
            if matches!(
                t0,
                Intrinsic::HeapAlloc
                    | Intrinsic::HeapFree
                    | Intrinsic::CrtMalloc
                    | Intrinsic::CrtFree
            ) {
                let _ = vmmate_x86::jit::native::HEAP_T0.set(nheap::t0_registration());
            }
            let provider = match kind {
                Kind::Provider => "provider",
                Kind::ProviderOwned => "provider_own",
                _ => "xtajit",
            };
            NativeBind {
                f: match kind {
                    Kind::Body => None,
                    // the critical-section paths are complete inline: what they leave (contention,
                    // waiters) the provider would decline too, so straight to Wine's x86 code
                    _ if matches!(
                        t0,
                        Intrinsic::EnterCriticalSection
                            | Intrinsic::LeaveCriticalSection
                            | Intrinsic::TryEnterCriticalSection
                    ) =>
                    {
                        None
                    }
                    _ if post != 0 => Some(t1_call as vmmate_x86::jit::native::NativeFn),
                    _ if builtin => Some(t1_leaf as vmmate_x86::jit::native::NativeFn),
                    Kind::Provider => Some(t1_prov as vmmate_x86::jit::native::NativeFn),
                    Kind::ProviderOwned => Some(t1_own as vmmate_x86::jit::native::NativeFn),
                    _ if kind.fast() => fast_fn(kind),
                    _ => Some(t1_call as vmmate_x86::jit::native::NativeFn),
                },
                ctx: idx as u64,
                intrinsic: t0,
                leaf,
                head,
                keep,
                // CRT malloc: the word holding the guest address of the CRT's heap-handle
                // variable; the post-prologue peeks: the span map
                aux: if post != 0 || t0 == Intrinsic::PeekNativeArg2 {
                    nheap::spanmap_addr()
                } else {
                    &b.aux[1] as *const AtomicU32 as u64
                },
                thunk: thunk_operand(addr),
                thunk_expect: 0,
                stable_id: NativeBind::stable_id_of(provider, name, kind as u32, post, builtin),
            }
        });
    if kind == Kind::Body && native.is_none_or(|n| n.intrinsic == Intrinsic::None) {
        // nothing native to run (T0 off): leave the export alone
        return;
    }
    if let Some(nb) = native.filter(|n| n.thunk != 0) {
        // an import thunk: its native code stands for the export its slot names, known by
        // name now (the import descriptor) and by address once that export's image is bound
        // (resolve_thunks); the slot is compared with that address on every call
        let op = rd32(nb.thunk as u32);
        if let Some((m, f)) = slot_rvas(base, op).find_map(|rva| import_of(base, rva)) {
            let mut t = THUNKS.lock().unwrap();
            // (bounded: an import whose module never loads waits for nothing)
            if t.len() < THUNKS_CAP {
                t.push((addr, nb, m, f));
            }
        }
        return;
    }
    PENDING.lock().unwrap().push((addr as u64, native));
    PENDING_ANY.store(true, Ordering::Release);
}

/// Import thunks waiting for the address of the export their slot names: (thunk, binding,
/// module, function).
static THUNKS: Mutex<Vec<(u32, NativeBind, String, String)>> = Mutex::new(Vec::new());
/// Bound images by module name (lower case).
static MODULES: Mutex<Vec<(String, u32)>> = Mutex::new(Vec::new());

const THUNKS_CAP: usize = 1024;

thread_local! {
    /// The image being bound is already relocated (found by `first_run`, not announced by
    /// the map notification, which comes before the loader relocates it).
    static RELOCATED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Candidate RVAs of an import slot from a thunk's operand, which holds the slot's address at
/// the image's preferred base before relocation (the map notification) or at `base` after it
/// (`first_run`): that one first, the other after (the caller keeps the first that is an
/// import slot).
fn slot_rvas(base: u32, operand: u32) -> impl Iterator<Item = u32> {
    let nt = base + rd32(base + 0x3c);
    let (pref, size) = (rd32(nt + 24 + 28), rd32(nt + 24 + 56));
    let order = if RELOCATED.with(|r| r.get()) {
        [base, pref]
    } else {
        [pref, base]
    };
    order
        .into_iter()
        .map(move |b| operand.wrapping_sub(b))
        .filter(move |&rva| rva < size)
}

/// The import (module in lower case, function) an IAT slot at `rva` of the image at `base`
/// names; None for an ordinal import or a slot outside every descriptor.
fn import_of(base: u32, rva: u32) -> Option<(String, String)> {
    let opt = base + rd32(base + 0x3c) + 24;
    let (idir, isize) = (rd32(opt + 104), rd32(opt + 108));
    if idir == 0 {
        return None;
    }
    let cstr = |a: u32| {
        let mut v = Vec::new();
        while v.len() < 256 && rd8(a + v.len() as u32) != 0 {
            v.push(rd8(a + v.len() as u32));
        }
        String::from_utf8_lossy(&v).into_owned()
    };
    for d in (0..isize / 20).map(|k| base + idir + 20 * k) {
        let (oft, name, ft) = (rd32(d), rd32(d + 12), rd32(d + 16));
        if ft == 0 {
            break;
        }
        if rva < ft || !(rva - ft).is_multiple_of(4) {
            continue;
        }
        let k = (rva - ft) / 4;
        // the slot must lie within this descriptor's table (zero-terminated)
        let names = if oft != 0 { oft } else { ft };
        if (0..=k).any(|i| rd32(base + names + 4 * i) == 0) {
            continue;
        }
        let e = rd32(base + names + 4 * k);
        if e & 0x8000_0000 != 0 {
            return None;
        }
        return Some((cstr(base + name).to_ascii_lowercase(), cstr(base + e + 2)));
    }
    None
}

/// The address of `module!name` among the bound images, following forwarders; None when its
/// module is not bound (yet) or the export is unknown.
fn export_addr(module: &str, name: &str) -> Option<u32> {
    let (mut module, mut name) = (module.to_string(), name.to_string());
    for _ in 0..4 {
        let base = MODULES
            .lock()
            .unwrap()
            .iter()
            .rfind(|(m, _)| *m == module)
            .map(|&(_, b)| b)?;
        let opt = base + rd32(base + 0x3c) + 24;
        let (edir, esize) = (rd32(opt + 96), rd32(opt + 100));
        if edir == 0 {
            return None;
        }
        let e = base + edir;
        let (nnames, funcs, names, ords) = (rd32(e + 24), rd32(e + 28), rd32(e + 32), rd32(e + 36));
        let want = name.as_bytes();
        let k = (0..nnames.min(65536)).find(|&k| {
            let a = base + rd32(base + names + 4 * k);
            (0..want.len() as u32).all(|i| rd8(a + i) == want[i as usize])
                && rd8(a + want.len() as u32) == 0
        })?;
        let rva = rd32(base + funcs + 4 * rd16(base + ords + 2 * k) as u32);
        if rva < edir || rva >= edir + esize {
            return Some(base + rva);
        }
        // a forwarder: "module.function"
        let mut v = Vec::new();
        while v.len() < 256 && rd8(base + rva + v.len() as u32) != 0 {
            v.push(rd8(base + rva + v.len() as u32));
        }
        let f = String::from_utf8_lossy(&v).into_owned();
        let (m, n) = f.split_once('.')?;
        if n.starts_with('#') {
            return None;
        }
        module = format!("{}.dll", m.to_ascii_lowercase());
        name = n.to_string();
    }
    None
}

/// Register the import thunks whose slot's export is now known: bound, with its address as
/// the binding's `thunk_expect`. One whose export resolved but is not bound stays unbound.
fn resolve_thunks() {
    let mut t = THUNKS.lock().unwrap();
    if t.is_empty() {
        return;
    }
    let mut ready = Vec::new();
    t.retain(|(addr, nb, m, f)| match export_addr(m, f) {
        None => true,
        Some(target) => {
            if target != *addr && lookup(target as u64).is_some() {
                ready.push((
                    *addr as u64,
                    Some(NativeBind {
                        thunk_expect: target as u64,
                        ..*nb
                    }),
                ));
            }
            false
        }
    });
    drop(t);
    if !ready.is_empty() {
        PENDING.lock().unwrap().extend(ready);
        PENDING_ANY.store(true, Ordering::Release);
    }
}

/// The address of the slot operand when the code at `addr` is an import thunk: Wine's
/// `-import` stubs (`mov edi,edi; push ebp; mov ebp,esp; pop ebp; jmp [slot]`) or a bare
/// `jmp [slot]`; else 0.
fn thunk_operand(addr: u32) -> u64 {
    if rd16(addr) == 0x25ff {
        return addr as u64 + 2;
    }
    let prologue = [0x8b, 0xff, 0x55, 0x8b, 0xec, 0x5d, 0xff, 0x25];
    if (0..8u32).all(|k| rd8(addr + k) == prologue[k as usize]) {
        return addr as u64 + 8;
    }
    0
}

/// T1 entry of the built-ins (leaf: arguments from the guest stack at `esp`, no guest
/// registers; `rflags` lives in memory, so TF is current).
unsafe extern "C" fn t1_leaf(
    st: *mut CpuState,
    esp: u64,
    _ecx: u64,
    _edx: u64,
    ctx: u64,
) -> NativeRet {
    vmmate_bstats::unix::add(vmmate_bstats::col::T1, 1);
    let Some(b) = binds().get(ctx as usize) else {
        return NativeRet::decline();
    };
    // SAFETY: the stub passes the running thread's state; only memory-resident fields are read.
    if unsafe { (*st).flags.rflags } & vmmate_x86::state::fl::TF != 0 {
        return NativeRet::decline();
    }
    let kind = KINDS[b.kind.load(Ordering::Relaxed) as usize];
    if kind == Kind::LastErr {
        // TEB (32-bit) LastErrorValue at +0x34; fs_base lives in the state's memory
        // SAFETY: as above.
        return NativeRet::ret(rd32(unsafe { (*st).fs_base } as u32 + 0x34), 0);
    }
    let esp = esp as u32;
    let arg = |k: u32| rd32(esp + 4 + 4 * k);
    let a0 = arg(0);
    if a0 & 3 != 0 {
        return NativeRet::decline();
    }
    let w = atomic32(a0);
    let r = match kind {
        Kind::IlInc => NativeRet::ret(w.fetch_add(1, Ordering::SeqCst).wrapping_add(1), 4),
        Kind::IlDec => NativeRet::ret(w.fetch_sub(1, Ordering::SeqCst).wrapping_sub(1), 4),
        Kind::IlXchg => NativeRet::ret(w.swap(arg(1), Ordering::SeqCst), 8),
        Kind::IlXadd => NativeRet::ret(w.fetch_add(arg(1), Ordering::SeqCst), 8),
        Kind::IlCmpXchg => {
            let (x, c) = (arg(1), arg(2));
            let v = match w.compare_exchange(c, x, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(v) | Err(v) => v,
            };
            NativeRet::ret(v, 12)
        }
        _ => return NativeRet::decline(),
    };
    if COUNTING.load(Ordering::Relaxed) {
        b.hits.fetch_add(1, Ordering::Relaxed);
    }
    r
}

/// T1 entry of the provider's bindings (the lean stub: arguments from the guest stack at `esp`,
/// the TEB from the state's memory), straight into `vmm_ndll_call`.
unsafe extern "C" fn t1_prov(
    st: *mut CpuState,
    esp: u64,
    _ecx: u64,
    _edx: u64,
    ctx: u64,
) -> NativeRet {
    vmmate_bstats::unix::add(vmmate_bstats::col::T1, 1);
    let Some(b) = binds().get(ctx as usize) else {
        return NativeRet::decline();
    };
    // SAFETY: the stub passes the running thread's state; only memory-resident fields are read.
    let (rflags, teb32) = unsafe { ((*st).flags.rflags, (*st).fs_base) };
    let f = PROVIDER_CALL.load(Ordering::Relaxed);
    if rflags & vmmate_x86::state::fl::TF != 0 || f == 0 {
        return NativeRet::decline();
    }
    let esp = esp as u32;
    let a = |k: u32| rd32(esp + 4 + 4 * k) as u64;
    let mut c = NdllCall {
        args: [a(0), a(1), a(2), a(3)],
        teb32,
        aux: [
            b.aux[0].load(Ordering::Relaxed) as u64,
            b.aux[1].load(Ordering::Relaxed) as u64,
        ],
        ..Default::default()
    };
    // SAFETY: set from the loaded provider's `vmm_ndll_call` (ABI checked); guest memory is
    // the process's (identity mapped).
    let r = unsafe {
        let f: ProviderCall = std::mem::transmute(f as usize);
        f(b.pid.load(Ordering::Relaxed), &mut c)
    };
    let count = COUNTING.load(Ordering::Relaxed);
    match r {
        NDLL_RETURN => {
            if count {
                b.hits.fetch_add(1, Ordering::Relaxed);
            }
            adapt(b, Kind::Provider, false);
            NativeRet::ret(c.eax, c.pop)
        }
        NDLL_TAIL if c.target >> 32 == 0 && c.arg0 >> 32 == 0 => {
            wr32(esp + 4, c.arg0 as u32);
            if count {
                b.hits.fetch_add(1, Ordering::Relaxed);
            }
            NativeRet::tail(c.target as u32)
        }
        _ => {
            if count {
                b.declines.fetch_add(1, Ordering::Relaxed);
            }
            adapt(b, Kind::Provider, true);
            NativeRet::decline()
        }
    }
}

/// T1 entry of a slot-1 provider's bindings (the lean stub, as [`t1_prov`]). The trap flag does
/// not decline (no x86 implementation of a provider-owned object exists): generated code calls
/// here only outside single-step blocks, and the run loop raises a trap that is due on return.
unsafe extern "C" fn t1_own(
    st: *mut CpuState,
    esp: u64,
    _ecx: u64,
    _edx: u64,
    ctx: u64,
) -> NativeRet {
    vmmate_bstats::unix::add(vmmate_bstats::col::T1, 1);
    let Some(b) = binds().get(ctx as usize) else {
        return NativeRet::decline();
    };
    // SAFETY: the stub passes the running thread's state, the `cpu` field (offset 0) of its
    // XtThread; only memory-resident fields are read.
    let t = unsafe { &mut *(st as *mut crate::XtThread) };
    let r = own_call(b, esp & 0xffff_ffff, t.cpu.fs_base, &mut t.ndll);
    let count = COUNTING.load(Ordering::Relaxed);
    adapt(b, Kind::ProviderOwned, matches!(r, Outcome::Decline));
    match r {
        Outcome::Return { eax, pop } => {
            if count {
                b.hits.fetch_add(1, Ordering::Relaxed);
            }
            NativeRet::ret(eax, pop)
        }
        Outcome::Jump { target } | Outcome::Tail { target, .. } => {
            if count {
                b.hits.fetch_add(1, Ordering::Relaxed);
            }
            NativeRet::tail(target)
        }
        Outcome::Decline => {
            if count {
                b.declines.fetch_add(1, Ordering::Relaxed);
            }
            NativeRet::decline()
        }
    }
}

/// T1 entry of every binding (jit::native::NativeFn): the stub spilled the guest state, so
/// `run` reads the arguments from the state as the run-loop dispatch does.
unsafe extern "C" fn t1_call(
    st: *mut CpuState,
    _esp: u64,
    _ecx: u64,
    _edx: u64,
    ctx: u64,
) -> NativeRet {
    vmmate_bstats::unix::add(vmmate_bstats::col::T1, 1);
    // SAFETY: the stub passes the running thread's state, the `cpu` field (offset 0) of its
    // XtThread.
    let t = unsafe { &mut *(st as *mut crate::XtThread) };
    let (cpu, hot) = (&mut t.cpu, &mut t.ndll);
    let Some(b) = binds().get(ctx as usize) else {
        return NativeRet::decline();
    };
    let count = COUNTING.load(Ordering::Relaxed);
    let kind = KINDS[b.kind.load(Ordering::Relaxed) as usize];
    if kind == Kind::Body || cpu.flags.rflags & vmmate_x86::state::fl::TF != 0 {
        return NativeRet::decline();
    }
    // after the prologue's `push ebp; mov ebp, esp`: the arguments sit above the saved EBP.
    // Nothing is committed to the state before `run` returns: a host fault inside it lands on
    // the stub's landing pad, which reloads the guest registers from the state and runs the
    // x86 body, which needs the frame as the prologue left it (ESP at the saved EBP). So `run`
    // must not change guest memory before its last access that can fault: DsMix stages its
    // mix (run_job32_staged_in) so a fault on a voice buffer the guest freed under it does not
    // leave the earlier voices mixed and advanced for the x86 body to mix again
    let framed = b.post.load(Ordering::Relaxed) == 5;
    let esp = cpu.gpr[reg::RSP] as u32;
    let sp = if framed { esp + 4 } else { esp };
    // a native result pops the frame (the full stub reloads EBP and ESP from the state)
    let unframe = |cpu: &mut CpuState| {
        if framed {
            cpu.gpr[reg::RBP] = rd32(esp) as u64;
            cpu.gpr[reg::RSP] = sp as u64;
        }
    };
    match run(cpu, hot, sp, kind, b) {
        Outcome::Return { eax, pop } => {
            unframe(cpu);
            if count {
                b.hits.fetch_add(1, Ordering::Relaxed);
            }
            adapt(b, kind, false);
            NativeRet::ret(eax, pop)
        }
        Outcome::Tail { target, arg0 } => {
            unframe(cpu);
            wr32(sp + 4, arg0);
            if count {
                b.hits.fetch_add(1, Ordering::Relaxed);
            }
            NativeRet::tail(target)
        }
        Outcome::Jump { target } => {
            unframe(cpu);
            if count {
                b.hits.fetch_add(1, Ordering::Relaxed);
            }
            NativeRet::tail(target)
        }
        Outcome::Decline => {
            if count {
                b.declines.fetch_add(1, Ordering::Relaxed);
            }
            // a heap size class still warming up is not a decline of the binding
            let soft = kind == Kind::HAlloc && nheap::was_warming();
            adapt(b, kind, !soft);
            NativeRet::decline()
        }
    }
}

/// T1 entry of the [`Kind::fast`] bindings, one instance per kind `K` (the lean stub: guest
/// GPRs stored, arguments read only from the stack; `ctx` = binding index).
unsafe extern "C" fn t1_fast<const K: u32>(
    st: *mut CpuState,
    esp: u64,
    _ecx: u64,
    _edx: u64,
    ctx: u64,
) -> NativeRet {
    vmmate_bstats::unix::add(vmmate_bstats::col::T1, 1);
    // SAFETY: the stub passes the running thread's state, the `cpu` field (offset 0) of its
    // XtThread; rflags lives in memory.
    let t = unsafe { &mut *(st as *mut crate::XtThread) };
    if t.cpu.flags.rflags & vmmate_x86::state::fl::TF != 0 {
        return NativeRet::decline();
    }
    let esp = esp as u32;
    let a = |k: u32| rd32(esp + 4 + 4 * k);
    let kind = KINDS[K as usize];
    let (r, pop) = match kind {
        Kind::HAlloc => (nheap::alloc(t.ndll.heap(), a(0), a(1), a(2)), 12),
        Kind::HFree => {
            let p = a(2);
            // NULL: TRUE whatever the heap (observed; the inline path answers it too), with
            // flags the inline path takes (0 or HEAP_NO_SERIALIZE)
            if p == 0 && a(1) & !1 == 0 {
                (Some(1), 12)
            } else {
                (
                    nheap::is_native(p)
                        .then(|| nheap::free(t.ndll.heap(), p))
                        .flatten(),
                    12,
                )
            }
        }
        Kind::MMalloc => (
            crt_heap(ctx).and_then(|h| nheap::alloc(t.ndll.heap(), h, 0, a(0))),
            0,
        ),
        Kind::MFree => {
            let p = a(0);
            // free(NULL) does nothing; Wine's blocks go to Wine's code
            (
                if p == 0 {
                    Some(0)
                } else if nheap::is_native(p) {
                    nheap::free(t.ndll.heap(), p)
                } else {
                    None
                },
                0,
            )
        }
        Kind::MCalloc => (
            a(0).checked_mul(a(1)).and_then(|n| {
                crt_heap(ctx)
                    .and_then(|h| nheap::alloc(t.ndll.heap(), h, nheap::HEAP_ZERO_MEMORY, n))
            }),
            0,
        ),
        Kind::MRealloc => {
            let (p, n) = (a(0), a(1));
            let r = if p == 0 {
                crt_heap(ctx).and_then(|h| nheap::alloc(t.ndll.heap(), h, 0, n))
            } else if !nheap::is_native(p) {
                None
            } else if n == 0 {
                // realloc(p, 0) frees and returns NULL
                nheap::free(t.ndll.heap(), p).map(|_| 0)
            } else {
                // a failure (no memory, a huge size) declines: Wine's realloc reaches the native
                // block through RtlReAllocateHeap and reports it with errno
                match nheap::realloc(t.ndll.heap(), 0, p, n) {
                    Some(nheap::Done::Ret(q)) => Some(q),
                    _ => None,
                }
            };
            (r, 0)
        }
        Kind::MMsize => {
            let p = a(0);
            (nheap::is_native(p).then(|| nheap::size(p)).flatten(), 0)
        }
        Kind::KQpc => (nkbase::query_performance_counter(a(0)), 4),
        Kind::KSlPush => (nkbase::slist_push(a(0), a(1)), 8),
        Kind::KSlPop => (nkbase::slist_pop(a(0)), 4),
        Kind::KSlFlush => (nkbase::slist_flush(a(0)), 4),
        Kind::KCmpA | Kind::KCmpW => (
            nnls::compare_string(a(0), a(1), a(2), a(3), a(4), a(5), kind == Kind::KCmpW),
            24,
        ),
        Kind::KCmpEx => (
            nnls::compare_string_ex(a(0), a(1), a(2), a(3), a(4), a(5), a(6), a(7), a(8)),
            36,
        ),
        Kind::CWcslen => (nwcs::wcslen(a(0)), 0),
        Kind::CWcscmpSign => (nwcs::wcscmp(a(0), a(1), false), 0),
        Kind::CWcscmpDiff => (nwcs::wcscmp(a(0), a(1), true), 0),
        Kind::CWcsncmp => (nwcs::wcsncmp(a(0), a(1), a(2), false), 0),
        Kind::CWcsicmp => (nwcs::wcsncmp(a(0), a(1), u32::MAX, true), 0),
        Kind::CWcsnicmp => (nwcs::wcsncmp(a(0), a(1), a(2), true), 0),
        Kind::CStricmp => (ncrt::strnicmp(a(0), a(1), i32::MAX as u32), 0),
        Kind::CStrnicmp => (ncrt::strnicmp(a(0), a(1), a(2)), 0),
        Kind::KCmpOrd => (
            nwcs::compare_string_ordinal(a(0), a(1), a(2), a(3), a(4)),
            20,
        ),
        Kind::KRtlCmpUs => (
            nwcs::rtl_compare_unicode_strings(a(0), a(1), a(2), a(3), a(4)),
            20,
        ),
        Kind::KIniStrA | Kind::KIniStrW => {
            // SAFETY: the stub passes the running thread's state; a memory-resident field.
            let teb = unsafe { (*st).fs_base } as u32;
            (
                nini::get_private_profile_string(
                    teb,
                    a(0),
                    a(1),
                    a(2),
                    a(3),
                    a(4),
                    a(5),
                    kind == Kind::KIniStrW,
                ),
                24,
            )
        }
        Kind::KIniIntA | Kind::KIniIntW => {
            // SAFETY: as above.
            let teb = unsafe { (*st).fs_base } as u32;
            (
                nini::get_private_profile_int(teb, a(0), a(1), a(2), a(3), kind == Kind::KIniIntW),
                16,
            )
        }
        Kind::KLstrA | Kind::KLstriA | Kind::KLstrW | Kind::KLstriW => {
            // the thread locale is in the 32-bit TEB (fs_base lives in the state's memory)
            // SAFETY: the stub passes the running thread's state; a memory-resident field.
            let teb = unsafe { (*st).fs_base } as u32;
            let ic = matches!(kind, Kind::KLstriA | Kind::KLstriW);
            let wide = matches!(kind, Kind::KLstrW | Kind::KLstriW);
            (nnls::lstrcmp(teb, a(0), a(1), ic, wide), 8)
        }
        Kind::CMemmove => (ncrt::memmove(a(0), a(1), a(2)), 0),
        Kind::CMemset => (ncrt::memset(a(0), a(1), a(2)), 0),
        Kind::CMemcmp => (ncrt::memcmp(a(0), a(1), a(2)), 0),
        Kind::CMemchr => (ncrt::memchr(a(0), a(1), a(2)), 0),
        Kind::CStrlen => (ncrt::strlen(a(0)), 0),
        Kind::CStrcmp => (ncrt::strcmp(a(0), a(1)), 0),
        Kind::CStrncmpDiff => (ncrt::strncmp(a(0), a(1), a(2), true), 0),
        Kind::CStrncmpSign => (ncrt::strncmp(a(0), a(1), a(2), false), 0),
        Kind::CStrchr => (ncrt::strchr(a(0), a(1)), 0),
        Kind::CStrrchr => (ncrt::strrchr(a(0), a(1)), 0),
        Kind::CStrcpy => (ncrt::strcpy(a(0), a(1)), 0),
        Kind::CStrcat => (ncrt::strcat(a(0), a(1)), 0),
        Kind::CSprintf => (ncrt::sprintf(a(0), a(1), ncrt::Args::new(esp + 12)), 0),
        Kind::CVsprintf => (ncrt::sprintf(a(0), a(1), ncrt::Args::new(a(2))), 0),
        Kind::CSnprintf => (
            ncrt::snprintf(a(0), a(1), a(2), ncrt::Args::new(esp + 16)),
            0,
        ),
        Kind::CVsnprintf => (ncrt::snprintf(a(0), a(1), a(2), ncrt::Args::new(a(3))), 0),
        // (unsigned __int64 options, buf, count, fmt, locale, va_list)
        Kind::CUcrtVsprintf => (
            ncrt::ucrt_vsprintf(
                a(0) as u64 | (a(1) as u64) << 32,
                a(2),
                a(3),
                a(4),
                a(5),
                a(6),
            ),
            0,
        ),
        Kind::CUcrtVswprintf => (
            ncrt::ucrt_vsprintf_t::<ncrt::Wide>(
                a(0) as u64 | (a(1) as u64) << 32,
                a(2),
                a(3),
                a(4),
                a(5),
                a(6),
            ),
            0,
        ),
        Kind::CSwprintf => (
            ncrt::sprintf_t::<ncrt::Wide>(a(0), a(1), ncrt::Args::new(esp + 12)),
            0,
        ),
        Kind::CVswprintf => (
            ncrt::sprintf_t::<ncrt::Wide>(a(0), a(1), ncrt::Args::new(a(2))),
            0,
        ),
        Kind::CSnwprintf => (
            ncrt::snprintf_t::<ncrt::Wide>(a(0), a(1), a(2), ncrt::Args::new(esp + 16)),
            0,
        ),
        Kind::CVsnwprintf => (
            ncrt::snprintf_t::<ncrt::Wide>(a(0), a(1), a(2), ncrt::Args::new(a(3))),
            0,
        ),
        _ => (None, 0),
    };
    // the printf family declines what it does not format (floats...): the adaptive window
    // watches its declines and its successes
    // the printf family and N8's comparisons decline what they do not serve (floats; a locale
    // or text outside N8's set, which may be every call of a process): the adaptive window
    // watches their declines and their successes
    let printf = kind.printf()
        || kind.family() == Family::Nls
        || kind.family() == Family::Ini
        || matches!(
            kind,
            Kind::CWcsicmp | Kind::CWcsnicmp | Kind::CStricmp | Kind::CStrnicmp
        );
    let counting = COUNTING.load(Ordering::Relaxed);
    if matches!(
        kind,
        Kind::HAlloc | Kind::HFree | Kind::MMalloc | Kind::MFree
    ) {
        // hand the JIT's inline malloc/free paths this thread's fast block (once)
        if t.ndll_hfb == 0 && hfb_on() {
            t.ndll_hfb = nheap::hfb();
        }
    }
    match r {
        Some(v) => {
            if (counting || printf)
                && let Some(b) = binds().get(ctx as usize)
            {
                if counting {
                    b.hits.fetch_add(1, Ordering::Relaxed);
                }
                if printf {
                    adapt(b, kind, false);
                }
            }
            NativeRet::ret(v, pop)
        }
        None => {
            // only an allocation can decline for a reason other than a bad pointer (a size or
            // heap the native heap leaves to Wine): the adaptive window watches it
            let warming = matches!(
                kind,
                Kind::HAlloc | Kind::MMalloc | Kind::MCalloc | Kind::MRealloc
            ) && nheap::was_warming();
            if let Some(b) = binds().get(ctx as usize) {
                if counting {
                    b.declines.fetch_add(1, Ordering::Relaxed);
                }
                if (matches!(kind, Kind::HAlloc | Kind::MMalloc | Kind::MCalloc) && !warming)
                    || printf
                {
                    adapt(b, kind, true);
                }
            }
            NativeRet::decline()
        }
    }
}

/// The heap a CRT's malloc family allocates from: the handle in the variable its
/// `_get_heap_handle` returns (`mov eax, [var]` after the hot-patch prologue), found once per
/// binding; None until the CRT has created its heap (or if the code is not that shape).
#[inline]
fn crt_heap(ctx: u64) -> Option<u32> {
    let b = binds().get(ctx as usize)?;
    let mut var = b.aux[1].load(Ordering::Relaxed);
    if var == 0 {
        let f = b.aux[0].load(Ordering::Relaxed);
        if f == 0 {
            return None;
        }
        // 66 90 / 8b ff (hot patch), 55 89 e5 / 55 8b ec (frame), a1 <var>, [5d], c3
        var = (0..8u32)
            .find(|&k| {
                rd8(f + k) == 0xa1
                    && (rd8(f + k + 5) == 0xc3
                        || (rd8(f + k + 5) == 0x5d && rd8(f + k + 6) == 0xc3))
            })
            .map(|k| rd32(f + k + 1))
            .unwrap_or(u32::MAX);
        b.aux[1].store(var, Ordering::Relaxed);
    }
    if var == u32::MAX {
        return None;
    }
    let h = rd32(var);
    (h != 0).then_some(h)
}

/// `VMMATE_X86_NDLL_TEB=0`: no N5 TEB helpers (TLS, SetLastError).
fn teb_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_X86_NDLL_TEB").map_or(true, |v| v != "0"))
}

/// `VMMATE_X86_NDLL_MUL64=1`: Mono's `long` multiply helper runs as [`Intrinsic::Mul64`]
/// (default off; 23 % of DYMO's certificate step was that helper, plus its call and
/// return).
fn mul64_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_X86_NDLL_MUL64").is_ok_and(|v| v == "1"))
}

/// Images that carry [`MUL64_BODY`] unexported (Wine Mono's runtime, by its export name):
/// found by its bytes at a 16-byte aligned entry of an executable section.
const MUL64_DLLS: &[&str] = &["libmonosgen-2.0.dll"];

/// GCC's i686 code of a cdecl `int64 f(int64 a, int64 b) { return a * b; }`: Mono's
/// `mono_llmult` (mono/mini/jit-icalls.c, github.com/mono/mono, MIT), as GCC compiles it in Wine
/// Mono; [`Intrinsic::Mul64`]'s body.
const MUL64_BODY: [u8; 29] = [
    0x56, 0x8b, 0x4c, 0x24, 0x10, 0x8b, 0x74, 0x24, 0x08, 0x89, 0xc8, 0xf7, 0xe6, 0x0f, 0xaf, 0x4c,
    0x24, 0x0c, 0x01, 0xca, 0x0f, 0xaf, 0x74, 0x24, 0x14, 0x01, 0xf2, 0x5e, 0xc3,
];

/// The image's executable sections: (RVA, virtual size), none for an image that is not i386 PE.
fn exec_sections(base: u32) -> Vec<(u32, u32)> {
    if rd16(base) != 0x5a4d {
        return Vec::new();
    }
    let nt = base + rd32(base + 0x3c);
    if rd32(nt) != 0x4550 || rd16(nt + 4) != 0x14c {
        return Vec::new();
    }
    let secs = nt + 24 + rd16(nt + 20) as u32;
    (0..rd16(nt + 6) as u32)
        .map(|k| secs + 40 * k)
        .filter(|&s| rd32(s + 36) & 0x2000_0000 != 0)
        .map(|s| (rd32(s + 12), rd32(s + 8)))
        .collect()
}

/// RVAs of `pat` at 16-byte aligned offsets of the image's `[va, va + len)` (checked readable).
fn code_at(base: u32, va: u32, len: u32, pat: &[u8]) -> Vec<u32> {
    let Some(start) = base.checked_add(va) else {
        return Vec::new();
    };
    if len == 0 || !guest_usable(start as u64, len as u64, false) {
        return Vec::new();
    }
    // SAFETY: the range was just checked mapped and readable in the guest's address space,
    // which is this process's (an image section the loader mapped; never unmapped while the
    // image's load notification runs).
    let code = unsafe { std::slice::from_raw_parts(start as usize as *const u8, len as usize) };
    aligned_matches(code, pat, 16)
        .into_iter()
        .map(|o| va + o as u32)
        .collect()
}

/// Offsets of `pat` in `code` that are multiples of `align`.
fn aligned_matches(code: &[u8], pat: &[u8], align: usize) -> Vec<usize> {
    (0..code.len())
        .step_by(align)
        .filter(|&o| code[o..].starts_with(pat))
        .collect()
}

/// `VMMATE_X86_NDLL_HEAP_T0=0`: no fast block for inline malloc/free (T1 only).
fn hfb_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_X86_NDLL_HEAP_T0").map_or(true, |v| v != "0"))
}

/// For the inline CRT malloc/free paths (lane B): the guest address of the variable holding
/// the CRT's heap handle, for the binding `ctx` of a CRT `malloc`/`free` (0: not found).
pub fn crt_heap_var(ctx: u64) -> u32 {
    let _ = crt_heap(ctx);
    match binds()
        .get(ctx as usize)
        .map(|b| b.aux[1].load(Ordering::Relaxed))
    {
        Some(v) if v != u32::MAX => v,
        _ => 0,
    }
}

/// The [`t1_fast`] instance of `kind`.
fn fast_fn(kind: Kind) -> Option<vmmate_x86::jit::native::NativeFn> {
    macro_rules! f {
        ($k:ident) => {
            Some(t1_fast::<{ Kind::$k as u32 }> as vmmate_x86::jit::native::NativeFn)
        };
    }
    match kind {
        Kind::HAlloc => f!(HAlloc),
        Kind::HFree => f!(HFree),
        Kind::CMemmove => f!(CMemmove),
        Kind::CMemset => f!(CMemset),
        Kind::CMemcmp => f!(CMemcmp),
        Kind::CMemchr => f!(CMemchr),
        Kind::CStrlen => f!(CStrlen),
        Kind::CStrcmp => f!(CStrcmp),
        Kind::CStrncmpDiff => f!(CStrncmpDiff),
        Kind::CStrncmpSign => f!(CStrncmpSign),
        Kind::CStrchr => f!(CStrchr),
        Kind::CStrrchr => f!(CStrrchr),
        Kind::CStrcpy => f!(CStrcpy),
        Kind::CStrcat => f!(CStrcat),
        Kind::CSprintf => f!(CSprintf),
        Kind::CVsprintf => f!(CVsprintf),
        Kind::CSnprintf => f!(CSnprintf),
        Kind::CVsnprintf => f!(CVsnprintf),
        Kind::CUcrtVsprintf => f!(CUcrtVsprintf),
        Kind::CSwprintf => f!(CSwprintf),
        Kind::CVswprintf => f!(CVswprintf),
        Kind::CSnwprintf => f!(CSnwprintf),
        Kind::CVsnwprintf => f!(CVsnwprintf),
        Kind::CUcrtVswprintf => f!(CUcrtVswprintf),
        Kind::MMalloc => f!(MMalloc),
        Kind::MFree => f!(MFree),
        Kind::MCalloc => f!(MCalloc),
        Kind::MRealloc => f!(MRealloc),
        Kind::MMsize => f!(MMsize),
        Kind::KQpc => f!(KQpc),
        Kind::KSlPush => f!(KSlPush),
        Kind::KSlPop => f!(KSlPop),
        Kind::KSlFlush => f!(KSlFlush),
        Kind::KCmpA => f!(KCmpA),
        Kind::KCmpW => f!(KCmpW),
        Kind::KCmpEx => f!(KCmpEx),
        Kind::KLstrA => f!(KLstrA),
        Kind::KLstriA => f!(KLstriA),
        Kind::KLstrW => f!(KLstrW),
        Kind::KLstriW => f!(KLstriW),
        Kind::CWcslen => f!(CWcslen),
        Kind::CWcscmpSign => f!(CWcscmpSign),
        Kind::CWcscmpDiff => f!(CWcscmpDiff),
        Kind::CWcsncmp => f!(CWcsncmp),
        Kind::CWcsicmp => f!(CWcsicmp),
        Kind::CWcsnicmp => f!(CWcsnicmp),
        Kind::KCmpOrd => f!(KCmpOrd),
        Kind::KRtlCmpUs => f!(KRtlCmpUs),
        Kind::KIniStrA => f!(KIniStrA),
        Kind::KIniStrW => f!(KIniStrW),
        Kind::KIniIntA => f!(KIniIntA),
        Kind::KIniIntW => f!(KIniIntW),
        Kind::CStricmp => f!(CStricmp),
        Kind::CStrnicmp => f!(CStrnicmp),
        _ => None,
    }
}

/// Calls per adaptive verdict.
const ADAPT_WINDOW: u32 = 1024;

/// A declined T1 call costs the call and then the x86 code, so a binding that declines most
/// of its calls is slower than no binding (native-dlls.md 4.2: a native path is never slower
/// than emulation). Per window of [`ADAPT_WINDOW`] calls of a binding: more than half
/// declined, and the binding goes (the emulator unbinds it at its next entry; the x86 code
/// alone runs from then on). Exports that serve state the native code owns (the heap's
/// blocks) never go. `VMMATE_X86_NDLL_ADAPT=0` keeps every binding. The counters are
/// per-binding relaxed loads and stores: racy between threads, which only blurs the
/// statistic.
#[inline]
fn adapt(b: &Binding, kind: Kind, declined: bool) {
    let c = b.win_calls.load(Ordering::Relaxed) + 1;
    b.win_calls.store(c, Ordering::Relaxed);
    let d = b.win_declines.load(Ordering::Relaxed) + declined as u32;
    if declined {
        b.win_declines.store(d, Ordering::Relaxed);
    }
    if c < ADAPT_WINDOW {
        return;
    }
    b.win_calls.store(0, Ordering::Relaxed);
    b.win_declines.store(0, Ordering::Relaxed);
    if d * 2 > c && !kind.owns_state() && !kind.observer() && kind != Kind::Body && adapt_on() {
        drop_binding(b);
    }
}

fn adapt_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_X86_NDLL_ADAPT").map_or(true, |v| v != "0"))
}

#[cold]
fn drop_binding(b: &Binding) {
    if b.dropped.swap(true, Ordering::Relaxed) {
        return;
    }
    let a = b.addr.load(Ordering::Relaxed);
    if TRACE.load(Ordering::Relaxed) || COUNTING.load(Ordering::Relaxed) {
        let names = NAMES.lock().unwrap();
        let i = binds()
            .iter()
            .position(|x| std::ptr::eq(x, b))
            .unwrap_or(usize::MAX);
        eprintln!(
            "vmmate-x86: ndll {} {a:#x}: declines most calls, unbound",
            names.get(i).map_or("?", |s| s.as_str())
        );
    }
    UNBIND.lock().unwrap().push(a as u64);
    UNBIND_ANY.store(true, Ordering::Release);
}

static UNBIND: Mutex<Vec<u64>> = Mutex::new(Vec::new());
static UNBIND_ANY: AtomicBool = AtomicBool::new(false);

/// Are bindings or unbindings waiting for the translation cache (vmmate_x86's
/// `jit::BIND_PENDING`: no cached block is loaded meanwhile)?
pub extern "C" fn pending() -> bool {
    PENDING_ANY.load(Ordering::Acquire) || UNBIND_ANY.load(Ordering::Acquire)
}

/// Bindings to remove from the translation cache (drained by the caller, which holds it).
pub fn take_unbind() -> Option<Vec<u64>> {
    if !UNBIND_ANY.load(Ordering::Acquire) {
        return None;
    }
    let mut v = UNBIND.lock().unwrap();
    UNBIND_ANY.store(false, Ordering::Release);
    Some(std::mem::take(&mut *v))
}

/// An i386 image was mapped at `base` (BTCpuNotifyMapViewOfSection, or ntdll found from the
/// first thread's start address): bind its exports.
pub fn image_mapped(base: u32) {
    if let Some(module) = bind_image(base) {
        // only now, every binding of the image in the table: a thunk resolved against it
        // finds its target bound, or never will (no unmap notification reaches us: a base
        // reused by another image replaces the older entry)
        let mut m = MODULES.lock().unwrap();
        m.retain(|&(_, b)| b != base);
        m.push((module, base));
        drop(m);
        resolve_thunks();
    }
}

/// Bind the image's exports; its module name when it was bound now.
fn bind_image(base: u32) -> Option<String> {
    if !enabled() {
        if std::env::var_os("VMMATE_X86_NDLL_TRACE").is_some()
            && let Some((module, _)) = exports(base)
        {
            let size = rd32(base + rd32(base + 0x3c) + 24 + 56);
            eprintln!("vmmate-x86: ndll image {module} {base:#x} {size:#x}");
        }
        return None;
    }
    let (module, list) = exports(base)?;
    {
        // (base, module): another image at a base an unloaded one had is bound too
        let mut imgs = IMAGES.lock().unwrap();
        if imgs.iter().any(|(b, m)| *b == base && *m == module) {
            return None;
        }
        imgs.retain(|&(b, _)| b != base);
        imgs.push((base, module.clone()));
    }
    if std::env::var_os("VMMATE_X86_NDLL_TRACE").is_some() {
        // module ranges for symbolizing guest profiles (VMMATE_X86_PROFILE)
        let size = rd32(base + rd32(base + 0x3c) + 24 + 56);
        eprintln!("vmmate-x86: ndll image {module} {base:#x} {size:#x}");
    }
    if CENSUS.load(Ordering::Relaxed) {
        for e in &list {
            bind(
                base,
                &format!("{module}!{}", e.name),
                e.rva,
                Kind::Count,
                0,
                [0, 0],
                Intrinsic::None,
            );
        }
        return Some(module);
    }
    for b in select_export_binds(base, &module, &list, provider(), provider_own()) {
        bind(base, &b.name, b.rva, b.kind, b.pid, b.aux, b.t0);
        // a stepping thread (or one interpreting every instruction) is served here too
        if b.kind == Kind::ProviderOwned
            && !vmmate_x86::jit::native::add_step_exit((base + b.rva) as u64)
        {
            eprintln!("vmmate-x86: ndll {}: step exits full", b.name);
        }
    }
    if mul64_on() && MUL64_DLLS.contains(&module.as_str()) {
        for rva in exec_sections(base)
            .into_iter()
            .flat_map(|(va, len)| code_at(base, va, len, &MUL64_BODY))
        {
            bind(
                base,
                &format!("{module}!mul64@{rva:#x}"),
                rva,
                Kind::Body,
                0,
                [0, 0],
                Intrinsic::Mul64,
            );
        }
    }
    // the heap exports that take a block, after their prologue too: a hook's trampoline replays
    // the prologue and continues in the body (a hot-patch hook calls entry + 2, a Detours-style
    // one jumps to entry + 5), where a native block must still reach the native heap
    if module == "ntdll.dll" && family_on(Family::Heap) {
        let find = |n: &str| list.iter().find(|e| e.name == n).map(|e| base + e.rva);
        for n in NATIVE.iter().filter(|n| {
            n.modules == NT
                && n.kind.owns_state()
                && n.kind != Kind::HDestroy
                && n.kind != Kind::HWalk
        }) {
            let Some(addr) = find(n.name) else {
                continue;
            };
            let pro = [
                rd8(addr),
                rd8(addr + 1),
                rd8(addr + 2),
                rd8(addr + 3),
                rd8(addr + 4),
            ];
            if pro != [0x66, 0x90, 0x55, 0x89, 0xe5] && pro != [0x8b, 0xff, 0x55, 0x8b, 0xec] {
                continue;
            }
            for (post, t0) in [
                (2, Intrinsic::PeekNativeArg2),
                (5, Intrinsic::PeekNativeArg2Framed),
            ] {
                // RtlValidateHeap(heap, flags, NULL) validates the whole heap, the native part
                // included: no block-pointer peek, every call reaches T1 (a rare export)
                let t0 = if n.kind == Kind::HValidate {
                    Intrinsic::None
                } else {
                    t0
                };
                bind_at(
                    base,
                    &format!("{module}!{}+{post}", n.name),
                    addr - base + post,
                    n.kind,
                    0,
                    [find(n.aux.unwrap_or("")).unwrap_or(0), 0],
                    t0,
                    post,
                );
            }
        }
    }
    Some(module)
}

/// Optional slot-0 provider exports kept translated (no measured gain:
/// FlsGetValue and all seven ntdll SRWLock exports; critical sections stay bound).
fn provider_export_excluded(module: &str, name: &str) -> bool {
    matches!(
        (module, name),
        (
            "ntdll.dll",
            "RtlAcquireSRWLockExclusive"
                | "RtlAcquireSRWLockShared"
                | "RtlReleaseSRWLockExclusive"
                | "RtlReleaseSRWLockShared"
                | "RtlTryAcquireSRWLockExclusive"
                | "RtlTryAcquireSRWLockShared"
                | "RtlInitializeSRWLock"
        ) | ("kernel32.dll" | "kernelbase.dll", "FlsGetValue")
    )
}

/// One export binding selected for an image by [`select_export_binds`].
struct ExportBind {
    name: String,
    rva: u32,
    kind: Kind,
    pid: u32,
    aux: [u32; 2],
    t0: Intrinsic,
}

/// Export bindings to install for an i386 image's export table (built-ins, slot-0/slot-1
/// providers, and T0-only helpers; first binding per RVA wins, matching `bind_at`).
fn select_export_binds(
    base: u32,
    module: &str,
    list: &[Export],
    slot0: Option<&Provider>,
    slot1: Option<&Provider>,
) -> Vec<ExportBind> {
    let find = |n: &str| list.iter().find(|e| e.name == n).map(|e| base + e.rva);
    let mut out: Vec<ExportBind> = Vec::new();
    let mut push = |name: String, rva: u32, kind: Kind, pid: u32, aux: [u32; 2], t0: Intrinsic| {
        if !out.iter().any(|b| b.rva == rva) {
            out.push(ExportBind {
                name,
                rva,
                kind,
                pid,
                aux,
                t0,
            });
        }
    };
    for n in NATIVE {
        if n.modules.contains(&module)
            && family_on(n.kind.family())
            && let Some(rva) = find(n.name).map(|a| a - base)
        {
            let aux = [n.aux.and_then(find).unwrap_or(0), 0];
            push(
                format!("{module}!{}", n.name),
                rva,
                n.kind,
                0,
                aux,
                intrinsic(module, n.name),
            );
        }
    }
    if let Some(p) = slot0 {
        for e in p.exports.iter().filter(|e| e.module == module) {
            if provider_export_excluded(&e.module, &e.name) {
                continue;
            }
            let Some(addr) = find(&e.name) else {
                continue;
            };
            // every aux export the implementation names must exist in this image
            let mut aux = [0u32; 2];
            let mut ok = true;
            for (k, a) in e.aux.iter().enumerate() {
                if let Some(a) = a {
                    match find(a) {
                        Some(x) => aux[k] = x,
                        None => ok = false,
                    }
                }
            }
            if ok {
                push(
                    format!("{module}!{}", e.name),
                    addr - base,
                    Kind::Provider,
                    e.id,
                    aux,
                    intrinsic(module, &e.name),
                );
            }
        }
    }
    if let Some(p) = slot1 {
        for e in p.exports.iter().filter(|e| e.module == module) {
            let Some(addr) = find(&e.name) else {
                continue;
            };
            let mut aux = [0u32; 2];
            let mut ok = true;
            for (k, a) in e.aux.iter().enumerate() {
                if let Some(a) = a {
                    match find(a) {
                        Some(x) => aux[k] = x,
                        None => ok = false,
                    }
                }
            }
            if ok {
                push(
                    format!("{module}!{}", e.name),
                    addr - base,
                    Kind::ProviderOwned,
                    e.id,
                    aux,
                    Intrinsic::None,
                );
            }
        }
    }
    let t0_lists = [(teb_on(), TEB_T0), (family_on(Family::SList), SLIST_T0)];
    for (m, n) in t0_lists
        .iter()
        .filter(|(on, _)| *on)
        .flat_map(|(_, l)| l.iter())
    {
        if *m == module
            && let Some(addr) = find(n)
        {
            push(
                format!("{module}!{n}"),
                addr - base,
                Kind::Body,
                0,
                [0, 0],
                intrinsic(module, n),
            );
        }
    }
    // the critical-section fast paths inline even without the provider (x86 slow path)
    if module == "ntdll.dll" {
        for n in CS_T0 {
            if let Some(addr) = find(n) {
                push(
                    format!("{module}!{n}"),
                    addr - base,
                    Kind::Body,
                    0,
                    [0, 0],
                    intrinsic(module, n),
                );
            }
        }
    }
    out
}

/// The first run of the process's first thread starts in 32-bit ntdll (LdrInitializeThunk):
/// find the image around `rip` and bind it.
pub fn first_run(rip: u64) {
    static DONE: AtomicBool = AtomicBool::new(false);
    if !active() || DONE.swap(true, Ordering::Relaxed) || rip >> 32 != 0 {
        return;
    }
    let mut p = rip as u32 & !0xfff;
    for _ in 0..1024 {
        if rd16(p) == 0x5a4d && rd32(p + 0x3c) < 0x1000 && rd32(p + rd32(p + 0x3c)) == 0x4550 {
            RELOCATED.with(|r| r.set(true));
            image_mapped(p);
            RELOCATED.with(|r| r.set(false));
            return;
        }
        p -= 0x1000;
    }
}

/// Addresses to register as exits of the translation cache (drained by the caller, which
/// holds the cache).
pub fn take_pending() -> Option<Vec<(u64, Option<NativeBind>)>> {
    if !PENDING_ANY.load(Ordering::Acquire) {
        return None;
    }
    let mut p = PENDING.lock().unwrap();
    PENDING_ANY.store(false, Ordering::Release);
    Some(std::mem::take(&mut *p))
}

/// Guest control reached `addr`: run the native implementation if `addr` is bound. Returns
/// None if it is not bound, Some(true) if the guest state was advanced natively, Some(false)
/// if the export's x86 code must run (the caller steps its first instruction).
pub fn dispatch(cpu: &mut CpuState, hot: &mut ThreadHot, addr: u64) -> Option<bool> {
    if !ON.load(Ordering::Relaxed) {
        return None;
    }
    let b = lookup(addr)?;
    // a post-prologue binding (its frame, its own-bytes window) and an import thunk (its slot
    // against the bind-time export) are served only by the translator's checks: the export's
    // own code here
    if b.post.load(Ordering::Relaxed) != 0 || b.thunk.load(Ordering::Relaxed) {
        return Some(false);
    }
    // shared counters cost a contended cache line per call: only when someone reads them
    let count = COUNTING.load(Ordering::Relaxed);
    let kind = KINDS[b.kind.load(Ordering::Relaxed) as usize];
    if kind == Kind::Count || (b.off.load(Ordering::Relaxed) && !kind.owns_state()) {
        b.hits.fetch_add(1, Ordering::Relaxed);
        return Some(false);
    }
    // single-stepping (TF) steps Wine's x86 code, as a debugger expects; a provider-owned
    // export (a step exit) has none to step: served, the caller raises the trap on return
    if cpu.flags.rflags & vmmate_x86::state::fl::TF != 0 && kind != Kind::ProviderOwned {
        return Some(false);
    }
    // the mixer reads guest buffers the guest may free under it: only T1, whose stub has a fault
    // landing pad, runs it natively (a fault here would crash the host)
    if matches!(kind, Kind::DsMix | Kind::FaMix) {
        if count {
            b.declines.fetch_add(1, Ordering::Relaxed);
        }
        return Some(false);
    }
    // the entry still holds the code it was bound to (no hook, no hot patch)
    let a = addr as u32;
    let keep = b.mask[0].load(Ordering::Relaxed) as u128
        | (b.mask[1].load(Ordering::Relaxed) as u128) << 64;
    let head = b.head[0].load(Ordering::Relaxed) as u128
        | (b.head[1].load(Ordering::Relaxed) as u128) << 64;
    if read_window(a) & keep != head {
        b.unbound.fetch_add(1, Ordering::Relaxed);
        return Some(false);
    }
    match run(cpu, hot, cpu.gpr[reg::RSP] as u32, kind, b) {
        Outcome::Return { eax, pop } => {
            let sp = cpu.gpr[reg::RSP] as u32;
            cpu.rip = rd32(sp) as u64;
            cpu.gpr[reg::RSP] = (sp + 4 + pop) as u64;
            cpu.gpr[reg::RAX] = eax as u64;
            if count {
                b.hits.fetch_add(1, Ordering::Relaxed);
            }
            Some(true)
        }
        Outcome::Tail { target, arg0 } => {
            wr32(cpu.gpr[reg::RSP] as u32 + 4, arg0);
            cpu.rip = target as u64;
            if count {
                b.hits.fetch_add(1, Ordering::Relaxed);
            }
            Some(true)
        }
        Outcome::Jump { target } => {
            cpu.rip = target as u64;
            if count {
                b.hits.fetch_add(1, Ordering::Relaxed);
            }
            Some(true)
        }
        Outcome::Decline => {
            if count {
                b.declines.fetch_add(1, Ordering::Relaxed);
            }
            Some(false)
        }
    }
}

static COUNTING: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// The DsMix scratch (vmmate_dsmix::Stage) of this thread, reused between jobs.
    static DSMIX_STAGE: std::cell::Cell<Option<Box<vmmate_dsmix::Stage>>> =
        const { std::cell::Cell::new(None) };
    /// The FaMix scratch (vmmate_dsmix::faudio::FaStage) of this thread, reused between jobs.
    static FAMIX_STAGE: std::cell::Cell<Option<Box<vmmate_dsmix::faudio::FaStage>>> =
        const { std::cell::Cell::new(None) };
}

fn run(cpu: &CpuState, hot: &mut ThreadHot, sp: u32, kind: Kind, b: &Binding) -> Outcome {
    use Outcome::*;
    let a0 = arg(sp, 0);
    match kind {
        // the job and everything it names is guest memory (identity mapped): the job and every
        // range it names copied, inside 4 GiB and probed before use (GuestMem32);
        // a refused job declines: the x86 body runs it, a bad pointer faulting there as the
        // guest's own access violation
        Kind::DsMix => {
            // staged: out and the voices' state are written only after the last voice buffer
            // was read, so a host fault on one (the landing pad runs the x86 body) leaves the job
            // untouched. The stage is taken out of its slot for the call: after a fault it is
            // simply not put back (leaked once; the next call starts a new one)
            let mut st = DSMIX_STAGE.with(std::cell::Cell::take).unwrap_or_default();
            // SAFETY: GuestMem32 answers from ntdll's view of the guest's memory; what it accepts
            // stays mapped for the call unless the guest frees its own mixing buffers under its
            // mixer (as on Windows, where that faults too).
            let r = unsafe { vmmate_dsmix::run_job32_staged_in(&GuestMem32, a0, &mut st) };
            DSMIX_STAGE.with(|c| c.set(Some(st)));
            match r {
                vmmate_dsmix::JOB_OK => Return { eax: 0, pop: 0 },
                _ => Decline,
            }
        }
        // as DsMix: one kernel call staged (inputs copied, outputs written last), so a host fault
        // while reading leaves the guest's memory untouched for the x86 body. A refused job answers
        // 1, as the x86 body would: the glue then runs FAudio's own function
        Kind::FaMix => {
            let mut st = FAMIX_STAGE.with(std::cell::Cell::take).unwrap_or_default();
            // SAFETY: as DsMix: GuestMem32 answers from ntdll's view of the guest's memory, and
            // what it accepts stays mapped for the call unless the guest frees FAudio's buffers
            // under its own mixer.
            let r = unsafe { vmmate_dsmix::faudio::run_fa_job32_in(&GuestMem32, a0, &mut st) };
            FAMIX_STAGE.with(|c| c.set(Some(st)));
            Return { eax: r, pop: 0 }
        }
        // (the run loop's path: a stepping thread at a step exit)
        Kind::ProviderOwned => own_call(b, sp as u64, cpu.fs_base, hot),
        Kind::Provider => {
            let f = PROVIDER_CALL.load(Ordering::Relaxed);
            if f == 0 {
                return Decline;
            }
            // SAFETY: set from the loaded provider's `vmm_ndll_call` (ABI checked).
            let f: ProviderCall = unsafe { std::mem::transmute(f as usize) };
            let mut c = NdllCall {
                args: [
                    a0 as u64,
                    arg(sp, 1) as u64,
                    arg(sp, 2) as u64,
                    arg(sp, 3) as u64,
                ],
                teb32: cpu.fs_base,
                aux: [
                    b.aux[0].load(Ordering::Relaxed) as u64,
                    b.aux[1].load(Ordering::Relaxed) as u64,
                ],
                ..Default::default()
            };
            // SAFETY: the provider's contract: guest memory is the process's (identity mapped).
            match unsafe { f(b.pid.load(Ordering::Relaxed), &mut c) } {
                NDLL_RETURN => Return {
                    eax: c.eax,
                    pop: c.pop,
                },
                NDLL_TAIL if c.target >> 32 == 0 && c.arg0 >> 32 == 0 => Tail {
                    target: c.target as u32,
                    arg0: c.arg0 as u32,
                },
                _ => Decline,
            }
        }
        Kind::IlInc | Kind::IlDec | Kind::IlXchg | Kind::IlCmpXchg | Kind::IlXadd => {
            if a0 & 3 != 0 {
                return Decline;
            }
            let w = atomic32(a0);
            let (eax, pop) = match kind {
                Kind::IlInc => (w.fetch_add(1, Ordering::SeqCst).wrapping_add(1), 4),
                Kind::IlDec => (w.fetch_sub(1, Ordering::SeqCst).wrapping_sub(1), 4),
                Kind::IlXchg => (w.swap(arg(sp, 1), Ordering::SeqCst), 8),
                Kind::IlXadd => (w.fetch_add(arg(sp, 1), Ordering::SeqCst), 8),
                _ => {
                    // InterlockedCompareExchange(dest, xchg, compare)
                    let (x, c) = (arg(sp, 1), arg(sp, 2));
                    (
                        match w.compare_exchange(c, x, Ordering::SeqCst, Ordering::SeqCst) {
                            Ok(v) | Err(v) => v,
                        },
                        12,
                    )
                }
            };
            Return { eax, pop }
        }
        // N3: stdcall (heap, flags, ...); a block pointer the native heap does not own
        // declines, so Wine's code answers for its own blocks and for invalid pointers
        Kind::HAlloc => match nheap::alloc(hot.heap(), a0, arg(sp, 1), arg(sp, 2)) {
            Some(p) => Return { eax: p, pop: 12 },
            None => Decline,
        },
        Kind::HFree => {
            let p = arg(sp, 2);
            match nheap::is_native(p)
                .then(|| nheap::free(hot.heap(), p))
                .flatten()
            {
                Some(v) => Return { eax: v, pop: 12 },
                None => Decline,
            }
        }
        Kind::HSize => {
            let p = arg(sp, 2);
            match nheap::is_native(p).then(|| nheap::size(p)).flatten() {
                Some(v) => Return { eax: v, pop: 12 },
                None => Decline,
            }
        }
        Kind::HValidate => {
            let p = arg(sp, 2);
            if p == 0 {
                // the whole heap: a damaged native part fails it; else Wine's part decides
                return match nheap::validate_heap(a0) {
                    Some(false) => Return { eax: 0, pop: 12 },
                    _ => Decline,
                };
            }
            match nheap::is_native(p).then(|| nheap::validate(p)).flatten() {
                Some(v) => Return { eax: v, pop: 12 },
                None => Decline,
            }
        }
        Kind::HReAlloc => {
            let p = arg(sp, 2);
            if !nheap::is_native(p) {
                return Decline;
            }
            match nheap::realloc(hot.heap(), arg(sp, 1), p, arg(sp, 3)) {
                None => Decline,
                Some(nheap::Done::Ret(q)) => Return { eax: q, pop: 16 },
                Some(nheap::Done::Fail { raise }) => {
                    let raise_status = b.aux[0].load(Ordering::Relaxed);
                    if raise && raise_status != 0 {
                        // HEAP_GENERATE_EXCEPTIONS: RtlRaiseStatus(STATUS_NO_MEMORY) in the
                        // caller's frame
                        Tail {
                            target: raise_status,
                            arg0: nheap::STATUS_NO_MEMORY,
                        }
                    } else {
                        set_last_error(
                            cpu,
                            nheap::ERROR_NOT_ENOUGH_MEMORY,
                            nheap::STATUS_NO_MEMORY,
                        );
                        Return { eax: 0, pop: 16 }
                    }
                }
            }
        }
        Kind::HDestroy => {
            // Wine's code destroys the heap; the native blocks of it go first
            let peb = rd32(cpu.fs_base as u32 + 0x30);
            nheap::destroy(a0, rd32(peb + 0x18));
            Decline
        }
        Kind::HWalk => heap_walk(a0, arg(sp, 1)),
        Kind::HUserInfo => {
            // (heap, flags, p, void **value, ULONG *flags)
            let (p, pv, pf) = (arg(sp, 2), arg(sp, 3), arg(sp, 4));
            match nheap::is_native(p).then(|| nheap::user_info(p)).flatten() {
                Some((v, f)) => {
                    if pv != 0 {
                        wr32(pv, v);
                    }
                    if pf != 0 {
                        wr32(pf, f);
                    }
                    Return { eax: 1, pop: 20 }
                }
                None => Decline,
            }
        }
        Kind::HSetValue => {
            let p = arg(sp, 2);
            match nheap::is_native(p)
                .then(|| nheap::set_user_value(p, arg(sp, 3)))
                .flatten()
            {
                Some(v) => Return { eax: v, pop: 16 },
                None => Decline,
            }
        }
        Kind::HSetFlags => {
            let p = arg(sp, 2);
            match nheap::is_native(p)
                .then(|| nheap::set_user_flags(p, arg(sp, 3), arg(sp, 4)))
                .flatten()
            {
                Some(Ok(v)) => Return { eax: v, pop: 20 },
                Some(Err(e)) => {
                    set_last_error(cpu, e, 0);
                    Return { eax: 0, pop: 20 }
                }
                None => Decline,
            }
        }
        // N4: cdecl, the caller pops
        Kind::CMemmove => ret0(ncrt::memmove(a0, arg(sp, 1), arg(sp, 2))),
        Kind::CMemset => ret0(ncrt::memset(a0, arg(sp, 1), arg(sp, 2))),
        Kind::CMemcmp => ret0(ncrt::memcmp(a0, arg(sp, 1), arg(sp, 2))),
        Kind::CMemchr => ret0(ncrt::memchr(a0, arg(sp, 1), arg(sp, 2))),
        Kind::CStrlen => ret0(ncrt::strlen(a0)),
        Kind::CStrcmp => ret0(ncrt::strcmp(a0, arg(sp, 1))),
        Kind::CStrncmpDiff => ret0(ncrt::strncmp(a0, arg(sp, 1), arg(sp, 2), true)),
        Kind::CStrncmpSign => ret0(ncrt::strncmp(a0, arg(sp, 1), arg(sp, 2), false)),
        Kind::CStrchr => ret0(ncrt::strchr(a0, arg(sp, 1))),
        Kind::CStrrchr => ret0(ncrt::strrchr(a0, arg(sp, 1))),
        Kind::CStrcpy => ret0(ncrt::strcpy(a0, arg(sp, 1))),
        Kind::CStrcat => ret0(ncrt::strcat(a0, arg(sp, 1))),
        Kind::CSprintf => ret0(ncrt::sprintf(a0, arg(sp, 1), ncrt::Args::new(sp + 12))),
        Kind::CVsprintf => ret0(ncrt::sprintf(a0, arg(sp, 1), ncrt::Args::new(arg(sp, 2)))),
        Kind::CSnprintf => ret0(ncrt::snprintf(
            a0,
            arg(sp, 1),
            arg(sp, 2),
            ncrt::Args::new(sp + 16),
        )),
        // (unsigned __int64 options, buf, count, fmt, locale, va_list)
        Kind::CUcrtVsprintf => ret0(ncrt::ucrt_vsprintf(
            arg(sp, 0) as u64 | (arg(sp, 1) as u64) << 32,
            arg(sp, 2),
            arg(sp, 3),
            arg(sp, 4),
            arg(sp, 5),
            arg(sp, 6),
        )),
        // observers: note the change, then Wine's code makes it
        Kind::CObsLocale | Kind::CObsWLocale => {
            ncrt::observe_setlocale(a0, arg(sp, 1), kind == Kind::CObsWLocale);
            Decline
        }
        Kind::CObsOutFmt => {
            if a0 != 0 {
                ncrt::floats_off();
            }
            Decline
        }
        Kind::CVsnprintf => ret0(ncrt::snprintf(
            a0,
            arg(sp, 1),
            arg(sp, 2),
            ncrt::Args::new(arg(sp, 3)),
        )),
        _ => Decline,
    }
}

thread_local! {
    /// A native walk of (heap, entry) handed over to Wine's walk (the entry's DataAddress set
    /// to NULL): the next call with NULL is Wine's start, not a new native walk.
    static WALK_HANDOVER: std::cell::Cell<Option<(u32, u32)>> = const { std::cell::Cell::new(None) };
}

/// `NTSTATUS RtlWalkHeap(HANDLE heap, RTL_HEAP_WALK_ENTRY *entry)` (32-bit entry: DataAddress
/// +0, DataSize +4, OverheadBytes +8, SegmentIndex +9, Flags +10, the segment/block union
/// +12): the native part of the heap first, then Wine's walk. After the last native entry
/// the entry's DataAddress becomes NULL and Wine's code starts its own walk from it.
fn heap_walk(h: u32, e: u32) -> Outcome {
    if e < crate::guest::MIN_PTR {
        return Outcome::Decline;
    }
    let prev = rd32(e);
    if prev == 0 {
        if WALK_HANDOVER.take() == Some((h, e)) {
            return Outcome::Decline;
        }
    } else if !nheap::is_native(prev) || rd16(e + 10) & 0x1000 != 0 {
        // Wine's entry (its uncommitted-range entries end at a region's end, which may be
        // where a native span starts)
        WALK_HANDOVER.set(None);
        return Outcome::Decline;
    }
    match nheap::walk_next(h, prev) {
        Some(Some(w)) => {
            // the last field first: a fault there leaves the entry unchanged (decline)
            if let Some(s) = w.segment {
                for (k, v) in s.iter().enumerate() {
                    wr32(e + 12 + 4 * k as u32, *v);
                }
            }
            wr32(e + 4, w.size);
            wr32(e + 8, w.overhead as u32 | (w.flags as u32) << 16);
            wr32(e, w.data);
            Outcome::Return { eax: 0, pop: 8 }
        }
        Some(None) => {
            WALK_HANDOVER.set(Some((h, e)));
            wr32(e, 0);
            Outcome::Decline
        }
        None => Outcome::Decline,
    }
}

/// A cdecl result (the caller pops), or decline.
#[inline]
fn ret0(r: Option<u32>) -> Outcome {
    match r {
        Some(eax) => Outcome::Return { eax, pop: 0 },
        None => Outcome::Decline,
    }
}

/// The 32-bit TEB's `LastErrorValue` (+0x34) and, when given, `LastStatusValue` (+0xbf4).
fn set_last_error(cpu: &CpuState, err: u32, status: u32) {
    let teb = cpu.fs_base as u32;
    wr32(teb + 0x34, err);
    if status != 0 {
        wr32(teb + 0xbf4, status);
    }
}

/// Per-binding counters (process exit).
pub fn report() {
    if !ON.load(Ordering::Relaxed) {
        return;
    }
    let n = (COUNT.load(Ordering::Relaxed) as usize).min(CAP);
    let names = NAMES.lock().unwrap();
    let mut rows: Vec<(u64, u64, u64, &str)> = (0..n)
        .map(|i| {
            let b = &binds()[i];
            (
                b.hits.load(Ordering::Relaxed),
                b.declines.load(Ordering::Relaxed),
                b.unbound.load(Ordering::Relaxed),
                names.get(i).map(|s| s.as_str()).unwrap_or("?"),
            )
        })
        .filter(|r| r.0 + r.1 + r.2 != 0)
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.0 + r.1 + r.2));
    let total: u64 = rows.iter().map(|r| r.0 + r.1 + r.2).sum();
    let top = std::env::var("VMMATE_X86_NDLL_TOP")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(80);
    eprintln!(
        "vmmate-x86: ndll pid {}: {} bound exports, {} called, {} calls",
        std::process::id(),
        n,
        rows.len(),
        total
    );
    if PROVIDER_OWN_CALL.load(Ordering::Relaxed) != 0 {
        eprintln!(
            "vmmate-x86: ndll D3D provider: declined {} landed {} copy faults {}",
            OWN_DECLINES.load(Ordering::Relaxed),
            OWN_LANDINGS.load(Ordering::Relaxed),
            OWN_COPY_FAULTS.load(Ordering::Relaxed)
        );
    }
    let census = CENSUS.load(Ordering::Relaxed);
    for (h, d, u, name) in rows.iter().take(top) {
        if census {
            eprintln!("vmmate-x86: ndll census {name} calls {h}");
        } else {
            eprintln!("vmmate-x86: ndll {name} native {h} declined {d} unbound {u}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mul64_body_is_found_at_aligned_entries_only() {
        let mut code = vec![0xccu8; 0x100];
        code[0x20..0x20 + MUL64_BODY.len()].copy_from_slice(&MUL64_BODY);
        code[0x61..0x61 + MUL64_BODY.len()].copy_from_slice(&MUL64_BODY);
        let mut cut = MUL64_BODY;
        cut[28] = 0xc2;
        code[0xa0..0xa0 + cut.len()].copy_from_slice(&cut);
        code[0xf0..].copy_from_slice(&MUL64_BODY[..16]);
        assert_eq!(aligned_matches(&code, &MUL64_BODY, 16), vec![0x20]);
        assert!(aligned_matches(&[], &MUL64_BODY, 16).is_empty());
        // push esi ... pop esi; ret: Mono's mono_llmult (mono/mini/jit-icalls.c,
        // github.com/mono/mono, MIT), as GCC compiles it in Wine Mono
        assert_eq!(
            (MUL64_BODY[0], MUL64_BODY[27], MUL64_BODY[28]),
            (0x56, 0x5e, 0xc3)
        );
    }

    /// 32 bytes of an export: hot-patch padding, then `mov edi,edi; push ebp; mov ebp,esp`,
    /// then a body; the entry at 8.
    fn image() -> [u8; 32] {
        let mut m = [0xccu8; 32];
        m[8..20].copy_from_slice(&[
            0x8b, 0xff, 0x55, 0x8b, 0xec, 0x8b, 0x45, 0x10, 0x85, 0xc0, 0x74, 0x10,
        ]);
        m
    }

    fn window(m: &[u8; 32], addr: usize) -> u128 {
        let lo = addr - PRE as usize;
        u128::from_le_bytes(m[lo..lo + 16].try_into().unwrap())
    }

    /// Bound `post` bytes after the entry (at 8), does the window still match after `patch`?
    fn matches(post: u32, reloc: u128, patch: impl Fn(&mut [u8; 32])) -> bool {
        let mut m = image();
        let addr = 8 + post as usize;
        let keep = window_keep(reloc, post);
        let head = window(&m, addr) & keep;
        patch(&mut m);
        window(&m, addr) & keep == head
    }

    fn detours(m: &mut [u8; 32]) {
        m[8] = 0xe9;
        m[9..13].copy_from_slice(&0x1234_5678u32.to_le_bytes());
    }

    fn hot_patch(m: &mut [u8; 32]) {
        m[3] = 0xe9;
        m[4..8].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        m[8..10].copy_from_slice(&[0xeb, 0xf9]);
    }

    #[test]
    fn hook_trampoline_windows_match() {
        // Detours: E9 rel32 over entry..+4, the trampoline jumps back to entry + 5
        assert!(matches(5, 0, detours));
        // hot patch: the long jump at entry-5, EB F9 at the entry; the original at entry + 2
        assert!(matches(2, 0, hot_patch));
        // the entry binding itself sees both hooks
        assert!(!matches(0, 0, detours));
        assert!(!matches(0, 0, hot_patch));
        // a Detours hook covers entry + 2..+4: the hot-patch binding must not match
        assert!(!matches(2, 0, detours));
        // a change at or after the binding's own address is seen
        assert!(!matches(5, 0, |m| m[13] = 0x90));
        assert!(!matches(5, 0, |m| m[23] ^= 1));
        assert!(!matches(2, 0, |m| m[10] ^= 1));
    }

    #[test]
    fn reloc_bits_cover_whole_bytes_in_the_window() {
        let (lo, hi) = (0x1000, 0x1010);
        // a dword inside: its 4 bytes, 8 bits each
        assert_eq!(reloc_bits(lo, hi, 0x1009), 0xffff_ffffu128 << 72);
        // straddling the start and the end: only the bytes inside
        assert_eq!(reloc_bits(lo, hi, 0x0ffe), 0xffff);
        assert_eq!(reloc_bits(lo, hi, 0x100e), 0xffffu128 << 112);
        // outside
        assert_eq!(reloc_bits(lo, hi, 0x0ffc), 0);
        assert_eq!(reloc_bits(lo, hi, 0x1010), 0);
        // the mask a relocated operand gives leaves its neighbours compared
        let m = reloc_bits(lo, hi, 0x1009);
        assert_eq!(m & byte_bits(8), 0);
        assert_eq!(m & byte_bits(13), 0);
        assert_eq!(m & byte_bits(12), byte_bits(12));
    }

    #[test]
    fn relocated_bytes_are_whole_bytes() {
        assert_eq!(byte_bits(0), 0xff);
        assert_eq!(byte_bits(15), 0xffu128 << 120);
        assert_eq!(first_bytes(PRE), 0xff_ffff_ffff);
        // a relocated dword at window bytes 9..13 (m[12..16] for the entry binding) may change
        // freely, its neighbours may not
        let reloc = (9..13).fold(0, |m, k| m | byte_bits(k));
        assert!(matches(0, reloc, |m| m[12..16].copy_from_slice(&[1, 2, 3, 4])));
        assert!(!matches(0, reloc, |m| m[16] ^= 1));
        assert!(!matches(0, reloc, |m| m[11] ^= 1));
    }

    // ---- ABI 2: slot 1 (docs/designs/d3d-wow64-native.md item 5) ----

    #[test]
    fn kinds_are_listed_in_order() {
        for (i, k) in KINDS.iter().enumerate() {
            assert_eq!(*k as usize, i, "{k:?}");
        }
    }

    #[test]
    fn ndll_call_v2_keeps_the_v1_prefix() {
        use std::mem::offset_of;
        assert_eq!(
            [
                offset_of!(NdllCall, args),
                offset_of!(NdllCall, teb32),
                offset_of!(NdllCall, aux),
                offset_of!(NdllCall, eax),
                offset_of!(NdllCall, pop),
                offset_of!(NdllCall, target),
                offset_of!(NdllCall, arg0),
                offset_of!(NdllCall, esp),
                offset_of!(NdllCall, thread),
            ],
            [0, 32, 40, 56, 60, 64, 72, 80, 88]
        );
        // what a v1 provider reads (its 80 bytes) is what v1 passed: the slot-0 call leaves esp 0
        let c = NdllCall {
            args: [1, 2, 3, 4],
            teb32: 5,
            aux: [6, 7],
            ..Default::default()
        };
        // SAFETY: NdllCall is repr(C), 96 bytes of u64/u32 fields with no padding.
        let b: [u8; 96] = unsafe { std::mem::transmute(c) };
        let mut v1 = [0u8; 80];
        for (k, v) in [1u64, 2, 3, 4, 5, 6, 7].iter().enumerate() {
            v1[8 * k..8 * k + 8].copy_from_slice(&v.to_le_bytes());
        }
        assert_eq!(&b[..80], &v1[..]);
        assert_eq!(&b[80..], &[0; 16]);
    }

    #[test]
    fn provider_owned_survives_adapt() {
        assert!(Kind::ProviderOwned.owns_state() && !Kind::Provider.owns_state());
        let (own, v1) = (&binds()[CAP - 2], &binds()[CAP - 3]);
        for _ in 0..4 * ADAPT_WINDOW {
            adapt(own, Kind::ProviderOwned, true);
            adapt(v1, Kind::Provider, true);
        }
        assert!(!own.dropped.load(Ordering::Relaxed));
        // the control: a slot-0 binding that declines everything goes
        if adapt_on() {
            assert!(v1.dropped.load(Ordering::Relaxed));
        }
    }

    static T_HOST: AtomicU64 = AtomicU64::new(0);

    unsafe extern "C" fn t_abi1() -> u32 {
        1
    }
    unsafe extern "C" fn t_abi2() -> u32 {
        PROVIDER_ABI_OWN
    }
    unsafe extern "C" fn t_exports(n: *mut u32) -> *const NdllExport {
        // SAFETY: read_exports passes its counter.
        unsafe { *n = 0 };
        std::ptr::null()
    }
    unsafe extern "C" fn t_host_ok(h: *const NdllHost) -> u32 {
        T_HOST.store(h as u64, Ordering::Relaxed);
        0
    }
    unsafe extern "C" fn t_host_no(_: *const NdllHost) -> u32 {
        1
    }

    /// The hash a 9-argument method of the test provider returns.
    fn t_hash(args: &[u32], teb: u32, aux: u32) -> u32 {
        args.iter()
            .fold(0u32, |a, &v| a.wrapping_mul(31).wrapping_add(v))
            ^ teb
            ^ aux
    }

    /// The test provider: 7 a 9-argument stdcall method (4 inline, 5 read from esp through
    /// copy_in), 8 a tail call, 9 a decline, 10 a copy past the guest's end, 11 an output
    /// written through copy_out.
    unsafe extern "C" fn t_call(id: u32, c: *mut NdllCall) -> u32 {
        // SAFETY: the emulator passes its NdllCall; the host table is static.
        let (c, h) = unsafe {
            (
                &mut *c,
                &*(T_HOST.load(Ordering::Relaxed) as *const NdllHost),
            )
        };
        // the per-thread block: the one this provider left on the thread's last call, or none
        assert!(c.thread == 0 || c.thread == 0xb10c);
        c.thread = 0xb10c;
        match id {
            7 => {
                let mut s = [0u8; 20];
                // SAFETY: 20 bytes of our own.
                if unsafe { (h.copy_in)(s.as_mut_ptr(), c.esp + 4 + 16, 20) } != 0 {
                    return 1;
                }
                let mut a: Vec<u32> = c.args.iter().map(|&v| v as u32).collect();
                a.extend(
                    s.chunks(4)
                        .map(|w| u32::from_le_bytes(w.try_into().unwrap())),
                );
                c.eax = t_hash(&a, c.teb32 as u32, c.aux[0] as u32);
                c.pop = 36;
                NDLL_RETURN
            }
            8 => {
                c.target = 0x0040_1000;
                c.arg0 = 0xdead;
                NDLL_TAIL
            }
            10 => {
                let mut s = [0u8; 8];
                // SAFETY: as above.
                match unsafe { (h.copy_in)(s.as_mut_ptr(), u64::MAX - 3, 8) } {
                    -1 => 1,
                    _ => NDLL_RETURN,
                }
            }
            11 => {
                let v = 0x1234_5678u32.to_le_bytes();
                // SAFETY: 4 bytes of our own.
                if unsafe { (h.copy_out)(c.esp + 4 + 32, v.as_ptr(), 4) } != 0 {
                    return 1;
                }
                c.eax = 0;
                c.pop = 36;
                NDLL_RETURN
            }
            _ => 1,
        }
    }

    #[test]
    fn slot1_abi2_round_trip() {
        // refused: another ABI, a host table the provider does not take
        // SAFETY: the test provider's entry points.
        unsafe {
            assert!(own_from(t_abi1, t_exports, t_call, t_host_ok).is_none());
            assert!(own_from(t_abi2, t_exports, t_call, t_host_no).is_none());
        }
        assert_eq!(PROVIDER_OWN_CALL.load(Ordering::Relaxed), 0);
        let b = &binds()[CAP - 1];
        let mut hot = ThreadHot::default();
        assert!(matches!(own_call(b, 0x1000, 0, &mut hot), Outcome::Decline));
        // SAFETY: as above.
        assert!(unsafe { own_from(t_abi2, t_exports, t_call, t_host_ok) }.is_some());
        let h = T_HOST.load(Ordering::Relaxed) as *const NdllHost;
        // SAFETY: the provider stored the emulator's static table.
        assert_eq!(unsafe { ((*h).size, (*h).abi) }, (40, PROVIDER_ABI_OWN));
        b.aux[0].store(0xaa, Ordering::Relaxed);
        // a guest stack: the return address, then 9 arguments
        let mut stack: Vec<u32> = vec![0x0040_1234, 11, 22, 33, 44, 55, 66, 77, 88, 99];
        let esp = stack.as_ptr() as u64;
        let teb = 0x7ffd_e000u64;
        b.pid.store(7, Ordering::Relaxed);
        match own_call(b, esp, teb, &mut hot) {
            Outcome::Return { eax, pop } => {
                assert_eq!((eax, pop), (t_hash(&stack[1..], teb as u32, 0xaa), 36));
            }
            _ => panic!("9-argument call not served"),
        }
        // the provider's per-thread block is kept for the thread's next call (t_call checks it)
        assert_eq!(hot.provider, 0xb10c);
        // a tail call: a jump, and the stack (This) untouched
        b.pid.store(8, Ordering::Relaxed);
        assert!(matches!(
            own_call(b, esp, teb, &mut hot),
            Outcome::Jump {
                target: 0x0040_1000
            }
        ));
        assert_eq!(stack[1], 11);
        // declines are counted (never adapted)
        let d = OWN_DECLINES.load(Ordering::Relaxed);
        b.pid.store(9, Ordering::Relaxed);
        assert!(matches!(own_call(b, esp, teb, &mut hot), Outcome::Decline));
        // a copy past the guest's end fails without touching memory
        let f = OWN_COPY_FAULTS.load(Ordering::Relaxed);
        b.pid.store(10, Ordering::Relaxed);
        assert!(matches!(own_call(b, esp, teb, &mut hot), Outcome::Decline));
        assert!(OWN_DECLINES.load(Ordering::Relaxed) >= d + 2);
        assert!(OWN_COPY_FAULTS.load(Ordering::Relaxed) > f);
        // an output written through copy_out
        b.pid.store(11, Ordering::Relaxed);
        assert!(matches!(
            own_call(b, stack.as_mut_ptr() as u64, teb, &mut hot),
            Outcome::Return { eax: 0, pop: 36 }
        ));
        assert_eq!(stack[9], 0x1234_5678);
        // an ESP whose arguments wrap declines before any read (a faulting read is
        // tests/ndll_guest_copy.rs': this binary installs no fault handler)
        assert!(matches!(
            own_call(b, u64::MAX - 2, teb, &mut hot),
            Outcome::Decline
        ));
        // no call was left unfinished
        assert_eq!(OWN_LANDINGS.load(Ordering::Relaxed), 0);
        // SAFETY: as above.
        assert_eq!(unsafe { ((*h).landed)() }, 0);
        // a call that never returned (as after T1's landing pad) is seen at the next one
        hot.in_own = true;
        b.pid.store(9, Ordering::Relaxed);
        assert!(matches!(own_call(b, esp, teb, &mut hot), Outcome::Decline));
        // SAFETY: as above.
        assert_eq!(unsafe { ((*h).landed)() }, 1);
        assert!(!hot.in_own);
    }

    /// Every slot-0 provider export: all seven ntdll SRW exports and both FlsGetValue exports
    /// stay translated; the three critical-section exports stay bound (with or without slot 0).
    #[test]
    fn provider_filter_excludes_srw_and_fls_only() {
        const CHILD: &str = "VMMATE_XTAJIT_TEST_PROV_FILTER";
        let srw = [
            "RtlAcquireSRWLockExclusive",
            "RtlAcquireSRWLockShared",
            "RtlReleaseSRWLockExclusive",
            "RtlReleaseSRWLockShared",
            "RtlTryAcquireSRWLockExclusive",
            "RtlTryAcquireSRWLockShared",
            "RtlInitializeSRWLock",
        ];
        let cs = [
            ("RtlEnterCriticalSection", Intrinsic::EnterCriticalSection),
            ("RtlLeaveCriticalSection", Intrinsic::LeaveCriticalSection),
            (
                "RtlTryEnterCriticalSection",
                Intrinsic::TryEnterCriticalSection,
            ),
        ];
        if std::env::var_os(CHILD).is_some() {
            let pexp = |m: &str, name: &str, id: u32, aux: [Option<&str>; 2]| ProviderExport {
                module: m.to_string(),
                name: name.to_string(),
                id,
                aux: aux.map(|a| a.map(str::to_string)),
            };
            let wake = [Some("RtlWakeAddressSingle"), Some("RtlWakeAddressAll")];
            let slot0 = Provider {
                exports: vec![
                    pexp("ntdll.dll", "RtlEnterCriticalSection", 1, [None, None]),
                    pexp("ntdll.dll", "RtlLeaveCriticalSection", 2, [None, None]),
                    pexp("ntdll.dll", "RtlTryEnterCriticalSection", 3, [None, None]),
                    pexp("ntdll.dll", "RtlAcquireSRWLockExclusive", 4, [None, None]),
                    pexp("ntdll.dll", "RtlAcquireSRWLockShared", 5, [None, None]),
                    pexp("ntdll.dll", "RtlReleaseSRWLockExclusive", 6, wake),
                    pexp("ntdll.dll", "RtlReleaseSRWLockShared", 7, wake),
                    pexp(
                        "ntdll.dll",
                        "RtlTryAcquireSRWLockExclusive",
                        8,
                        [None, None],
                    ),
                    pexp("ntdll.dll", "RtlTryAcquireSRWLockShared", 9, [None, None]),
                    pexp("ntdll.dll", "RtlInitializeSRWLock", 10, [None, None]),
                    pexp("kernelbase.dll", "FlsGetValue", 11, [None, None]),
                    pexp("kernel32.dll", "FlsGetValue", 11, [None, None]),
                ],
            };
            let mk = |names: &[&str]| -> Vec<Export> {
                names
                    .iter()
                    .enumerate()
                    .map(|(i, &n)| Export {
                        name: n.to_string(),
                        rva: 0x1000 + 0x10 * i as u32,
                    })
                    .collect()
            };
            let nt_exports = mk(&[
                "RtlEnterCriticalSection",
                "RtlLeaveCriticalSection",
                "RtlTryEnterCriticalSection",
                "RtlAcquireSRWLockExclusive",
                "RtlAcquireSRWLockShared",
                "RtlReleaseSRWLockExclusive",
                "RtlReleaseSRWLockShared",
                "RtlTryAcquireSRWLockExclusive",
                "RtlTryAcquireSRWLockShared",
                "RtlInitializeSRWLock",
                "RtlWakeAddressSingle",
                "RtlWakeAddressAll",
            ]);
            let nt_with =
                select_export_binds(0x1000_0000, "ntdll.dll", &nt_exports, Some(&slot0), None);
            assert_eq!(nt_with.len(), 3);
            for (name, t0) in cs {
                assert!(
                    nt_with.iter().any(|b| {
                        b.name == format!("ntdll.dll!{name}")
                            && b.kind == Kind::Provider
                            && b.t0 == t0
                    }),
                    "missing provider CS bind for {name}"
                );
            }
            for name in srw {
                assert!(
                    !nt_with
                        .iter()
                        .any(|b| b.name == format!("ntdll.dll!{name}")),
                    "SRW export unexpectedly bound: {name}"
                );
            }
            // without a provider, CS_T0 still binds the three critical sections as Kind::Body
            let nt_no = select_export_binds(0x1000_0000, "ntdll.dll", &nt_exports, None, None);
            assert_eq!(nt_no.len(), 3);
            for (name, t0) in cs {
                assert!(nt_no.iter().any(|b| {
                    b.name == format!("ntdll.dll!{name}") && b.kind == Kind::Body && b.t0 == t0
                }));
            }
            let fls = mk(&["FlsGetValue"]);
            for m in ["kernel32.dll", "kernelbase.dll"] {
                let got = select_export_binds(0x2000_0000, m, &fls, Some(&slot0), None);
                assert!(got.is_empty(), "{m}!FlsGetValue unexpectedly bound");
            }
            return;
        }
        for name in srw {
            assert!(provider_export_excluded("ntdll.dll", name));
            assert!(!provider_export_excluded("kernel32.dll", name));
        }
        assert!(provider_export_excluded("kernel32.dll", "FlsGetValue"));
        assert!(provider_export_excluded("kernelbase.dll", "FlsGetValue"));
        assert!(!provider_export_excluded("ntdll.dll", "FlsGetValue"));
        for (name, _) in cs {
            assert!(!provider_export_excluded("ntdll.dll", name));
        }
        let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "ndll::tests::provider_filter_excludes_srw_and_fls_only",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .output()
            .expect("child");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// CRT family switches gate the real export-selection path with no unconditional Body
    /// fallback: CRT_MEM=0 (memset), CRT_SHORT=0 (memchr), CRT_SCAN=0 (strlen), master CRT=0
    /// (all ten CRT_T0 names, while CRT heap stays independent), and default enabled.
    #[test]
    fn crt_family_switches_gate_bindings() {
        const CASE: &str = "VMMATE_XTAJIT_TEST_CRT_SWITCH_CASE";
        if let Ok(case) = std::env::var(CASE) {
            let exports: Vec<Export> = [
                "memset",
                "memcpy",
                "memmove",
                "memchr",
                "strcmp",
                "strchr",
                "strrchr",
                "strcpy",
                "strcat",
                "strlen",
                "malloc",
                "_get_heap_handle",
            ]
            .iter()
            .enumerate()
            .map(|(i, &n)| Export {
                name: n.to_string(),
                rva: 0x1000 + 0x10 * i as u32,
            })
            .collect();
            let binds = select_export_binds(0x1000_0000, "msvcrt.dll", &exports, None, None);
            let has = |n: &str| binds.iter().any(|b| b.name == format!("msvcrt.dll!{n}"));
            let find_bind = |n: &str| binds.iter().find(|b| b.name == format!("msvcrt.dll!{n}"));
            // CRT heap stays controlled by HEAP/CRT_HEAP, independent of CRT switches
            assert!(
                find_bind("malloc").is_some_and(|b| b.kind == Kind::MMalloc),
                "{case}: malloc should stay bound"
            );
            let mem = ["memset", "memcpy", "memmove"];
            let short = ["memchr", "strcmp", "strchr", "strrchr", "strcpy", "strcat"];
            let scan = ["strlen"];
            let (want_mem, want_short, want_scan) = match case.as_str() {
                "default" => (true, true, true),
                "crt_mem_0" => (false, true, true),
                "crt_short_0" => (true, false, true),
                "crt_scan_0" => (true, true, false),
                "crt_0" => (false, false, false),
                other => panic!("unknown case {other}"),
            };
            for n in mem {
                assert_eq!(has(n), want_mem, "{case}: {n}");
            }
            for n in short {
                assert_eq!(has(n), want_short, "{case}: {n}");
            }
            for n in scan {
                assert_eq!(has(n), want_scan, "{case}: {n}");
            }
            if want_mem {
                let b = find_bind("memset").unwrap();
                assert_eq!((b.kind, b.t0), (Kind::CMemset, Intrinsic::Memset));
            }
            if want_short {
                let b = find_bind("memchr").unwrap();
                assert_eq!((b.kind, b.t0), (Kind::CMemchr, Intrinsic::Memchr));
            }
            if want_scan {
                let b = find_bind("strlen").unwrap();
                assert_eq!((b.kind, b.t0), (Kind::CStrlen, Intrinsic::Strlen));
            }
            // ntdll.dll is also in CRT and follows the same switches
            let nt_exports: Vec<Export> = ["memset", "memchr", "strlen"]
                .iter()
                .enumerate()
                .map(|(i, &n)| Export {
                    name: n.to_string(),
                    rva: 0x2000 + 0x10 * i as u32,
                })
                .collect();
            let nt_binds = select_export_binds(0x2000_0000, "ntdll.dll", &nt_exports, None, None);
            let nt_has = |n: &str| nt_binds.iter().any(|b| b.name == format!("ntdll.dll!{n}"));
            assert_eq!(nt_has("memset"), want_mem, "{case}: ntdll!memset");
            assert_eq!(nt_has("memchr"), want_short, "{case}: ntdll!memchr");
            assert_eq!(nt_has("strlen"), want_scan, "{case}: ntdll!strlen");
            return;
        }
        type Case<'a> = (&'a str, &'a [(&'a str, &'a str)]);
        let cases: &[Case] = &[
            ("default", &[]),
            ("crt_mem_0", &[("VMMATE_X86_NDLL_CRT_MEM", "0")]),
            ("crt_short_0", &[("VMMATE_X86_NDLL_CRT_SHORT", "0")]),
            ("crt_scan_0", &[("VMMATE_X86_NDLL_CRT_SCAN", "0")]),
            ("crt_0", &[("VMMATE_X86_NDLL_CRT", "0")]),
        ];
        let exe = std::env::current_exe().expect("test binary");
        for &(name, env) in cases {
            let mut cmd = std::process::Command::new(&exe);
            cmd.args([
                "--exact",
                "ndll::tests::crt_family_switches_gate_bindings",
                "--test-threads=1",
            ]);
            for k in [
                "VMMATE_X86_NDLL",
                "VMMATE_X86_NDLL_T0",
                "VMMATE_X86_NDLL_HEAP",
                "VMMATE_X86_NDLL_CRT_HEAP",
                "VMMATE_X86_NDLL_HEAP_T0",
                "VMMATE_X86_NDLL_CRT",
                "VMMATE_X86_NDLL_CRT_MEM",
                "VMMATE_X86_NDLL_CRT_SCAN",
                "VMMATE_X86_NDLL_CRT_SHORT",
            ] {
                cmd.env_remove(k);
            }
            let out = cmd
                .envs(env.iter().copied())
                .env(CASE, name)
                .output()
                .expect("child");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "{name} ({env:?}):\n{stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}
