//! Native implementations of guest functions called from generated code (docs/designs/
//! native-dlls.md §2.4, lane B hooks H1-H4; i386 guests).
//!
//! A *bound* guest address (an export of a system DLL) gets a translation whose first host
//! instructions call native code instead of emulating the x86 body:
//! - **T1** ([`NativeBind::f`]): a call through the `ncall` stub, which spills the guest state to
//!   the [`CpuState`], calls `f(state, esp, ecx, edx, ctx)` with the Apple ABI and reloads the
//!   state. `f` returns, declines (the x86 body runs, translated right after the call) or
//!   tail-calls another guest address. A host fault inside `f` resumes at the stub's landing
//!   pad as a decline (H3): `f` must touch guest memory before it commits anything.
//! - **T0** ([`Intrinsic`]): the fast path emitted inline (LSE atomics), with T1 (or the x86
//!   body) as the slow path.
//!
//! The binding holds the *entry window* (the bytes around the address, relocated bytes masked
//! out) it was made for: a translation is made with the native call only while guest memory
//! still holds those bytes, and every write to the page drops the translation, so a hot patch or
//! a Detours hook runs the guest's own code from then on.

use crate::CpuState;
use std::sync::atomic::{AtomicU64, Ordering};

/// What a T1 function did: `code` = kind | pop << 16 (stdcall argument bytes the return pops),
/// `value` = EAX | EDX << 32 for [`NATIVE_RETURN`], the guest target for [`NATIVE_TAIL`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NativeRet {
    pub code: u64,
    pub value: u64,
}

/// Return to the guest caller: EAX (and EDX) from `value`, pop the return address and `pop`
/// argument bytes.
pub const NATIVE_RETURN: u64 = 0;
/// Run the guest's own x86 code of the function (nothing was changed).
pub const NATIVE_DECLINE: u64 = 1;
/// Continue the guest at `value` with the stack as the function left it (a tail call).
pub const NATIVE_TAIL: u64 = 2;

impl NativeRet {
    pub const fn ret(eax: u32, pop: u32) -> Self {
        NativeRet {
            code: NATIVE_RETURN | (pop as u64) << 16,
            value: eax as u64,
        }
    }
    pub const fn ret64(v: u64, pop: u32) -> Self {
        NativeRet {
            code: NATIVE_RETURN | (pop as u64) << 16,
            value: v,
        }
    }
    pub const fn decline() -> Self {
        NativeRet {
            code: NATIVE_DECLINE,
            value: 0,
        }
    }
    pub const fn tail(target: u32) -> Self {
        NativeRet {
            code: NATIVE_TAIL,
            value: target as u64,
        }
    }
}

/// A T1 function: `(state, guest ESP, ECX, EDX, binding context)`. The state's general
/// registers, flags and XMM0-7 are current (spilled by the stub) and are reloaded after the
/// call, so the function may also change them. It must not block, call back into the guest or
/// raise; it runs with the thread inside the emulator (suspends wait for its return).
pub type NativeFn = unsafe extern "C" fn(*mut CpuState, u64, u64, u64, u64) -> NativeRet;

