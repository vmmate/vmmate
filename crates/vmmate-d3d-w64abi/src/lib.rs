//! The WOW64-D3D-NATIVE contract (W0; design docs/designs/d3d-wow64-native.md, A' rev 2 with
//! verify notes V1-V4). One crate, no dependencies, no_std, so the three sides that
//! must agree byte for byte share it as is:
//! - the i686 faces in vmmate-d3d (W2): face and slab layout, exports, vtables, the wait and AV stubs;
//! - the native front core and provider, vmmate-d3d-ndll (W3a, W3b): method dispatch, argument
//!   decoding, tokens, the probe;
//! - xtajit's NDLL ABI v2 (W1): the call record, the provider slot and the binding rule.
//!
//! The method rows ([methods]) are generated from windows-rs 0.62.2's vtable signatures by
//! scripts/gen-d3d-w64abi.py (methods.json is the same table for scripts and W1's probe exe).
#![cfg_attr(not(test), no_std)]

#[rustfmt::skip]
pub mod methods;

/// The switch: native mode is on by default; VMMATE_D3D_WOW64_NATIVE=0 is
/// the kill switch that keeps today's i686 front.
pub const SWITCH: &str = "VMMATE_D3D_WOW64_NATIVE";

/// [SWITCH]'s value: anything but "0" (unset included) asks for native mode.
pub fn switch_on(v: Option<&str>) -> bool {
    v != Some("0")
}

/// NDLL provider ABI the D3D provider reports from vmm_ndll_abi() (xtajit loads it into slot 1 only).
/// 3: [NdllCallV2::thread] appended.
pub const NDLL_ABI: u32 = 3;
/// xtajit's provider slots: 0 is vmmate_ndll_wine.so (LGPL, ABI 1), 1 is the D3D provider.
pub const PROVIDER_SLOT: u8 = 1;
/// The D3D provider's file name, beside libvmmate_xtajit in the engine's lib/wine/aarch64-unix
/// (or [PROVIDER_ENV]). xtajit loads slot 1 only with [SWITCH]=1 and NDLL on (census off).
pub const PROVIDER_FILE: &str = "libvmmate_d3d_ndll.dylib";
pub const PROVIDER_ENV: &str = "VMMATE_X86_NDLL_D3D_LIB";
/// The i686 module whose exports slot 1 binds (matched in lower case, as in ABI 1).
pub const MODULE: &str = "vmmate_d3d.dll";
/// The provider's C exports: vmm_ndll_abi() -> u32 (== [NDLL_ABI]), vmm_ndll_exports(n: *mut u32)
/// (ABI 1's 40-byte rows), vmm_ndll_call(id: u32, call: *mut [NdllCallV2]) -> u32 ([ret_code]), and
/// vmm_ndll_host(host: *const [NdllHost]) -> u32, called once at load before any call (0 accepts;
/// anything else leaves the slot unused).
pub const PROVIDER_SYMBOLS: [&str; 4] = [
    "vmm_ndll_abi",
    "vmm_ndll_exports",
    "vmm_ndll_call",
    "vmm_ndll_host",
];

/// vmm_ndll_call's result.
pub mod ret_code {
    /// Return eax, pop [super::NdllCallV2::pop] bytes.
    pub const RETURN: u32 = 0;
    /// Jump to [super::NdllCallV2::target] with the guest stack untouched (slot 1 never rewrites
    /// an argument: [super::Probe::tls] carries what the stub needs).
    pub const TAIL: u32 = 2;
    /// Anything else declines: the export's x86 body runs. Only before any state change.
    /// Rev 2.6 (880 rows 186, 188): the provider declines for exactly one reason, a thread whose
    /// TlsExpansionSlots is missing ([super::Probe::tls]). Every other case tails: a copy_in or copy_out
    /// fault, first or repeated, tails to AV_STUB (which raises on the repeat); no free WaitSlot tails
    /// to WAIT_STUB with [super::Token::STALE], which the stub treats as stale (SwitchToThread, then
    /// retry). So the x86 body (W2's unbound()) does, in order: if TlsGetValue shows either TLS index
    /// unset on this thread, TlsSetValue(index, 0) both and re-issue through PRIVATE_CALL; otherwise
    /// (not bound: NDLL off, census, entry bytes changed) answer DXGI_ERROR_DEVICE_REMOVED.
    pub const DECLINE: u32 = 1;
}

/// What xtajit hands the provider at load (40 bytes). copy_in and copy_out are the provider's only
/// access to guest memory, stack arguments included (read them with copy_in from esp + 4): fault-safe
/// PC-range routines that return 0, or -1 when the range is unreadable or unwritable or not below
/// 4 GiB, so a fault comes back as an Err with nothing unwound (H1). copy_in is recovered before
/// Wine sees the fault (a guard page stays armed for the guest); copy_out only once Wine left it
/// unresolved, so write watches and stack growth resolve first and only a real access violation
/// returns -1 (M1, V2). bound(addr) is 1 when addr is a live slot-1 binding served natively.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct NdllHost {
    pub size: u32,
    pub abi: u32,
    pub copy_in: unsafe extern "C" fn(dst: *mut u8, src: u64, n: usize) -> i32,
    pub copy_out: unsafe extern "C" fn(dst: u64, src: *const u8, n: usize) -> i32,
    pub bound: unsafe extern "C" fn(addr: u64) -> i32,
    /// Non-zero once a slot-1 call never returned (a host fault outside copy_in/copy_out landed on
    /// T1's pad; the provider's locks may still be held). The provider reads it before taking any
    /// lock and then answers DXGI_ERROR_DEVICE_REMOVED (void methods: nothing) with the method's pop.
    pub landed: unsafe extern "C" fn() -> u64,
}
/// The contract version the i686 faces and the provider both report; the probe refuses a mismatch.
/// Rev 2.9: 3, because [Probe] grew (the executor and display binding). Rev 2.10 (G24): 4,
/// because the wait stub must answer [host_query::DUP_EVENT] (a stub that does not would re-issue the
/// call for ever) and the wake stub acts on [slot_kind::EVENT] and [slot_kind::CLOSE].
/// Rev 2.11 (D9N, docs/designs/d3d9-wow64-native.md): 5, for the Direct3D 9 rows, [probe_kind::D3D9_DEVICE],
/// [host_query::ALLOC], [slot_kind::TEARDOWN] and the [d9] block.
/// Rev 2.12 (D9N §6f step 0, rev 2 H5): 6, for the class of every Direct3D 9 row ([Class],
/// [methods::CLASS9]): the i686 faces generate a Shim row's export as its shim and an I686Only row's
/// as an i686 answer, and the provider answers a Shim or I686Only row that arrives as a crossing with
/// D3DERR_INVALIDCALL.
/// Rev 2.13 (DXGI fullscreen and D3D11 i686 shims on i386): 7, for the DXGI/D3D11 [Class::Shim]
/// rows (`IDXGISwapChain::SetFullscreenState`, `IDXGISwapChain::ResizeTarget`,
/// `IDXGIFactory::CreateSwapChain`, `ID3D11Device::CreateClassLinkage`), the swap-chain Release
/// export ([SWAPCHAIN_RELEASE]) and the [DXGI_DISPLAY] private step.
pub const CONTRACT: u32 = 7;