/// Inline fast paths (T0), all for 32-bit stdcall exports with a 4-byte aligned first argument
/// (anything else takes the slow path).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Intrinsic {
    None,
    /// `LONG InterlockedIncrement(LONG volatile *)` (pop 4)
    InterlockedIncrement,
    /// `LONG InterlockedDecrement(LONG volatile *)` (pop 4)
    InterlockedDecrement,
    /// `LONG InterlockedExchange(LONG volatile *, LONG)` (pop 8)
    InterlockedExchange,
    /// `LONG InterlockedExchangeAdd(LONG volatile *, LONG)` (pop 8)
    InterlockedExchangeAdd,
    /// `LONG InterlockedCompareExchange(LONG volatile *, LONG xchg, LONG cmp)` (pop 12)
    InterlockedCompareExchange,
    /// `NTSTATUS RtlEnterCriticalSection(RTL_CRITICAL_SECTION *)` (pop 4): the uncontended
    /// acquire and the owner's recursion.
    EnterCriticalSection,
    /// `NTSTATUS RtlLeaveCriticalSection(RTL_CRITICAL_SECTION *)` (pop 4): releases with no
    /// other thread waiting.
    LeaveCriticalSection,
    /// `BOOL RtlTryEnterCriticalSection(RTL_CRITICAL_SECTION *)` (pop 4): complete (TRUE for
    /// a free lock or the owner's recursion, FALSE when another thread holds it).
    TryEnterCriticalSection,
    /// `DWORD GetLastError(void)` / `RtlGetLastWin32Error`: the 32-bit TEB's LastErrorValue
    /// (+0x34), no arguments.
    GetLastError,
    /// CRT (cdecl, the C standard's semantics): `void *memset(void *, int, size_t)` for
    /// sizes up to 64 bytes.
    Memset,
    /// `memcpy` / `memmove` up to 64 bytes (every byte is loaded before the first store, so
    /// overlapping ranges move correctly).
    Memmove,
    /// `size_t strlen(const char *)`: aligned 8-byte words (never crossing a page).
    Strlen,
    /// `void *memchr(const void *, int, size_t)` with n = 0 (NULL); the rest: slow path.
    Memchr0,
    /// `int strcmp(const char *, const char *)` byte by byte, -1/0/1 (unsigned bytes).
    Strcmp,
    /// `char *strchr(const char *, int)` byte by byte (c = 0 finds the terminator).
    Strchr,
    /// `char *strrchr(const char *, int)` byte by byte.
    Strrchr,
    /// `char *strcpy(char *, const char *)`: the source's length first, then the copy.
    Strcpy,
    /// `char *strcat(char *, const char *)`: both lengths first, then the copy.
    Strcat,
    /// `PVOID RtlAllocateHeap(HANDLE, ULONG flags, SIZE_T)` (pop 12): a block of up to 128
    /// bytes from this thread's native-heap fast block ([`HeapT0`]; nheap::model::alloc).
    HeapAlloc,
    /// `BOOLEAN RtlFreeHeap(HANDLE, ULONG flags, PVOID)` (pop 12): a native block of a T0 class
    /// back to the fast block's bin (nheap::model::free).
    HeapFree,
    /// CRT `void *malloc(size_t)` (cdecl) on the CRT's heap: [`NativeBind::aux`] is the host
    /// address of the binding's word that holds the guest address of the CRT's heap-handle
    /// variable (0 or u32::MAX: not known yet, T1).
    CrtMalloc,
    /// CRT `void free(void *)` (cdecl).
    CrtFree,
    /// `LPVOID TlsGetValue(DWORD)` (pop 4): an index below 64 reads the 32-bit TEB's
    /// TlsSlots (+0xe10), 64..1088 the per-thread TlsExpansionSlots array (+0xf94) when the
    /// thread has one, and success clears LastErrorValue (+0x34), as documented; the rest
    /// (an invalid index, no expansion array yet) takes the slow path.
    TlsGetValue,
    /// `BOOL TlsSetValue(DWORD, LPVOID)` (pop 8): the same slots written, TRUE, the last
    /// error untouched; the slow path as for [`Intrinsic::TlsGetValue`] (the x86 code
    /// allocates a missing expansion array).
    TlsSetValue,
    /// `void SetLastError(DWORD)` / `RtlSetLastWin32Error` / `RtlRestoreLastWin32Error`
    /// (pop 4): LastErrorValue (+0x34) written, nothing else.
    SetLastError,
    /// `USHORT QueryDepthSList(PSLIST_HEADER)` / `RtlQueryDepthSList` (pop 4): the 32-bit
    /// header's `Depth` (+4, 16 bits) of an 8-byte aligned, non-NULL header.
    SListDepth,
    /// `int64 f(int64 a, int64 b)` (cdecl, pop 0): the 64-bit multiply an i386 compiler emits
    /// for `a * b` as its own function (Mono's `mono_llmult`, the JIT's helper for every
    /// `long` product): `push esi; mov ecx,[esp+16]; mov esi,[esp+8]; mov eax,ecx; mul esi;
    /// imul ecx,[esp+12]; add edx,ecx; imul esi,[esp+20]; add edx,esi; pop esi; ret`. EDX:EAX =
    /// the low 64 bits of a * b, ECX and the flags as that body leaves them; never slow.
    Mul64,
    /// Busy peek for lock acquires (`AcquireSRWLockExclusive`): the first argument points at
    /// a lock word that is 0 when free (`SRWLOCK_INIT`, the documented initializer); a
    /// nonzero word (held or contended) goes straight to the x86 body without the T1 call,
    /// whose implementation would only decline it.
    PeekFree,
    /// Peek for the heap exports' post-prologue bindings (a hook's trampoline continuing into
    /// the export's body): the block pointer (argument 2, `[esp+12]`) is a native block per the
    /// span map at `NativeBind::aux` (kind 1 or 2), else straight to the x86 body.
    PeekNativeArg2,
    /// The same after the frame is set up (`push ebp; mov ebp, esp`: argument 2 at
    /// `[esp+16]`).
    PeekNativeArg2Framed,
    /// `PSLIST_ENTRY RtlInterlockedFlushSList(PSLIST_HEADER)` (pop 4): empty-list fast path
    /// (8-byte aligned header >= 64 KiB whose 64-bit acquire load has a zero low 32-bit head
    /// returns NULL); non-empty or invalid header takes T1/slow path.
    SListFlushEmpty,
    /// CRT cdecl count-0 fast path (`strncmp`, `_strnicmp`, `_strnicmp_l`): `[esp+12] == 0`
    /// returns 0 without reading either pointer; nonzero count takes slow path.
    CrtCount0,
    /// CRT `int memcmp(const void *, const void *, size_t)` (cdecl): `n == 0` returns 0 without
    /// reading pointers; `1..=16` validates both pointers (`>= 64 KiB`, no 32-bit wrap) and
    /// compares in exact unsigned byte order returning `-1/0/1`; `> 16` or invalid takes slow path.
    Memcmp,
    /// CRT `void *memchr(const void *, int, size_t)` (cdecl): `n == 0` returns 0 without reading
    /// pointer; `1..=8` validates pointer (`>= 64 KiB`, no 32-bit wrap) and scans in byte order
    /// with early exit; `> 8` or invalid takes slow path. Works with or without T1.
    Memchr,
    /// CRT/ntdll `size_t wcslen(const wchar_t *)` (cdecl): up to 32 code units with per-unit
    /// `ldrh` (no overread past NUL), guarding `< 64 KiB` and 4 GiB wrap; longer/invalid -> slow.
    Wcslen,
    /// CRT `int wcscmp(const wchar_t *, const wchar_t *)` (cdecl, `-1/0/1`): up to 32 code units
    /// with per-unit `ldrh` (no overread past NUL or mismatch); longer/invalid -> slow.
    WcscmpSign,
    /// ntdll `int wcscmp(const wchar_t *, const wchar_t *)` (cdecl, unit difference): up to 32
    /// code units with per-unit `ldrh` (no overread past NUL or mismatch); longer/invalid -> slow.
    WcscmpDiff,
    /// CRT/ntdll `int _wcsnicmp(const wchar_t *, const wchar_t *, size_t)` (cdecl, lowered unit
    /// difference): `n == 0` returns 0 without reading pointers; up to 32 ASCII code units
    /// folding `A-Z` only, declining non-ASCII (`>= 0x80`), longer counts or invalid/wrapping
    /// pointers to slow path.
    Wcsnicmp,
}

/// A native binding of a guest address.
#[derive(Clone, Copy, Debug)]
pub struct NativeBind {
    /// T1 function (slow path of an intrinsic); None: the x86 body is the slow path.
    pub f: Option<NativeFn>,
    /// passed to `f`
    pub ctx: u64,
    pub intrinsic: Intrinsic,
    /// The lean stub (i386 Windows ABI): EAX/ECX/EDX, EFLAGS and every XMM register are
    /// volatile across a call, so nothing is saved for `f` but lr; the 8 guest GPRs are
    /// stored (store only: `f` may read them from the state, and the landing pad restarts
    /// from them), flags come back "materialized" (unspecified, valid), XMM as `f` left them.
    /// A decline puts EAX/ECX/EDX back for the x86 body. `f` must not change guest
    /// registers through the state. ~2.8 ns of overhead against ~10 for the full spill
    /// (false: every GPR, the lazy flags and XMM0-7 saved and reloaded).
    pub leaf: bool,
    /// The entry window `[addr - WINDOW_PRE, addr - WINDOW_PRE + 16)` as bound, with the
    /// bytes to compare (`keep`; relocated bytes masked out).
    pub head: u128,
    pub keep: u128,
    /// Intrinsic-specific host address ([`Intrinsic::CrtMalloc`] / [`Intrinsic::CrtFree`]).
    pub aux: u64,
    /// An import thunk (`jmp [slot]`, e.g. kernel32's exports that forward into kernelbase):
    /// the guest address of the thunk's 32-bit slot operand, else 0. The native code stands
    /// for the export the slot named when the binding was made ([`Self::thunk_expect`]), so
    /// it runs only while the slot holds exactly that export and the export is bound and
    /// unhooked: checked when the thunk is translated, and the slot is compared with
    /// `thunk_expect` on every call (an IAT write is not a code write and drops no
    /// translation).
    pub thunk: u64,
    /// For an import thunk: the guest address of the export its slot was bound to (the
    /// import the image's descriptor names, resolved by name), else 0.
    pub thunk_expect: u64,
    /// Stable binding identity for `tc::digest` under `VMMATE_X86_TC_STABLEKEY=1` (hash of
    /// provider/dll, export, kind, post, builtin; 0 falls back to the host function offset).
    pub stable_id: u64,
}

/// What the inline heap paths ([`Intrinsic::HeapAlloc`] and friends) need from the native heap
/// (vmmate-xtajit's nheap, native-dlls.md 4.3), registered once by the host.
#[derive(Clone, Copy, Debug)]
pub struct HeapT0 {
    /// Host address of the span map: `[u32; 1 << 16]`, entry of guest address `a` at `a >> 16`
    /// (kind << 30 | heap id << 16 | class << 8 | piece).
    pub spanmap: u64,
    /// Host address of `[ClassT0; 16]` (classes 0..16: blocks of 8..128 bytes).
    pub classes: u64,
    /// Offset of the thread's fast-block pointer from the guest state pointer (0: none yet).
    pub hfb_off: u32,
    /// Bytes between a thread cache's ways (the fast block is way 0; the inline paths serve
    /// every way: a CRT's own heap and private heaps land in the others).
    pub way_size: u32,
    /// Ways of a thread cache.
    pub ways: u32,
    /// Host address of heap 0's generation word (u32; heap `id`'s at `gens + id * gen_stride`),
    /// bumped by `HeapDestroy`. A way holds the generation it adopted at `+12`: a way whose
    /// generation is not its heap's current one belongs to a destroyed heap and must not be
    /// used (one load and compare in the inline paths; ways are owner-only, so `HeapDestroy`
    /// writes no other thread's way: the generation alone makes a stale way inert).
    pub gens: u64,
    pub gen_stride: u32,
}

/// Per T0 class: ceil(2^40 / block), the block size and the bytes of a run holding blocks.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ClassT0 {
    pub recip: u64,
    pub block: u32,
    pub run_bytes: u32,
}

/// Registered by the host before the first heap binding ([`HeapT0`]).
pub static HEAP_T0: std::sync::OnceLock<HeapT0> = std::sync::OnceLock::new();

/// Bytes watched around an x64-heap entry point (`[-X64_HEAP_PRE, +X64_HEAP_POST)` = 24 bytes):
/// `-8..-4` covers hot-patch padding and `-4..0` ARM64EC's entry-thunk offset; `0..+16` covers
/// any x64/ARM64 inline hook and the 14-byte ARM64EC `.hexpthk` fast-forward sequence
/// (`mov rax, rsp; mov [rax+0x20], rbx; push rbp; pop rbp; jmp rel32`).
pub(crate) const X64_HEAP_PRE: u64 = 8;
pub(crate) const X64_HEAP_POST: u64 = 16;
pub(crate) const X64_HEAP_WIN: usize = (X64_HEAP_PRE + X64_HEAP_POST) as usize;

/// Superset dependency window (`[-DEP_PRE, +DEP_POST)`) used by `Block::deps` indexing, SMC
/// protection, and invalidation: covers both i386 `NativeBind`'s `[-5, +11)` and x64-heap's
/// `[-8, +16)`.
pub(crate) const DEP_PRE: u64 = X64_HEAP_PRE;
pub(crate) const DEP_POST: u64 = X64_HEAP_POST;
const _: () = assert!(DEP_PRE >= WINDOW_PRE && DEP_POST >= 16 - WINDOW_PRE);

/// Prefix of Wine/Windows' 14-byte ARM64EC `.hexpthk` fast-forward sequence
/// (`dlls/ntdll/signal_arm64ec.c`: `48 8b c4 48 89 58 20 55 5d e9 <rel32>`).
const FFWD_PREFIX: [u8; 10] = [0x48, 0x8b, 0xc4, 0x48, 0x89, 0x58, 0x20, 0x55, 0x5d, 0xe9];

/// Read the 24-byte `[-8, +16)` window around `addr` without faulting if unmapped.
pub(crate) fn read_x64_heap_window(addr: u64) -> Option<[u8; X64_HEAP_WIN]> {
    if addr < X64_HEAP_PRE {
        return None;
    }
    let lo = addr - X64_HEAP_PRE;
    if !(super::code_readable(lo) && super::code_readable(lo + 9)) {
        return None;
    }
    super::xcopy::read::<X64_HEAP_WIN>(lo)
}

/// If `entry_bytes` (starting at `addr`) begins with an ARM64EC `.hexpthk` fast-forward
/// sequence, return its decoded jump target (`#RtlAllocateHeap` / `#RtlFreeHeap`).
pub(crate) fn ffwd_target(addr: u64, entry_bytes: &[u8]) -> Option<u64> {
    if entry_bytes.len() < 14 || entry_bytes[..10] != FFWD_PREFIX {
        return None;
    }
    let rel = i32::from_le_bytes([
        entry_bytes[10],
        entry_bytes[11],
        entry_bytes[12],
        entry_bytes[13],
    ]);
    Some(addr.wrapping_add(14).wrapping_add(rel as i64 as u64))
}