/// One argument's i686 stack layout (stdcall, 4-byte slots).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arg {
    /// u32, i32, BOOL, an enum, a handle: one slot.
    U32,
    /// f32 by value: one slot.
    F32,
    /// A 32-bit guest pointer (interface, array, struct, string, out): one slot.
    Ptr,
    /// u64 or i64 by value: two slots, low word first.
    U64,
    /// An 8-byte struct by value (LUID): two slots.
    Val8,
}

impl Arg {
    pub const fn bytes(self) -> u32 {
        match self {
            Arg::U32 | Arg::F32 | Arg::Ptr => 4,
            Arg::U64 | Arg::Val8 => 8,
        }
    }
}

/// How a method's result comes back to i686 code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ret {
    Void,
    /// HRESULT in eax.
    Hresult,
    /// u32 (counts, flags, BOOL) in eax.
    U32,
    /// f32 in x87 st0: never bound by name (see [Method::binds_t1]).
    F32,
    /// u64 in edx:eax: never bound by name.
    U64,
}

/// One COM method: its id (index in [methods::METHODS]), name, arguments after \`this\`, and the
/// bytes the callee pops (4 for \`this\` plus every argument).
#[derive(Debug)]
pub struct Method {
    pub id: u16,
    pub iface: &'static str,
    pub name: &'static str,
    pub args: &'static [Arg],
    pub pop: u16,
    pub ret: Ret,
}

/// How a row is served (D9N rev 2 H5, docs/designs/d3d9-wow64-native.md §6f step 0; rev 2.13
/// extends [Class::Shim] to the DXGI fullscreen rows). Other D3D11 and DXGI rows have none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// A native handler behind a plain crossing.
    Native,
    /// i686-led: the i686 export runs the Win32 work (window, pacer, cursor, gamma, GDI) around
    /// private native steps (§4 item 5); never a plain crossing.
    Shim,
    /// Answered on the i686 side with no crossing (TestCooperativeLevel, CheckDeviceState,
    /// GetDirect3D).
    I686Only,
    /// A state setter: native today, and the row S4's write-combined ring may append.
    Setter,
}

impl Method {
    /// The row's [Class]: every Direct3D 9 row (from [methods::CLASS9]) and the DXGI/D3D11 i686
    /// shims (`IDXGISwapChain::SetFullscreenState`, `IDXGISwapChain::ResizeTarget`,
    /// `IDXGIFactory::CreateSwapChain`, `ID3D11Device::CreateClassLinkage`); None for every other
    /// D3D11 or DXGI row.
    pub fn class(&self) -> Option<Class> {
        if matches!(
            (self.iface, self.name),
            ("IDXGISwapChain", "SetFullscreenState" | "ResizeTarget")
                | ("IDXGIFactory", "CreateSwapChain")
                | ("ID3D11Device", "CreateClassLinkage")
        ) {
            return Some(Class::Shim);
        }
        usize::from(self.id)
            .checked_sub(usize::from(methods::FIRST9))
            .and_then(|i| methods::CLASS9.get(i).copied())
    }

    /// Whether the method's export is bound T1 by name. T1 returns eax and a pop only, so a method
    /// returning f32 or u64 is not: its export's x86 body calls [PRIVATE_CALL] with a result buffer
    /// and loads st0 or edx:eax itself (2 methods: GetResourceMinLOD, ID3D11Fence::GetCompletedValue).
    /// Rev 2.5 (880 row 186): their x86 bodies always go through [PRIVATE_CALL], so any TAIL of such a
    /// method carries tail::VIA_PRIVATE (the provider asserts it) and the stub returns through
    /// PRIVATE_CALL's frame, whose x86 body then loads st0 or edx:eax from the result buffer.
    pub const fn binds_t1(&self) -> bool {
        !matches!(self.ret, Ret::F32 | Ret::U64)
    }

    /// Whether the provider lists this method's export in vmm_ndll_exports (rev 2): every method
    /// bound T1 by name except AddRef and Release (ids 1, 2), which stay inline in the i686 thunk
    /// (a Release that reaches 0 crosses through [PRIVATE_CALL]), and except a [Class::Shim] or
    /// [Class::I686Only] row, whose export is its i686 shim: bound by name, xtajit would run the
    /// provider instead and the shim never (the D9N W4 probe, 29 Nov).
    pub fn exported(&self) -> bool {
        self.binds_t1()
            && self.id != 1
            && self.id != 2
            && !matches!(self.class(), Some(Class::Shim | Class::I686Only))
    }

    /// The i686 export of this method: vmm_w64_<Iface>_<Method>.
    pub fn export(&self, out: &mut [u8]) -> usize {
        let mut n = 0;
        for part in [EXPORT_PREFIX, self.iface, "_", self.name] {
            for &b in part.as_bytes() {
                if n < out.len() {
                    out[n] = b;
                }
                n += 1;
            }
        }
        n
    }
}

/// Prefix of every per-method export.
pub const EXPORT_PREFIX: &str = "vmm_w64_";
/// The hot-patch prologue every per-method export starts with (mov edi,edi; push ebp; mov ebp,esp;
/// pop ebp): the bytes ndll's entry-window match checks, and the 5 a Detours trampoline replays.
pub const PROLOGUE: [u8; 6] = [0x8b, 0xff, 0x55, 0x8b, 0xec, 0x5d];

/// The private export every fallback body calls: stdcall vmm_w64_call(id: u32, entry_esp: u32,
/// result: *mut u64) -> u32 (eax as the method would return it), pop 12. Bound T1 with no prologue
/// window an overlay patches; never declines after a state change.
pub const PRIVATE_CALL: &str = "vmm_w64_call";
/// The probe: stdcall vmm_w64_probe(req: *mut Probe) -> HRESULT, pop 4 (T1, at device and factory
/// creation).
pub const PROBE: &str = "vmm_w64_probe";
/// The i686 stubs the provider tail-calls (ret_code::TAIL, the guest stack as the app called the
/// method). Each reads its tail record from the two TLS words ([Probe::tls], [tail]), waits or
/// touches, re-issues the method through [PRIVATE_CALL], and returns to the app with the method's pop.
pub const WAIT_STUB: &str = "vmm_w64_wait";
pub const AV_STUB: &str = "vmm_w64_av";
/// Rev 2: see [tail::WAKE].
pub const WAKE_STUB: &str = "vmm_w64_wake";

/// Rev 2: the fixed layout of the guest slab ([Probe::slab]). The i686 side writes [slab::VTBL_DIR]
/// before the probe; the provider reads it once with copy_in at the probe and owns everything from
/// [slab::FACES] on (faces, count words, lock words).
pub mod slab {
    /// One u32 guest vtable address per [crate::methods::VTABLES] row, in that order.
    pub const VTBL_DIR: u32 = 0;
    /// [crate::WaitSlot] x [WAIT_SLOT_COUNT], indexed by [crate::Token::slot].
    pub const WAIT_SLOTS: u32 = 0x1000;
    pub const WAIT_SLOT_COUNT: u32 = 256;
    /// Provider-owned from here.
    pub const FACES: u32 = 0x3000;
    /// The smallest slab the probe accepts (64 KiB of faces).
    pub const MIN_LEN: u32 = FACES + 0x1_0000;
}

/// Rev 2: one waiter's slot in the slab. The provider fills slot [Token::slot] with copy_out under
/// the device lock before it tails to [WAIT_STUB] (or [WAKE_STUB]); the stub reads it, and a seq that
/// is not the token's means the wait is stale: retry at once. Then, by kind:
/// - token_kind::FENCE and ROOM: today's i686 executor wait, magic_gpu_wait(handle, value) through
///   winemagic, the unix call vmmate_d3d.dll already imports (the provider opens its executor through
///   the same libvmmate_display, so the handle means the same in both); ROOM waits for the fence
///   whose completion frees the room.
/// - token_kind::LOCK: RtlWaitOnAddress(word, &value, 4, NULL) while the u32 at `word` equals
///   `value` (the lock word with CONTENDED set); the unlocking call wakes it through [tail::WAKE].
///   No new unix-call entry is needed for any kind.
///
/// Rev 2.8 (880 row 186 follow-up 2): the slot is a seqlock. The writer stores seq = 0, Release,
/// writes the payload, Release, then stores the new seq (never 0, rev 2.7), each as its own copy_out.
/// A reader accepts the slot only when seq is non-zero and the same before and after its copy.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WaitSlot {
    pub seq: u32,
    /// A [token_kind].
    pub kind: u32,
    /// LOCK and WAKE: the guest address of the lock word.
    pub word: u64,
    /// FENCE and ROOM: the fence value; LOCK: the word's value to wait on; EVENT and CLOSE: the
    /// duplicated event.
    pub value: u64,
    /// FENCE and ROOM: the executor handle for magic_gpu_wait.
    pub handle: u64,
}

/// A 32-bit COM face: what an interface pointer handed to i686 code points at (16 bytes, in the
/// guest slab). One per interface pointer of an object; all faces of one object share one count word.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Face32 {
    /// Guest address of this interface's vtable (an array of export addresses).
    pub vtbl: u32,
    /// Guest address of the object's public reference count (u32, 4-byte aligned, in the slab):
    /// AddRef and Release above 1 are a lock xadd on it in the i686 thunk.
    pub count: u32,
    /// The native object's handle ([Handle]); native code reads only this and checks it.
    pub handle: u32,
    /// [FaceFlags] in the low 16 bits; the interface index ([methods::VTABLES]) in the high 16.
    pub kind: u32,
}

/// A native object's handle: 20-bit slot, 12-bit generation. A freed slot is quarantined
/// ([QUARANTINE] frees later) before reuse, and each reuse bumps its generation, so a stale face
/// never names a live object. Handles are checked in validate and again in decide, under the device
/// lock (V1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handle(pub u32);

impl Handle {
    pub const SLOT_BITS: u32 = 20;
    pub const fn new(slot: u32, generation: u32) -> Handle {
        Handle((generation & 0xfff) << Self::SLOT_BITS | (slot & ((1 << Self::SLOT_BITS) - 1)))
    }
    pub const fn slot(self) -> u32 {
        self.0 & ((1 << Self::SLOT_BITS) - 1)
    }
    pub const fn generation(self) -> u32 {
        self.0 >> Self::SLOT_BITS
    }
}

/// Freed handle slots wait this many frees before reuse.
pub const QUARANTINE: u32 = 4096;

pub mod face_flags {
    /// The face belongs to a native object (always set; an i686 object's interface never has it).
    pub const NATIVE: u32 = 1;
    /// The object is destroyed; the face slot is quarantined.
    pub const DEAD: u32 = 2;
}