/// Snapshot of an x64-heap entry point's `[-8, +16)` bytes taken at registration time, plus its
/// decoded ARM64EC `.hexpthk` fast-forward target when the entry is a fast-forward stub.
/// If `valid` is false (or a decoded fast-forward target could not be read), [`Self::matches`]
/// fails closed and the export is never armed.
#[derive(Clone, Copy, Debug)]
pub struct EntryWatch {
    pub addr: u64,
    pub bytes: [u8; X64_HEAP_WIN],
    pub valid: bool,
    pub ffwd_addr: u64,
    pub ffwd_bytes: [u8; X64_HEAP_WIN],
    pub ffwd_valid: bool,
}

impl EntryWatch {
    /// Snapshot `[-8, +16)` around `addr` and, if `addr` is an ARM64EC `.hexpthk` fast-forward
    /// sequence, also snapshot `[-8, +16)` around its target.
    pub fn capture(addr: u64) -> Self {
        let mut w = Self {
            addr,
            bytes: [0; X64_HEAP_WIN],
            valid: false,
            ffwd_addr: 0,
            ffwd_bytes: [0; X64_HEAP_WIN],
            ffwd_valid: false,
        };
        if let Some(b) = read_x64_heap_window(addr) {
            w.bytes = b;
            w.valid = true;
            if let Some(target) = ffwd_target(addr, &b[X64_HEAP_PRE as usize..]) {
                w.ffwd_addr = target;
                if let Some(fb) = read_x64_heap_window(target) {
                    w.ffwd_bytes = fb;
                    w.ffwd_valid = true;
                }
            }
        }
        w
    }

    /// True iff live guest memory still holds the exact snapshotted bytes for both the entry
    /// point and (when present) its `.hexpthk` fast-forward target.
    pub fn matches(&self) -> bool {
        if !self.valid {
            return false;
        }
        if read_x64_heap_window(self.addr) != Some(self.bytes) {
            return false;
        }
        if self.ffwd_addr != 0
            && (!self.ffwd_valid || read_x64_heap_window(self.ffwd_addr) != Some(self.ffwd_bytes))
        {
            return false;
        }
        true
    }
}

/// Snapshot of a learned import thunk (`ff 25 <disp32>`, e.g. kernel32!HeapFree): its `[-8, +16)`
/// bytes and its resolved IAT slot, written once before `*_THUNK_ORIG` is published.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ThunkWatch {
    pub(crate) addr: u64,
    pub(crate) slot: u64,
    pub(crate) bytes: [u8; X64_HEAP_WIN],
}

impl ThunkWatch {
    pub(crate) fn matches(&self, expected_ec: u64) -> bool {
        if read_x64_heap_window(self.addr) != Some(self.bytes) {
            return false;
        }
        super::xcopy::read::<8>(self.slot).map(u64::from_le_bytes) == Some(expected_ec)
    }
}

/// What the x64 heap binding needs (docs/designs/x64-heap-binding.md), registered once by the
/// x64 host: ntdll's ARM64EC RtlAllocateHeap and RtlFreeHeap as x64 code's import slots hold them,
/// and the address of vmmate-heap's descriptor (ntdll's `vmmate_heap_x64_abi` data export, 0
/// when the engine has none). The descriptor is read when a site is translated
/// ([`X64Heap::leaves`]): ntdll fills it while the process initializes. Only addresses cross:
/// nothing here links vmmate-heap.
#[derive(Clone, Copy, Debug)]
pub struct X64Heap {
    pub alloc_ec: u64,
    pub free_ec: u64,
    pub abi: u64,
    pub alloc_watch: EntryWatch,
    pub free_watch: EntryWatch,
}

/// The descriptor version the binding is written for (vmmate-heap's `tcache::x64::ABI_VERSION`:
/// the leaves' register contract and the descriptor's layout).
pub const X64_HEAP_ABI: u32 = 1;

/// vmmate-heap's descriptor (its glue's `struct vmh_x64_abi`).
#[repr(C)]
struct X64HeapAbi {
    version: u32,
    enabled: std::sync::atomic::AtomicU32,
    teb_slot: u64,
    alloc_leaf: u64,
    free_leaf: u64,
}

impl X64Heap {
    /// Capture the entry-point snapshots for `alloc_ec` and `free_ec` (plus their `.hexpthk`
    /// fast-forward targets if present) at process-init time, before any guest code runs.
    pub fn new(alloc_ec: u64, free_ec: u64, abi: u64) -> Self {
        Self {
            alloc_ec,
            free_ec,
            abi,
            alloc_watch: EntryWatch::capture(alloc_ec),
            free_watch: EntryWatch::capture(free_ec),
        }
    }

    /// The thread-cache slot's TEB offset and the alloc and free leaves, once the descriptor is
    /// enabled and of [`X64_HEAP_ABI`]; None otherwise (nothing is bound then).
    pub fn leaves(&self) -> Option<(u64, u64, u64)> {
        if self.abi == 0 || self.alloc_ec == 0 || self.free_ec == 0 {
            return None;
        }
        // SAFETY: the host registers ntdll's export, which lives as long as the process; the
        // enabled word is stored last with release, so its acquire load orders the fields.
        let d = unsafe { &*(self.abi as *const X64HeapAbi) };
        if d.enabled.load(std::sync::atomic::Ordering::Acquire) == 0 || d.version != X64_HEAP_ABI {
            return None;
        }
        (d.teb_slot != 0 && d.teb_slot.is_multiple_of(8) && d.alloc_leaf != 0 && d.free_leaf != 0)
            .then_some((d.teb_slot, d.alloc_leaf, d.free_leaf))
    }

    pub(crate) fn watch(&self, alloc: bool) -> &EntryWatch {
        if alloc {
            &self.alloc_watch
        } else {
            &self.free_watch
        }
    }
}

/// Registered by the x64 host before the first translation ([`X64Heap`]).
pub static X64_HEAP: std::sync::OnceLock<X64Heap> = std::sync::OnceLock::new();
/// Snapshots of the first learned alloc/free import thunks (`ff 25 <disp32>`).
pub(crate) static X64_HEAP_ALLOC_THUNK_WATCH: std::sync::OnceLock<ThunkWatch> =
    std::sync::OnceLock::new();
pub(crate) static X64_HEAP_FREE_THUNK_WATCH: std::sync::OnceLock<ThunkWatch> =
    std::sync::OnceLock::new();
/// Watched x64-heap entry addresses (`[-X64_HEAP_PRE, +X64_HEAP_POST)`):
/// `[0]` alloc_ec, `[1]` alloc_ffwd, `[2]` free_ec, `[3]` free_ffwd, `[4]` alloc_thunk,
/// `[5]` free_thunk. Published with Release before arming the corresponding live guard slot.
static X64_HEAP_WATCH_ADDR: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
/// Fast gate for [`x64_heap_disarm_range`]: true once any entry in `X64_HEAP_WATCH_ADDR` is set.
static X64_HEAP_WATCHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) const WATCH_ALLOC_EC: usize = 0;
pub(crate) const WATCH_ALLOC_FFWD: usize = 1;
pub(crate) const WATCH_FREE_EC: usize = 2;
pub(crate) const WATCH_FREE_FFWD: usize = 3;
pub(crate) const WATCH_ALLOC_THUNK: usize = 4;
pub(crate) const WATCH_FREE_THUNK: usize = 5;

/// Publish a watched entry address before SMC-protecting and arming its live guard slot.
pub(crate) fn x64_heap_note_watch(slot: usize, addr: u64) {
    if addr != 0 {
        X64_HEAP_WATCH_ADDR[slot].store(addr, Ordering::Release);
        X64_HEAP_WATCHED.store(true, Ordering::SeqCst);
    }
}

/// Top and floor of the generation-tagged poison range stored in disarmed or unarmed live
/// x64-heap guard slots (`X64_HEAP_ALLOC_EC`, `X64_HEAP_FREE_EC`, `X64_HEAP_ALLOC_THUNK`,
/// `X64_HEAP_FREE_THUNK`). Every value in `[X64_HEAP_POISON_FLOOR, X64_HEAP_POISON_BASE]`
/// (`[0xffff_ffff_0000_0000, u64::MAX]`, `2^32` distinct tags) is never a valid guest call target
/// nor `0` (so a call through a zeroed IAT slot still fails `guard ^ X16 == 0` and faults at 0).
/// Every disarm mints a fresh tag, preventing ABA against an armer's CAS publish.
pub(crate) const X64_HEAP_POISON_BASE: u64 = u64::MAX;
pub(crate) const X64_HEAP_POISON_FLOOR: u64 = u64::MAX - (u32::MAX as u64);

/// Generation counter for [`x64_heap_next_poison`] (`0..4` reserved for static table init).
static X64_HEAP_POISON_GEN: AtomicU64 = AtomicU64::new(4);

/// True if `v` is a generation-tagged disarm poison word.
#[inline]
pub(crate) const fn x64_heap_is_poison(v: u64) -> bool {
    v >= X64_HEAP_POISON_FLOOR
}

/// Mint a fresh, distinct poison word in `[X64_HEAP_POISON_FLOOR, X64_HEAP_POISON_BASE]`.
/// Lock-free and async-signal-safe (`fetch_add`).
#[inline]
pub(crate) fn x64_heap_next_poison() -> u64 {
    let g = X64_HEAP_POISON_GEN.fetch_add(1, Ordering::Relaxed) & (u32::MAX as u64);
    X64_HEAP_POISON_BASE - g
}

/// Permanently-zero readable word used as the initial `X64_HEAP_*_THUNK_SLOT` pointer before a
/// thunk's real IAT slot is learned. Bound thunk sites load `tslot` without an address dependency
/// on the live thunk guard, so a racing TC-loaded block can read the pre-arm `tslot`; pointing it
/// here makes `ldr T1, [T1]` safely yield `0` (never matching any valid export or any poison word
/// in `[X64_HEAP_POISON_FLOOR, X64_HEAP_POISON_BASE]`) instead of dereferencing null, with zero
/// extra hot-path instructions.
pub(crate) static X64_HEAP_ZERO_SLOT: AtomicU64 = AtomicU64::new(0);

/// Initialize `X64_HEAP_*_THUNK_SLOT` to `&X64_HEAP_ZERO_SLOT` if still 0, before publishing
/// `HostSlot::X64_HEAP`. Uses CAS so an already-learned real IAT slot is never overwritten.
pub(crate) fn x64_heap_init_zero_slots() {
    let zero_ptr = &X64_HEAP_ZERO_SLOT as *const AtomicU64 as u64;
    for slot in [X64_HEAP_ALLOC_THUNK_SLOT, X64_HEAP_FREE_THUNK_SLOT] {
        let _ = X64_HEAP_TABLE[slot as usize / 8].compare_exchange(
            0,
            zero_ptr,
            Ordering::Release,
            Ordering::Acquire,
        );
    }
}