/// The probe request the i686 side fills (all addresses are 32-bit guest addresses of memory the
/// i686 DLL reserved; the provider never allocates guest memory).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Probe {
    /// [CONTRACT] as the i686 side was built.
    pub contract: u32,
    /// [probe_kind].
    pub kind: u32,
    /// Face slab: faces and count words.
    pub slab: u32,
    pub slab_len: u32,
    /// The dynamic pool (DynMem) for DYNAMIC Maps of immediate and deferred contexts.
    pub dynpool: u32,
    pub dynpool_len: u32,
    /// Readback memory for Map(READ).
    pub readback: u32,
    pub readback_len: u32,
    /// Rev 2: args[0] is the guest address of the creation call's first stack argument
    /// (its entry esp + 4); the provider reads all of them itself with copy_in (D3D11CreateDevice 10,
    /// D3D11CreateDeviceAndSwapChain 12, CreateDXGIFactory/1 2, CreateDXGIFactory2 3). args[1..] are 0.
    /// Rev 2.11 (D9N): a [probe_kind::D3D9_DEVICE] probe carries [d9::probe_args] inline here
    /// instead (args[0] is the adapter, not a stack address); its d9 block is [Probe::readback].
    /// The TAIL targets reach the provider through its own vmm_ndll_exports aux names, which xtajit
    /// resolves into NdllCallV2::aux (rev 2.3): the probe row's aux is [WAIT_STUB, AV_STUB],
    /// every method row's and PRIVATE_CALL's is [WAKE_STUB, 0]; no Probe field carries them.
    /// When the mode comes back NATIVE the probe has **created** the object and written every out
    /// (ppDevice, pFeatureLevel, ppImmediateContext, ppSwapChain, ppFactory) through copy_out, and the
    /// probe's HRESULT is the creation's (a NULL ppDevice validates only: S_FALSE, inside the provider).
    /// When it comes back I686 the probe returns S_OK and wrote nothing: the i686 side creates as today.
    pub args: [u32; 8],
    /// Two TlsAlloc indices the i686 side reserved for the tail record ([tail]); the provider writes
    /// them through copy_out. Index < 64: TEB32 TlsSlots, teb32 + 0xE10 + 4 * index. Index 64-1087
    /// (rev 2.4): TlsExpansionSlots, the u32 array whose guest address is at teb32 + 0xF94
    /// (read with copy_in), element index - 64. The i686 side touches both words on each thread
    /// (TlsSetValue(index, 0) in DLL_THREAD_ATTACH) so the expansion array exists before a call.
    /// Rev 2.5 (880 row 186): a thread that loaded the DLL, or started before it, may still have no
    /// expansion array (the u32 at teb32 + 0xF94 is 0). Every provider entry that uses an index >= 64
    /// checks that word first, before any state change, and declines when it is 0 (ret_code::DECLINE).
    /// Every x86 body (a method export's and PRIVATE_CALL's) starts with TlsSetValue(index, 0) for
    /// both indices when TlsGetValue reports nothing set, then re-issues the call through PRIVATE_CALL,
    /// so the decline happens once per such thread. Decline reasons are now: a host fault in copy_in,
    /// a missing expansion array; both before any state change.
    pub tls: [u32; 2],
    /// Guest address of vmm_w64_call, for NdllHost::bound (the probe refuses unless it is bound).
    pub private_call: u32,
    /// Out: [probe_mode].
    pub mode: u32,
    /// Out: why a refusal was made ([refusal]), logged once by the i686 side.
    pub why: u32,
    /// Rev 2.9: DEVICE kinds only (0 for factories). The ring and upload heap the i686 side
    /// VirtualAlloc'd and attached through winemagic's magic_gpu_attach on this thread before the probe,
    /// so the executor's placement callback is registered from a Wine thread.
    pub gpu_ring: u32,
    pub gpu_ring_len: u32,
    pub gpu_heap: u32,
    pub gpu_heap_len: u32,
    /// Rev 2.9: the attach handle (low, high); 0 = no executor, and the probe refuses UNCOVERED.
    pub gpu_handle: [u32; 2],
    /// Rev 2.9: [gpu_flags].
    pub gpu_flags: u32,
    /// Rev 2.9: guest address of a [DisplayBlock], or 0 (the provider keeps its fixed display).
    pub display: u32,
    /// Out (rev 2.9): 1 when the native device took the ring, heap and handle (the provider detaches
    /// it at the device's destruction and hands the regions back through [Probe::retired]); 0: the
    /// i686 side detaches and frees them itself.
    pub gpu_owned: u32,
    /// Out (rev 2.9): up to two (ring, heap) pairs of earlier native devices the provider detached;
    /// the i686 side VirtualFree(MEM_RELEASE)s each non-zero one after the probe. More stay queued.
    pub retired: [u32; 4],
}

/// Rev 2.9: byte offsets of the [Probe] outputs (the provider writes only these).
pub mod probe_out {
    pub const MODE: u32 = 76;
    pub const GPU_OWNED: u32 = 116;
    pub const RETIRED: u32 = 120;
}

/// Rev 2.9: [Probe::gpu_flags].
pub mod gpu_flags {
    /// winemagic has magic_gpu_kick_async and magic_gpu_wait: the executor runs asynchronously.
    pub const ASYNC: u32 = 1;
}

/// Rev 2.9: what natively replaces the Win32 display queries. The i686 side fills it from
/// gpuident, hostcaps, sysmodes, display_clock, MonitorFromPoint and QueryPerformanceFrequency before a
/// probe; the provider copies it whole with copy_in. The modes array is `mode_count` x 16 bytes
/// (width, height, bpp, hz).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayBlock {
    pub vendor: u32,
    pub device: u32,
    pub subsys: u32,
    pub revision: u32,
    pub driver_version: [u32; 2],
    pub dedicated: [u32; 2],
    pub shared: [u32; 2],
    /// The current mode: width, height, bpp, hz.
    pub current: [u32; 4],
    pub hz: u32,
    /// The HMONITOR of the primary display.
    pub monitor: u32,
    pub qpc_frequency: [u32; 2],
    pub modes: u32,
    pub mode_count: u32,
    /// The adapter name, UTF-8, NUL-padded.
    pub name: [u8; 128],
}

impl Default for DisplayBlock {
    fn default() -> DisplayBlock {
        DisplayBlock {
            vendor: 0,
            device: 0,
            subsys: 0,
            revision: 0,
            driver_version: [0; 2],
            dedicated: [0; 2],
            shared: [0; 2],
            current: [0; 4],
            hz: 0,
            monitor: 0,
            qpc_frequency: [0; 2],
            modes: 0,
            mode_count: 0,
            name: [0; 128],
        }
    }
}