/// Disarm any live x64-heap guard slot whose watched `[-8, +16)` window overlaps `[addr, end)`.
/// Always swaps in a fresh poison word from [`x64_heap_next_poison`] — even when the slot is
/// already poisoned — so any concurrent armer whose `v0` load preceded this disarm fails its CAS
/// publish. Returns true if any previously armed live guard slot was disarmed.
/// Lock-free and async-signal-safe: called from both `Jit::invalidate_blocks` and
/// `smc::release_written` (covering foreign-thread write faults before write access returns).
pub(crate) fn x64_heap_disarm_range(addr: u64, end: u64) -> bool {
    if end <= addr {
        return false;
    }
    // Dekker fence pairing with `Jit::x64_heap_arm_export`/`x64_heap_arm_thunk`:
    // ensures `smc::release_written`'s SeqCst `STATE` store (clearing PROTECTED/READ_ONLY) is
    // globally visible before we read `X64_HEAP_WATCHED`/`X64_HEAP_WATCH_ADDR` and disarm the
    // live guard slots (on ARM64, Acquire loads alone can pass an earlier Release/SeqCst store).
    // Async-signal-safe (`dmb ish`).
    std::sync::atomic::fence(Ordering::SeqCst);
    if !X64_HEAP_WATCHED.load(Ordering::Acquire) {
        return false;
    }
    let overlaps = |idx: usize| -> bool {
        let a = X64_HEAP_WATCH_ADDR[idx].load(Ordering::Acquire);
        if a == 0 {
            return false;
        }
        let lo = a.saturating_sub(X64_HEAP_PRE);
        let hi = a.saturating_add(X64_HEAP_POST);
        lo < end && hi > addr
    };
    let mut disarmed = false;
    let mut disarm = |slot: u32| {
        let w = &X64_HEAP_TABLE[slot as usize / 8];
        let prev = w.swap(x64_heap_next_poison(), Ordering::AcqRel);
        if !x64_heap_is_poison(prev) {
            disarmed = true;
        }
    };
    if overlaps(WATCH_ALLOC_EC) || overlaps(WATCH_ALLOC_FFWD) {
        disarm(X64_HEAP_ALLOC_EC);
        disarm(X64_HEAP_ALLOC_THUNK);
    } else if overlaps(WATCH_ALLOC_THUNK) {
        disarm(X64_HEAP_ALLOC_THUNK);
    }
    if overlaps(WATCH_FREE_EC) || overlaps(WATCH_FREE_FFWD) {
        disarm(X64_HEAP_FREE_EC);
        disarm(X64_HEAP_FREE_THUNK);
    } else if overlaps(WATCH_FREE_THUNK) {
        disarm(X64_HEAP_FREE_THUNK);
    }
    if disarmed {
        X64_HEAP_DISARMS.fetch_add(1, Ordering::Relaxed);
    }
    disarmed
}

/// What bound sites load (through `HostSlot::X64_HEAP`): the live alloc and free export guards
/// (initialized to and disarmed to fresh poison words in `[X64_HEAP_POISON_FLOOR, u64::MAX]`),
/// the alloc and free leaves, the thread-cache slot's TEB offset ([`X64_HEAP_ALLOC_EC`]...),
/// the live learned import-thunk guards (poisoned when unarmed/disarmed) and their IAT slots
/// (initialized to `&X64_HEAP_ZERO_SLOT` before publishing `HostSlot::X64_HEAP`,
/// [`X64_HEAP_ALLOC_THUNK`]...), and the immutable original export/thunk addresses used on a leaf
/// miss so a thread racing a disarm never reloads poison/0 into X16 ([`X64_HEAP_ALLOC_EC_ORIG`]...).
pub(crate) static X64_HEAP_TABLE: [AtomicU64; 13] = [
    AtomicU64::new(X64_HEAP_POISON_BASE), // [0]  X64_HEAP_ALLOC_EC
    AtomicU64::new(X64_HEAP_POISON_BASE - 1), // [1]  X64_HEAP_FREE_EC
    AtomicU64::new(0),                    // [2]  X64_HEAP_ALLOC_LEAF
    AtomicU64::new(0),                    // [3]  X64_HEAP_FREE_LEAF
    AtomicU64::new(0),                    // [4]  X64_HEAP_TEB
    AtomicU64::new(X64_HEAP_POISON_BASE - 2), // [5]  X64_HEAP_ALLOC_THUNK
    AtomicU64::new(0),                    // [6]  X64_HEAP_ALLOC_THUNK_SLOT
    AtomicU64::new(X64_HEAP_POISON_BASE - 3), // [7]  X64_HEAP_FREE_THUNK
    AtomicU64::new(0),                    // [8]  X64_HEAP_FREE_THUNK_SLOT
    AtomicU64::new(0),                    // [9]  X64_HEAP_ALLOC_EC_ORIG
    AtomicU64::new(0),                    // [10] X64_HEAP_FREE_EC_ORIG
    AtomicU64::new(0),                    // [11] X64_HEAP_ALLOC_THUNK_ORIG
    AtomicU64::new(0),                    // [12] X64_HEAP_FREE_THUNK_ORIG
];

#[cfg(feature = "test-hooks")]
static X64_HEAP_PRE_PUBLISH_HOOK: std::sync::atomic::AtomicPtr<()> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// Test hook (`feature = "test-hooks"`): optional callback invoked in `x64_heap_arm_export` and
/// `x64_heap_arm_thunk` strictly between the pre-publish check and the CAS publish, passed the
/// entry address being armed (`u64`). Pass `None` to clear.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn set_x64_heap_pre_publish_hook(f: Option<fn(u64)>) {
    let p = f.map_or(std::ptr::null_mut(), |fp| fp as *mut ());
    X64_HEAP_PRE_PUBLISH_HOOK.store(p, Ordering::SeqCst);
}

#[cfg(feature = "test-hooks")]
#[inline]
pub(crate) fn run_x64_heap_pre_publish_hook(addr: u64) {
    let p = X64_HEAP_PRE_PUBLISH_HOOK.load(Ordering::SeqCst);
    if !p.is_null() {
        // SAFETY: `p` was stored from a `fn(u64)` by `set_x64_heap_pre_publish_hook`.
        let f: fn(u64) = unsafe { std::mem::transmute(p) };
        f(addr);
    }
}

/// Test helper (`feature = "test-hooks"`): counts CAS publish rejections in
/// `x64_heap_arm_export` / `x64_heap_arm_thunk` (proving a racing disarm prevented publication).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub static X64_HEAP_CAS_FAILS: AtomicU64 = AtomicU64::new(0);

/// Test helper (`feature = "test-hooks"`): read a live guard word from `X64_HEAP_TABLE`.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn x64_heap_guard_for_tests(alloc: bool, thunk: bool) -> u64 {
    let slot = match (alloc, thunk) {
        (true, false) => X64_HEAP_ALLOC_EC,
        (false, false) => X64_HEAP_FREE_EC,
        (true, true) => X64_HEAP_ALLOC_THUNK,
        (false, true) => X64_HEAP_FREE_THUNK,
    };
    X64_HEAP_TABLE[slot as usize / 8].load(Ordering::Acquire)
}

/// Test helper (`feature = "test-hooks"`): invoke `x64_heap_disarm_range` directly to simulate
/// `smc::release_written`'s disarm step in deterministic interleaving tests.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn x64_heap_disarm_range_for_tests(addr: u64, end: u64) -> bool {
    x64_heap_disarm_range(addr, end)
}