/// Rev 2.9: the most modes a [DisplayBlock] may list.
pub const MAX_MODES: u32 = 1024;

/// Rev 2.13: private step passed to [PRIVATE_CALL] after a DXGI display mode change (argument at
/// `[esp + 4]`: guest address of a [DisplayBlock]), dispatched to `dxgi::refresh_display`.
pub const DXGI_DISPLAY: u16 = 0xf100;

/// Rev 2.13: the i686 export the IDXGISwapChain..4 vtables hold in IUnknown::Release's slot so
/// a swap chain released while fullscreen restores the window and display mode on reaching 0.
pub const SWAPCHAIN_RELEASE: &str = "vmm_w64_dxgi_SwapChainRelease";

pub mod probe_kind {
    /// D3D11CreateDevice.
    pub const DEVICE: u32 = 1;
    /// CreateDXGIFactory and CreateDXGIFactory1 (riid, ppFactory).
    pub const FACTORY: u32 = 2;
    /// D3D11CreateDeviceAndSwapChain.
    pub const DEVICE_AND_SWAPCHAIN: u32 = 3;
    /// Rev 2: CreateDXGIFactory2 (Flags, riid, ppFactory).
    pub const FACTORY2: u32 = 4;
    /// D9N: IDirect3D9::CreateDevice and IDirect3D9Ex::CreateDeviceEx, after the i686 side checked the
    /// present parameters and did the window and mode work. [super::Probe::args] holds the words [super::d9::probe_args]
    /// names, [super::Probe::dynpool] the guest arena's first chunk and [super::Probe::readback] the
    /// device's [super::d9] block ([super::d9::BLOCK_LEN] bytes).
    pub const D3D9_DEVICE: u32 = 5;
}

/// The mode of one device or factory (V4: per object, not per process). A native object and an
/// i686 object never meet: a native call given an i686 object, or the reverse, returns E_INVALIDARG.
/// An i686 device is self-contained (its own i686 factory, or pAdapter NULL), so a refused device
/// type keeps working as it does today.
pub mod probe_mode {
    pub const I686: u32 = 0;
    pub const NATIVE: u32 = 1;
}

pub mod refusal {
    pub const NONE: u32 = 0;
    pub const SWITCH_OFF: u32 = 1;
    pub const CONTRACT: u32 = 2;
    /// [PRIVATE_CALL] or the sample method export is not bound T1 right now.
    pub const NOT_BOUND: u32 = 3;
    /// D3D11_CREATE_DEVICE_DEBUG or VIDEO_SUPPORT with a NULL adapter, an uncovered driver type
    /// or feature level.
    pub const UNCOVERED: u32 = 4;
    /// An i686 adapter or factory was passed to a native creation, or the reverse.
    pub const CROSS_MODE: u32 = 5;
    /// The process has loaded d3d10_1, d2d1, dcomp or d3d11on12 (shared-resource users); every
    /// later probe refuses too. D3D11On12CreateDevice is never probed (V4).
    pub const SHARING: u32 = 6;
}

/// A wait the provider hands to [WAIT_STUB] (NDLL_TAIL arg0). The waiter registered it under the
/// device lock (fence) or in the lock word (lock) before the tail, so no wake is lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token(pub u32);

impl Token {
    /// Rev 2.6: the token for "no free wait slot": the stub yields (SwitchToThread) and retries.
    /// Rev 2.7 (880): the provider never issues seq 0 (seqs start at 1 and skip 0 on wrap at 2^22),
    /// and the stub compares the token with STALE before it reads any WaitSlot.
    pub const STALE: Token = Token(0);
    pub const fn new(kind: u32, slot: u32, seq: u32) -> Token {
        Token((kind & 3) << 30 | (slot & 0xff) << 22 | (seq & 0x3f_ffff))
    }
    pub const fn kind(self) -> u32 {
        self.0 >> 30
    }
    /// The calling thread's wait slot (per-thread, 256 per process).
    pub const fn slot(self) -> u32 {
        (self.0 >> 22) & 0xff
    }
    pub const fn seq(self) -> u32 {
        self.0 & 0x3f_ffff
    }
}

pub mod token_kind {
    /// Wait for a GPU fence value: the stub waits on the recorder's completion futex (today's
    /// i686 unix-call wait), then retries the call.
    pub const FENCE: u32 = 0;
    /// Wait for a lock word ([LockWord]): the device lock taken with try_lock that failed, and
    /// ID3D11Multithread's Enter. The stub futex-waits on the word while CONTENDED is set; every
    /// unlock that sees CONTENDED wakes it (V3). Never woken by the executor.
    pub const LOCK: u32 = 1;
    /// Wait for ring or heap room: the executor's progress futex.
    pub const ROOM: u32 = 2;
    /// Rev 2.9: a query only the i686 side can answer (it needs Win32). WaitSlot.word is the
    /// hwnd and WaitSlot.value a [super::host_query]. The wait stub answers it into the thread's two
    /// tail TLS words ([super::answer]) and re-issues; nothing was committed before the tail.
    pub const HOST: u32 = 3;
}

/// Rev 2.9: WaitSlot kinds that are never a [Token] kind (a WAKE tail carries them, no token).
pub mod slot_kind {
    /// Present committed natively: the wake stub wakes WaitSlot.word when it is non-zero (as for
    /// token_kind::LOCK), then calls winemagic's magic_gpu_kick_async(handle, value = the hwnd) on this
    /// Wine thread, so the executor's placement lookup stays where it is for an i686 device.
    pub const KICK: u32 = 4;
    /// Rev 2.10 (G24): a video memory budget change
    /// (IDXGIAdapter3::RegisterVideoMemoryBudgetChangeNotificationEvent): the wake stub calls
    /// SetEvent(WaitSlot.value = the provider's duplicate of the app's event, [host_query::DUP_EVENT])
    /// on this Wine thread. WaitSlot.word is 0 (a lock wake never rides it).
    pub const EVENT: u32 = 5;
    /// Rev 2.10 (G24): the wake stub calls CloseHandle(WaitSlot.value = such a duplicate, no longer
    /// registered and carried by no EVENT tail still in flight). WaitSlot.word is 0.
    pub const CLOSE: u32 = 6;
    /// D9N: a Release (or a drain) destroyed objects with i686 parts (a device's fullscreen companion,
    /// a surface's GDI DC, the IDirect3D9 reference). Their companion ids are queued in the device's
    /// [super::d9] block ([super::d9::TEARDOWN]); the wake stub runs each one's i686 teardown on this
    /// Wine thread, then returns eax with the method's pop.
    pub const TEARDOWN: u32 = 7;
}