/// Test helper (`feature = "test-hooks"`): true if `v` is in the generation-tagged poison range.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub const fn x64_heap_is_poison_for_tests(v: u64) -> bool {
    x64_heap_is_poison(v)
}
pub(crate) const X64_HEAP_ALLOC_EC: u32 = 0;
pub(crate) const X64_HEAP_FREE_EC: u32 = 8;
pub(crate) const X64_HEAP_ALLOC_LEAF: u32 = 16;
pub(crate) const X64_HEAP_FREE_LEAF: u32 = 24;
pub(crate) const X64_HEAP_TEB: u32 = 32;
pub(crate) const X64_HEAP_ALLOC_THUNK: u32 = 40;
pub(crate) const X64_HEAP_ALLOC_THUNK_SLOT: u32 = 48;
pub(crate) const X64_HEAP_FREE_THUNK: u32 = 56;
pub(crate) const X64_HEAP_FREE_THUNK_SLOT: u32 = 64;
pub(crate) const X64_HEAP_ALLOC_EC_ORIG: u32 = 72;
pub(crate) const X64_HEAP_FREE_EC_ORIG: u32 = 80;
pub(crate) const X64_HEAP_ALLOC_THUNK_ORIG: u32 = 88;
pub(crate) const X64_HEAP_FREE_THUNK_ORIG: u32 = 96;
/// Bound HeapAlloc/HeapFree calls served by vmmate-heap's leaves, and those that took the
/// ordinary call (counted under `Config::count_ind`).
pub static X64_HEAP_HITS: AtomicU64 = AtomicU64::new(0);
pub static X64_HEAP_MISSES: AtomicU64 = AtomicU64::new(0);
/// Call sites translated bound to the leaves (always counted: whether import slots hold the
/// exports the host registered, plan risk R1).
pub static X64_HEAP_SITES: AtomicU64 = AtomicU64::new(0);
/// Times a watched x64-heap guard slot was disarmed due to a write/invalidation overlapping its
/// entry window (N1 inline-hook safety).
pub static X64_HEAP_DISARMS: AtomicU64 = AtomicU64::new(0);

/// Bytes of the entry window before the address (hot-patch padding).
pub const WINDOW_PRE: u64 = 5;

impl NativeBind {
    /// Deterministic non-zero binding identity (provider/dll, export, kind, post, builtin) for
    /// [`super::tc::digest`] under `VMMATE_X86_TC_STABLEKEY=1`.
    pub fn stable_id_of(provider: &str, name: &str, kind: u32, post: u32, builtin: bool) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut feed = |bytes: &[u8]| {
            for &b in bytes {
                h ^= b as u64;
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
            h ^= 0xff;
            h = h.wrapping_mul(0x0100_0000_01b3);
        };
        feed(b"vmm-nb-id-v1");
        feed(provider.as_bytes());
        feed(name.as_bytes());
        feed(&kind.to_le_bytes());
        feed(&post.to_le_bytes());
        feed(&[builtin as u8]);
        // (never 0, so a present T1 function never collides with `nb.f == None`)
        h | 1
    }

    /// Guest memory still holds the bytes the binding was made for.
    pub fn window_matches(&self, addr: u64) -> bool {
        if addr < WINDOW_PRE || addr >> 32 != 0 {
            return false;
        }
        let lo = addr - WINDOW_PRE;
        if super::code_avail(lo) < 15 || super::code_avail(lo + 15) < 1 {
            return false;
        }
        // probed readable above; a copy that faults anyway (unmapped meanwhile) is a mismatch
        let Some(b) = super::xcopy::read::<16>(lo) else {
            return false;
        };
        u128::from_le_bytes(b) & self.keep == self.head
    }
}

impl NativeBind {
    /// For an import thunk: the guest address of its import slot (read from the thunk's
    /// operand); None: not a thunk, or unreadable.
    pub fn thunk_slot(&self) -> Option<u64> {
        if self.thunk == 0 || super::code_avail(self.thunk) < 4 {
            return None;
        }
        // SAFETY: 4 readable bytes (probed above): the thunk's operand.
        let slot = unsafe { std::ptr::read_unaligned(self.thunk as *const u32) } as u64;
        (super::code_avail(slot) >= 4).then_some(slot)
    }

    /// For an import thunk: its slot holds the export it was bound to ([`Self::thunk_expect`]).
    pub fn thunk_slot_ok(&self) -> bool {
        self.thunk_expect != 0
            && self.thunk_slot().is_some_and(|slot| {
                // SAFETY: 4 readable bytes (probed by thunk_slot).
                let v = unsafe { std::ptr::read_unaligned(slot as *const u32) } as u64;
                v == self.thunk_expect
            })
    }
}

/// T1 calls made / declined through generated code (all bindings; statistics).
pub static T1_CALLS: AtomicU64 = AtomicU64::new(0);
/// Host faults in native code turned into declines (H3).
pub static LANDINGS: AtomicU64 = AtomicU64::new(0);

/// Bound guest addresses a stepping thread leaves for the run loop at (`Exit::Boundary`) instead
/// of stepping their x86 code: exports whose native implementation owns state the x86 code cannot
/// serve (ndll's provider-owned exports). Generated code never calls native code under the trap
/// flag (a single-step block), so the run loop serves them, then raises the trap after the
/// return as after a system call. Open addressing, insert-only, lossless; empty: one load.
static STEP_EXITS: [AtomicU64; STEP_EXIT_SLOTS] = [const { AtomicU64::new(0) }; STEP_EXIT_SLOTS];
static STEP_EXIT_COUNT: AtomicU64 = AtomicU64::new(0);
const STEP_EXIT_SLOTS: usize = 4096;

fn step_slot(a: u64) -> usize {
    (a.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 52) as usize % STEP_EXIT_SLOTS
}