/// Rev 2.9: [token_kind::HOST] queries.
pub mod host_query {
    /// GetClientRect(hwnd): the answer's word 1 is width | height << 16, each clamped to 1..65535,
    /// or 0 when GetClientRect fails.
    pub const CLIENT_SIZE: u32 = 1;
    /// Rev 2.10 (G24): DuplicateHandle(the current process, WaitSlot.word = the app's event, the
    /// current process, same access): the answer's word 1 is the duplicate, or 0 when it fails.
    pub const DUP_EVENT: u32 = 2;
    /// D9N: VirtualAlloc(MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) of WaitSlot.word bytes (a multiple of
    /// 64 KiB) below 4 GiB for the device's guest arena; the answer's word 1 is the base, or 0 when the
    /// allocation failed (the provider answers E_OUTOFMEMORY or D3DERR_OUTOFVIDEOMEMORY as com.rs does).
    /// The provider gives chunks back through [super::d9::TEARDOWN] entries of kind [super::d9::teardown::FREE].
    pub const ALLOC: u32 = 3;
}

/// Rev 2.9: a [token_kind::HOST] answer in the tail TLS words. Word 0 is [answer::word0] (tail kind
/// bits 0, so it is never a tail record), word 1 the value (0: the query failed, e.g. GetClientRect
/// on an invalid window; the provider answers what com.rs does then). The provider takes it only on
/// the re-issue of the call that asked: word 0 must name the same method, query and the low 9 bits of
/// the request token's seq, and the provider clears word 0 when it takes it.
pub mod answer {
    pub const FLAG: u32 = 1 << 29;
    pub const fn word0(query: u32, method: u16, seq: u32) -> u32 {
        FLAG | (query & 0xf) << 16 | (seq & 0x1ff) << 20 | method as u32
    }
    pub const fn client_size(width: u32, height: u32) -> u32 {
        let w = if width == 0 {
            1
        } else if width > 0xffff {
            0xffff
        } else {
            width
        };
        let h = if height == 0 {
            1
        } else if height > 0xffff {
            0xffff
        } else {
            height
        };
        w | h << 16
    }
}

/// A guest-visible lock word (in the slab) for the device lock and ID3D11Multithread (V3):
/// bit 0 held, bit 1 contended; the holder's unlock clears both and wakes the word when CONTENDED
/// was set. Native code spins at most [LOCK_SPIN_NS] before it sets CONTENDED and tails to the stub.
pub mod lock_word {
    pub const HELD: u32 = 1;
    pub const CONTENDED: u32 = 2;
}
pub const LOCK_SPIN_NS: u32 = 2000;

/// The tail record in the two TLS words: word 0 = kind (bits 30-31: [tail::WAIT] or [tail::AV]),
/// access (bits 28-29, [access]), method id (bits 0-15); word 1 = the [Token] (WAIT) or the faulting
/// guest address (AV).
pub mod tail {
    pub const WAIT: u32 = 1;
    pub const AV: u32 = 2;
    /// Rev 2: the provider released a lock word whose CONTENDED bit was set. The stub calls
    /// RtlWakeAddressAll on the word ([super::WaitSlot::word] of the thread's slot), then returns to
    /// the app with eax = word 1 and the method's pop (no retry). [super::WAKE_STUB].
    pub const WAKE: u32 = 3;
    /// Rev 2: set in word 0 when the call came through [super::PRIVATE_CALL], so the stub runs on that
    /// call's stack (id, entry_esp, result) and returns with its pop of 12; clear when it came through
    /// a method export (the app's stack). The stub may also assert [esp+4] < 0x10000 (an id, never a
    /// `this`), but the bit decides.
    pub const VIA_PRIVATE: u32 = 1 << 27;
    /// Rev 2.1: for [WAKE] only, bits 16-23 of word 0 carry the WaitSlot index whose
    /// `word` the stub wakes (word 1 holds eax, so no token reaches the stub). Zero for other kinds.
    pub const SLOT_SHIFT: u32 = 16;
    pub const fn wake_word0(slot: u32, via_private: bool, method: u16) -> u32 {
        word0(WAKE, 0, method)
            | (slot & 0xff) << SLOT_SHIFT
            | if via_private { VIA_PRIVATE } else { 0 }
    }
    pub const fn word0(kind: u32, access: u16, method: u16) -> u32 {
        kind << 30 | (access as u32 & 3) << 28 | method as u32
    }
}

/// The per-thread repeat state behind [AV_STUB] (V2, M2), kept native-side keyed by teb32: the
/// method, the faulting guest address and the access kind. The stub touches the address with a matching access (read: a load; write:
/// lock or byte [addr], 0, so a write-watched page records the write and lets it through), then
/// retries. A second fault at the same address and kind inside one repeat raises
/// STATUS_ACCESS_VIOLATION with that address. Cleared by every completed call.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Repeat {
    pub method: u16,
    /// [access].
    pub access: u16,
    pub addr: u32,
}

pub mod access {
    pub const READ: u16 = 1;
    pub const WRITE: u16 = 2;
}