/// Register a step exit (`a` non-zero); false when the set is full (three quarters used).
pub fn add_step_exit(a: u64) -> bool {
    if a == 0 {
        return false;
    }
    if STEP_EXIT_COUNT.fetch_add(1, Ordering::Relaxed) >= (STEP_EXIT_SLOTS * 3 / 4) as u64 {
        STEP_EXIT_COUNT.fetch_sub(1, Ordering::Relaxed);
        return false;
    }
    let mut i = step_slot(a);
    loop {
        match STEP_EXITS[i].compare_exchange(0, a, Ordering::Release, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(v) if v == a => {
                STEP_EXIT_COUNT.fetch_sub(1, Ordering::Relaxed);
                return true;
            }
            Err(_) => i = (i + 1) % STEP_EXIT_SLOTS,
        }
    }
}

/// Is `a` a step exit?
#[inline]
pub fn is_step_exit(a: u64) -> bool {
    if STEP_EXIT_COUNT.load(Ordering::Relaxed) == 0 || a == 0 {
        return false;
    }
    let mut i = step_slot(a);
    loop {
        match STEP_EXITS[i].load(Ordering::Acquire) {
            0 => return false,
            v if v == a => return true,
            _ => i = (i + 1) % STEP_EXIT_SLOTS,
        }
    }
}

/// Lossy lock-free set of exit addresses, read by every run loop iteration before it takes the
/// translation lock (H4); a miss only means the locked path decides.
pub struct ExitSet([AtomicU64; EXIT_SLOTS]);

const EXIT_SLOTS: usize = 4096;

impl ExitSet {
    pub const fn new() -> Self {
        ExitSet([const { AtomicU64::new(0) }; EXIT_SLOTS])
    }
    fn slot(a: u64) -> usize {
        (a.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 52) as usize % EXIT_SLOTS
    }
    #[inline]
    pub fn contains(&self, a: u64) -> bool {
        self.0[Self::slot(a)].load(Ordering::Acquire) == a.wrapping_add(1)
    }
    pub fn insert(&self, a: u64) {
        self.0[Self::slot(a)].store(a.wrapping_add(1), Ordering::Release);
    }
    pub fn clear(&self) {
        for s in self.0.iter() {
            s.store(0, Ordering::Release);
        }
    }
}

impl Default for ExitSet {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod x64_heap_tests {
    use super::*;

    #[test]
    fn x64_heap_guard_poison_zero_slot_and_dep_window() {
        // Dep window must cover [-8, +16) for both x64-heap entries and older [-5, +11) windows.
        const {
            assert!(DEP_PRE == 8);
            assert!(DEP_POST == 16);
            assert!(DEP_PRE >= WINDOW_PRE);
        }

        // Live guard slots start with distinct generation-tagged poisons (>= X64_HEAP_POISON_FLOOR), never 0.
        const {
            assert!(X64_HEAP_POISON_BASE == u64::MAX);
            assert!(X64_HEAP_POISON_FLOOR == u64::MAX - (u32::MAX as u64));
            assert!(X64_HEAP_POISON_FLOOR > 0);
        }
        let mut init_vals = Vec::new();
        for slot in [
            X64_HEAP_ALLOC_EC,
            X64_HEAP_FREE_EC,
            X64_HEAP_ALLOC_THUNK,
            X64_HEAP_FREE_THUNK,
        ] {
            let v = X64_HEAP_TABLE[slot as usize / 8].load(Ordering::Acquire);
            assert!(x64_heap_is_poison(v), "slot {slot} must start poisoned");
            assert!(
                !init_vals.contains(&v),
                "initial poison values must be distinct"
            );
            init_vals.push(v);
        }

        // Thunk slot defaults initialize to &X64_HEAP_ZERO_SLOT (non-null, readable 0) without
        // clobbering an already-set slot.
        let zero_ptr = &X64_HEAP_ZERO_SLOT as *const AtomicU64 as u64;
        assert_ne!(zero_ptr, 0);
        x64_heap_init_zero_slots();
        for slot in [X64_HEAP_ALLOC_THUNK_SLOT, X64_HEAP_FREE_THUNK_SLOT] {
            let p = X64_HEAP_TABLE[slot as usize / 8].load(Ordering::Acquire);
            assert_eq!(p, zero_ptr);
            // SAFETY: points to static `X64_HEAP_ZERO_SLOT`.
            assert_eq!(unsafe { *(p as *const u64) }, 0);
        }

        // Disarming an overlapping range swaps both EC and thunk live guards to fresh, distinct
        // poison words (>= X64_HEAP_POISON_FLOOR). A second disarm on an already-poisoned slot
        // returns false (nothing armed) while still minting a fresh tag to prevent ABA.
        let fake_ec = 0x7000_1000u64;
        let fake_thunk = 0x7000_2000u64;
        x64_heap_note_watch(WATCH_ALLOC_EC, fake_ec);
        X64_HEAP_TABLE[X64_HEAP_ALLOC_EC as usize / 8].store(fake_ec, Ordering::Release);
        X64_HEAP_TABLE[X64_HEAP_ALLOC_THUNK as usize / 8].store(fake_thunk, Ordering::Release);

        assert!(!x64_heap_disarm_range(
            fake_ec - 0x100,
            fake_ec - X64_HEAP_PRE
        ));
        assert!(x64_heap_disarm_range(
            fake_ec - X64_HEAP_PRE,
            fake_ec - X64_HEAP_PRE + 1
        ));
        let p_ec1 = X64_HEAP_TABLE[X64_HEAP_ALLOC_EC as usize / 8].load(Ordering::Acquire);
        let p_th1 = X64_HEAP_TABLE[X64_HEAP_ALLOC_THUNK as usize / 8].load(Ordering::Acquire);
        assert!(x64_heap_is_poison(p_ec1));
        assert!(x64_heap_is_poison(p_th1));
        assert_ne!(p_ec1, p_th1);

        // Already poisoned: returns false, but still advances the poison generation (no ABA).
        assert!(!x64_heap_disarm_range(fake_ec, fake_ec + 1));
        let p_ec2 = X64_HEAP_TABLE[X64_HEAP_ALLOC_EC as usize / 8].load(Ordering::Acquire);
        let p_th2 = X64_HEAP_TABLE[X64_HEAP_ALLOC_THUNK as usize / 8].load(Ordering::Acquire);
        assert!(x64_heap_is_poison(p_ec2));
        assert!(x64_heap_is_poison(p_th2));
        assert_ne!(p_ec2, p_ec1);
        assert_ne!(p_th2, p_th1);
    }
}