/// The record xtajit passes to an ABI-2 provider: ABI 1's 80 bytes (layout unchanged, so the wine
/// provider is untouched) with the guest's esp at entry appended. A provider reads arguments past
/// the fourth from esp (guest memory is host memory).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct NdllCallV2 {
    pub args: [u64; 4],
    pub teb32: u64,
    pub aux: [u64; 2],
    pub eax: u32,
    pub pop: u32,
    pub target: u64,
    pub arg0: u64,
    /// The guest esp at the export's entry ([esp] is the return address, [esp+4] \`this\`).
    pub esp: u64,
    /// ABI 3: the provider's per-thread block for the calling thread, as the provider left it
    /// on this thread's last call (0: none yet). xtajit keeps it per guest thread and passes it
    /// back, so the provider reaches its per-call state with a load instead of a Mach-O
    /// thread-local access (a call into dyld). Only the provider reads or writes it.
    pub thread: u64,
}

/// Rules W1 implements in xtajit, stated here so W2 and W3 can rely on them:
/// - Every slot-1 export is Kind::ProviderOwned: never dropped by adapt(), never switched off by
///   VMMATE_X86_NDLL_OFF; its declines are counted. The provider declines only before a state change.
/// - TF set: slot-1 exports are step exits; the provider runs from the run loop (arguments read
///   fault-safe) and the single-step trap is raised at the return address or TAIL target.
/// - A host fault in the provider outside copy_in/copy_out is a provider bug: it lands on T1's pad,
///   is counted, and the x86 body runs; from then on NdllHost::landed is non-zero and every provider
///   entry answers DXGI_ERROR_DEVICE_REMOVED before any lock (880 row 178).
/// - The run-loop path of a TF-stepping thread has no landing pad: a provider fault there crashes
///   the process, so copy_in/copy_out are mandatory there too (880 L1).
/// - A non-stack PAGE_GUARD output has its guard cleared by Wine before copy_out returns -1: the
///   AV stub's touch then succeeds and it retries (880 L2).
/// - Unbound (NDLL off, census, slot not loaded, entry bytes changed): the x86 body runs; the probe
///   refuses native mode unless NdllHost::bound(private_call) is 1.
pub mod rules {}

/// D9N (docs/designs/d3d9-wow64-native.md): the Direct3D 9 family's shared layouts. One block per native
/// device, which the i686 side VirtualAllocs before the probe ([Probe::readback]): the fullscreen
/// state its Wine-thread companion publishes, the teardown queue, the device lock word and the
/// write-combined setter ring. Every field is a u32 at a fixed offset; the i686 side and the provider
/// reach it as guest memory (the provider through copy_in/copy_out).
pub mod d9 {
    /// [super::Probe::args] for [super::probe_kind::D3D9_DEVICE].
    pub mod probe_args {
        pub const ADAPTER: usize = 0;
        /// D3DDEVTYPE (only HAL is probed).
        pub const DEVICE_TYPE: usize = 1;
        pub const FOCUS_WINDOW: usize = 2;
        pub const BEHAVIOR_FLAGS: usize = 3;
        /// Guest address of the D3DPRESENT_PARAMETERS as the i686 side filled them (56 bytes).
        pub const PRESENT_PARAMS: usize = 4;
        /// 1: CreateDeviceEx (IDirect3DDevice9Ex semantics).
        pub const EX: usize = 5;
        /// Guest address of the out pointer (ppReturnedDeviceInterface).
        pub const OUT: usize = 6;
        /// The i686 companion id of the device (fullscreen state, cursor, IDirect3D9 reference), for
        /// [super::TEARDOWN] entries.
        pub const COMPANION: usize = 7;
    }

    /// The fullscreen state block (seqlock: [FS_SEQ] even when stable). The companion rewrites it on
    /// the Wine thread at each focus event; the provider reads it with copy_in and retries while the
    /// sequence is odd or changed.
    pub const FS_SEQ: u32 = 0x00;
    /// The fullscreen9.rs state (fs9::STATE_*).
    pub const FS_STATE: u32 = 0x04;
    /// [fs_flags].
    pub const FS_FLAGS: u32 = 0x08;
    /// The fullscreen window (HWND), 0 when windowed.
    pub const FS_WINDOW: u32 = 0x0c;
    pub mod fs_flags {
        pub const MODE_CHANGED: u32 = 1;
        pub const OCCLUDED: u32 = 2;
        pub const MINIMIZED_UNWATCHED: u32 = 4;
    }
    /// Non-zero while a Reset runs its steps (PREPARE .. SETTLE/FAILED): other threads' calls tail to
    /// LOCK on [LOCK] until it clears.
    pub const RESETTING: u32 = 0x40;
    /// D9N §6f S2 (rev 2 M2), reserved by S3: non-zero once the executor removed the device. The
    /// provider writes it with a release store, outside the [FS_SEQ] seqlock; the i686 side's
    /// TestCooperativeLevel and CheckDeviceState read it with an acquire load.
    pub const REMOVED: u32 = 0x44;

    /// D9N §6f S2 (decision 29 Nov, reserved by S3): the device's **cross-at** word, at this
    /// offset from a Direct3D 9 device face's count word ([super::Face32::count]): the second word
    /// of the device's 16-byte count cell in the slab, which the provider zeroes when it places the
    /// device and then writes with release stores as the number of app surfaces bound as render
    /// target or depth stencil. The device faces' Release thunk ([DEVICE_RELEASE]) crosses with
    /// method id 2 (the Release-to-0 path) whenever the new count is at or below it, not only at 0,
    /// so the provider can break the device <-> bound surface cycle as com.rs's device_release does.
    /// The D3D11 and DXGI thunks are unchanged.
    pub const CROSS_AT: u32 = 4;
    /// The i686 export the IDirect3DDevice9 and IDirect3DDevice9Ex vtables hold in IUnknown::Release's
    /// slot ([CROSS_AT]).
    pub const DEVICE_RELEASE: &str = "vmm_w64_d9_DeviceRelease";

    /// D9N §6f S3: the record [private::PRESENT_COMMIT]'s args\[0\] points at, built by the i686
    /// Present shim after its refusal checks and pacer (guest stack memory, valid for the call).
    /// Every field is a u32 at the offset named.
    pub mod present {
        /// The swap chain's face (IDirect3DSwapChain9::Present), 0 for the device's implicit one.
        pub const SWAP_CHAIN: u32 = 0x00;
        /// The vblank count the pacer chose (0: immediate, 1-4).
        pub const SYNC: u32 = 0x04;
        /// The window to present to (the swap chain's own when the app passed NULL).
        pub const HWND: u32 = 0x08;
        /// 1 when [SRC] holds the app's source rectangle (left, top, right, bottom as i32).
        pub const HAS_SRC: u32 = 0x0c;
        pub const SRC: u32 = 0x10;
        /// 1: stretch over the client area (no destination rectangle).
        pub const STRETCH: u32 = 0x20;
        /// The app's D3DPRESENT_* flags (PresentEx and the swap chain's Present; 0 otherwise).
        pub const FLAGS: u32 = 0x24;
        /// Guest address of the D3DGAMMARAMP to show (1536 bytes), 0 for none (GR1, fullscreen).
        pub const GAMMA: u32 = 0x28;
        /// The GPU frames in flight LQ1 asks for (0: leave as is).
        pub const FRAMES: u32 = 0x2c;
        pub const LEN: u32 = 0x30;
    }

    /// The teardown queue: [TEARDOWN] (head, written by the provider), [TEARDOWN] + 4 (tail, written by
    /// the wake stub), then [TEARDOWN_SLOTS] entries of two words (kind, id) from [TEARDOWN] + 8.
    pub const TEARDOWN: u32 = 0x80;
    /// A power of two, so a slot index (the u32 counter modulo the slot count) stays continuous across
    /// the counters' wrap.
    pub const TEARDOWN_SLOTS: u32 = 64;
    pub mod teardown {
        /// The device's companion (focus hook, display mode, cursor, the IDirect3D9 reference).
        pub const DEVICE: u32 = 1;
        /// A surface's GDI DC (GetDC that was never released).
        pub const SURFACE_DC: u32 = 2;
        /// A guest arena chunk to VirtualFree (the id is its base).
        pub const FREE: u32 = 3;
    }

    /// D9N W3a: the wake stub's side of the teardown queue. Runs f(kind, id) for each entry between
    /// the tail and the head, each claimed by moving the tail past it with a CAS, so two threads'
    /// stubs never run one entry twice; entry(i) reads slot i. The head is loaded after the tail, so
    /// a distance above [TEARDOWN_SLOTS] can only be a queue the app scribbled on: it is dropped
    /// (the tail moves forward to the head), never run. Runs at most [TEARDOWN_SLOTS] entries; later
    /// ones go with the next wake.
    pub fn drain_teardown(
        head: &core::sync::atomic::AtomicU32,
        tail: &core::sync::atomic::AtomicU32,
        entry: impl Fn(u32) -> (u32, u32),
        mut f: impl FnMut(u32, u32),
    ) {
        use core::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed};
        for _ in 0..TEARDOWN_SLOTS {
            let at = tail.load(Acquire);
            let end = head.load(Acquire);
            if at == end {
                return;
            }
            if end.wrapping_sub(at) > TEARDOWN_SLOTS {
                let _ = tail.compare_exchange(at, end, AcqRel, Relaxed);
                return;
            }
            let (kind, id) = entry(at % TEARDOWN_SLOTS);
            if tail
                .compare_exchange(at, at.wrapping_add(1), AcqRel, Relaxed)
                .is_ok()
            {
                f(kind, id);
            }
        }
    }

    /// The device lock word ([super::lock_word]): the provider's device lock and the setter thunks'
    /// ring lock are this one word, so a drain and an append never overlap.
    pub const LOCK: u32 = 0x1000;
    /// The setter ring: [RING_WRITE] (bytes, written under [LOCK] by the setter thunks), [RING_READ]
    /// (bytes, written under [LOCK] by the provider's drain), then [RING_LEN] bytes of records from
    /// [RING]. A record is u16 method id, u16 length in words (header included), the method's argument
    /// words, then the data the method reads by pointer (constants, a matrix), copied at the call. A
    /// thunk whose record does not fit drops the lock and calls the method's export, which drains first.
    pub const RING_WRITE: u32 = 0x1004;
    pub const RING_READ: u32 = 0x1008;
    pub const RING: u32 = 0x1040;
    pub const RING_LEN: u32 = 0x1_0000;
    pub const BLOCK_LEN: u32 = RING + RING_LEN;

    /// Ids the i686 side passes to [super::PRIVATE_CALL] for the D3D9 steps that are not one COM method
    /// (above every [super::methods::METHODS] id).
    pub mod private {
        /// Drain the setter ring and return S_OK (a thunk with a record that does not fit, or an i686
        /// shim that must see the drained state).
        pub const DRAIN: u16 = 0xf000;
        /// Reset step 1: release the swap chain's resources, refuse while D3DPOOL_DEFAULT resources live.
        pub const RESET_PREPARE: u16 = 0xf001;
        /// Reset step 2 (after the i686 side's give_up and present parameter checks): rebuild the swap
        /// chain from the parameters at args[0].
        pub const RESET_REBUILD: u16 = 0xf002;
        /// Reset step 3: the mode was applied; the device is operational.
        pub const RESET_SETTLE: u16 = 0xf003;
        /// Reset step 3 when the i686 side's mode change failed: the device stays lost.
        pub const RESET_FAILED: u16 = 0xf004;
        /// Present's native part (after the i686 refusal checks and pacer): commit and answer the kick.
        pub const PRESENT_COMMIT: u16 = 0xf005;
        /// D3D8's CreateVertexShader with a declaration: the converted D3D9 declaration (d3d8.rs).
        /// args\[0\] is the guest address of three words ([converted_decl]).
        pub const CREATE_CONVERTED_DECL: u16 = 0xf006;
        /// D9N §6f S3: [CREATE_CONVERTED_DECL]'s record: the D3DVERTEXELEMENT9 bytes of d3d8's
        /// elements9 (the end element included), their length in bytes, and where the new
        /// declaration's face goes (written only on success).
        pub mod converted_decl {
            pub const ELEMENTS: u32 = 0;
            pub const LEN: u32 = 4;
            pub const OUT: u32 = 8;
        }
        pub const FIRST: u16 = DRAIN;
        pub const LAST: u16 = CREATE_CONVERTED_DECL;
    }
}

#[cfg(test)]
mod tests;
