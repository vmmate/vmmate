//! The front core's object table (W3b owns it; W3a's contexts use it). Contract: vmmate-d3d-w64abi
//! (Handle, QUARANTINE, Face32, lock_word); design: docs/designs/d3d-wow64-native.md items 2, 3, 6.
//!
//! - **One table per process.** Every native object (factory, adapter, output, device, contexts,
//!   resources, views, shaders, states, queries, swap chains) has a slot. A [Handle] is the slot
//!   (20 bits) and its generation (12 bits). Slot 0 is never used, so handle 0 is "none".
//! - **Entries never move.** Slots live in 4096-entry chunks that are allocated on first use and
//!   kept for the life of the table, so a lock-free [Table::peek] (the validate phase) can read
//!   any slot's state word while another thread creates or frees objects.
//! - **Quarantine.** A freed slot waits in a FIFO until QUARANTINE (4096) later frees before it is
//!   reused, and each reuse bumps its generation. A stale face therefore never names a live object.
//! - **Lock domains.** Each device and each factory is a [Domain] with the contract's guest-visible
//!   lock word (bit 0 held, bit 1 contended). An object belongs to one domain for its whole life:
//!   its device (resources, views, contexts, swap chains) or its factory (adapters, outputs). Its
//!   payload is read or written only under that domain's lock, through a [Guard]. [Objs::get]
//!   re-checks the generation and the domain under the lock (V1), so a handle that went stale
//!   between validate and decide is refused there too.
//! - **Lock order:** a factory's domain before a device's domain; never two devices at once.
//!
//! Domains are leaked when their device or factory is destroyed (about 64 bytes each, a handful
//! per process), so a [Peek] taken before the destroy stays a valid pointer; its state is Dead.

use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::sync::Mutex;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub use vmmate_d3d_w64abi::Handle;
use vmmate_d3d_w64abi::methods::{OBJECTS, OBJECTS9, VTABLES};
use vmmate_d3d_w64abi::{Face32, QUARANTINE, face_flags, lock_word};

use crate::calltls::CallTls;
use crate::guest::Guest;
use crate::objects::{DeviceState, FactoryState, Obj, Private};

/// What a native object is: one per row of the contract's OBJECTS, then one per row of OBJECTS9
/// (D9N; same order, so every D3D11 kind keeps its value).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Factory,
    Adapter,
    Output,
    SwapChain,
    Device,
    Context,
    Deferred,
    CommandList,
    Texture1D,
    Texture2D,
    Texture3D,
    Buffer,
    Rtv,
    Srv,
    Dsv,
    Uav,
    VertexShader,
    PixelShader,
    ComputeShader,
    GeometryShader,
    HullShader,
    DomainShader,
    InputLayout,
    BlendState,
    RasterizerState,
    DepthStencilState,
    SamplerState,
    Query,
    Predicate,
    ContextState,
    Fence,
    Device9,
    SwapChain9,
    Texture9,
    CubeTexture9,
    VolumeTexture9,
    Surface9,
    Volume9,
    VertexBuffer9,
    IndexBuffer9,
    VertexShader9,
    PixelShader9,
    VertexDeclaration9,
    Query9,
    StateBlock9,
}

impl Kind {
    pub const ALL: [Kind; 45] = [
        Kind::Factory,
        Kind::Adapter,
        Kind::Output,
        Kind::SwapChain,
        Kind::Device,
        Kind::Context,
        Kind::Deferred,
        Kind::CommandList,
        Kind::Texture1D,
        Kind::Texture2D,
        Kind::Texture3D,
        Kind::Buffer,
        Kind::Rtv,
        Kind::Srv,
        Kind::Dsv,
        Kind::Uav,
        Kind::VertexShader,
        Kind::PixelShader,
        Kind::ComputeShader,
        Kind::GeometryShader,
        Kind::HullShader,
        Kind::DomainShader,
        Kind::InputLayout,
        Kind::BlendState,
        Kind::RasterizerState,
        Kind::DepthStencilState,
        Kind::SamplerState,
        Kind::Query,
        Kind::Predicate,
        Kind::ContextState,
        Kind::Fence,
        Kind::Device9,
        Kind::SwapChain9,
        Kind::Texture9,
        Kind::CubeTexture9,
        Kind::VolumeTexture9,
        Kind::Surface9,
        Kind::Volume9,
        Kind::VertexBuffer9,
        Kind::IndexBuffer9,
        Kind::VertexShader9,
        Kind::PixelShader9,
        Kind::VertexDeclaration9,
        Kind::Query9,
        Kind::StateBlock9,
    ];

    pub fn from_u8(k: u8) -> Option<Kind> {
        Kind::ALL.get(usize::from(k)).copied()
    }

    /// The contract's OBJECTS (or OBJECTS9) name ("Texture2D", "Surface9").
    pub fn name(self) -> &'static str {
        match self.d9_index() {
            None => OBJECTS[self as usize].0,
            Some(i) => OBJECTS9[i].0,
        }
    }

    /// The interfaces this kind answers in QueryInterface (besides IUnknown), bases first. An
    /// OBJECTS9 row names its most derived interface only; its bases are the VTABLES rows whose
    /// slots are a prefix of that one's (IDirect3DTexture9: IDirect3DResource9,
    /// IDirect3DBaseTexture9, IDirect3DTexture9).
    pub fn interfaces(self) -> &'static [&'static str] {
        static CHAINS: std::sync::OnceLock<Vec<Vec<&'static str>>> = std::sync::OnceLock::new();
        let Some(i) = self.d9_index() else {
            return OBJECTS[self as usize].1;
        };
        &CHAINS.get_or_init(|| {
            OBJECTS9
                .iter()
                .map(|(_, leaves)| {
                    let mut chain: Vec<(usize, &'static str)> = Vec::new();
                    for leaf in leaves.iter() {
                        let Some((_, slots)) = VTABLES.iter().find(|(n, _)| n == leaf) else {
                            continue;
                        };
                        for (name, v) in VTABLES {
                            if v.len() > 3
                                && slots.starts_with(v)
                                && !chain.iter().any(|(_, n)| n == name)
                            {
                                chain.push((v.len(), *name));
                            }
                        }
                    }
                    chain.sort_by_key(|(len, _)| *len);
                    chain.into_iter().map(|(_, n)| n).collect()
                })
                .collect()
        })[i]
    }

    /// D9N: the kind's OBJECTS9 row, None for a D3D11 or DXGI kind.
    fn d9_index(self) -> Option<usize> {
        (self as usize).checked_sub(OBJECTS.len())
    }

    /// D9N: a Direct3D 9 object (crate::d9dev).
    pub fn is_d9(self) -> bool {
        self.d9_index().is_some()
    }

    pub fn is_resource(self) -> bool {
        matches!(
            self,
            Kind::Texture1D | Kind::Texture2D | Kind::Texture3D | Kind::Buffer
        )
    }

    pub fn is_view(self) -> bool {
        matches!(self, Kind::Rtv | Kind::Srv | Kind::Dsv | Kind::Uav)
    }

    pub fn is_shader(self) -> bool {
        matches!(
            self,
            Kind::VertexShader
                | Kind::PixelShader
                | Kind::ComputeShader
                | Kind::GeometryShader
                | Kind::HullShader
                | Kind::DomainShader
        )
    }

    /// A kind that owns a lock domain.
    pub fn is_domain(self) -> bool {
        matches!(self, Kind::Device | Kind::Factory | Kind::Device9)
    }
}

const CHUNK_BITS: u32 = 12;
const CHUNK: usize = 1 << CHUNK_BITS;
const CHUNKS: usize = 1 << (Handle::SLOT_BITS - CHUNK_BITS);
/// The highest slot plus one.
pub const SLOTS: u32 = 1 << Handle::SLOT_BITS;

/// State word: generation in bits 0-11, LIVE in bit 12, the kind in bits 16-23.
const GEN_MASK: u32 = 0xfff;
const LIVE: u32 = 1 << 12;
const KIND_SHIFT: u32 = 16;

fn state_word(generation: u32, kind: Kind) -> u32 {
    (generation & GEN_MASK) | LIVE | (kind as u32) << KIND_SHIFT
}

/// Where an object's faces (guest addresses) and public count word (a host address: the count word's
/// guest address in the engine, where guest memory is host memory below 4 GiB) are. The slab
/// hands them out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Faces {
    /// Guest address of the first face (16-byte faces follow each other), 0 for none.
    pub first: u32,
    /// Number of faces.
    pub n: u32,
    /// Host address of the object's single public count word (4-byte aligned), 0 for none.
    pub count: u64,
}

impl Faces {
    /// Whether face is one of these faces.
    pub fn has(&self, face: u32) -> bool {
        let size = std::mem::size_of::<Face32>() as u32;
        face >= self.first
            && self.first != 0
            && (face - self.first).is_multiple_of(size)
            && (face - self.first) / size < self.n
    }

    /// The face of index i.
    pub fn face(&self, i: u32) -> Option<u32> {
        (i < self.n).then(|| self.first + i * std::mem::size_of::<Face32>() as u32)
    }
}

/// An object's native-side record (read and written under its domain's lock).
pub struct Body {
    pub obj: Obj,
    /// Internal (native-only) holds: bound state, views on a resource, the immediate context on
    /// its device. The object is destroyed when this and the public count are both 0.
    pub holds: u32,
    /// SetPrivateData / SetPrivateDataInterface.
    pub private: Private,
    pub faces: Faces,
    /// The object holds its one public count on its device (or factory): from creation until
    /// its public count reaches 0, and again from a native AddRef that took it back from 0.
    pub dom_ref: bool,
}

struct Entry {
    state: AtomicU32,
    domain: AtomicPtr<Domain>,
    /// Copy of the faces for the lock-free face check in [Table::resolve].
    first_face: AtomicU32,
    nfaces: AtomicU32,
    body: UnsafeCell<Option<Body>>,
}

impl Entry {
    fn new() -> Entry {
        Entry {
            state: AtomicU32::new(0),
            domain: AtomicPtr::new(std::ptr::null_mut()),
            first_face: AtomicU32::new(0),
            nfaces: AtomicU32::new(0),
            body: UnsafeCell::new(None),
        }
    }
}

/// A guest-visible lock word (the contract's lock_word): a host pointer to a u32 in the slab, or a
/// host allocation in tests.
#[derive(Clone, Copy, Debug)]
pub struct LockWord(NonNull<AtomicU32>);

// SAFETY: the word is only accessed atomically.
unsafe impl Send for LockWord {}
// SAFETY: as above.
unsafe impl Sync for LockWord {}

impl LockWord {
    /// # Safety
    /// host is the 4-byte aligned host address ([crate::guest::Guest::host]) of a slab word that
    /// stays committed and is used only as this lock word for the life of the process.
    pub unsafe fn at(host: u64) -> Option<LockWord> {
        if host == 0 || !host.is_multiple_of(4) {
            return None;
        }
        NonNull::new(host as usize as *mut AtomicU32).map(LockWord)
    }

    /// A word in host memory, leaked (tests, and domains whose word the guest never waits on).
    pub fn host() -> LockWord {
        LockWord(NonNull::from(Box::leak(Box::new(AtomicU32::new(0)))))
    }

    pub fn get(&self) -> &AtomicU32 {
        // SAFETY: LockWord's constructors guarantee a live, aligned word for the process lifetime.
        unsafe { self.0.as_ref() }
    }

    /// The word's address (guest address when it is in the slab).
    pub fn addr(&self) -> u64 {
        self.0.as_ptr() as usize as u64
    }
}

/// The payload of a lock domain.
pub enum DomainState {
    Device(Box<DeviceState>),
    Factory(Box<FactoryState>),
    /// D9N: a native Direct3D 9 device (crate::d9dev).
    Device9(Box<crate::d9dev::Dev9>),
    /// Its device or factory was destroyed.
    Dead,
}

/// A device or factory: the lock word and the state it guards.
pub struct Domain {
    /// The lock word ([LockWord]); D9N: a Direct3D 9 device's word is d9::LOCK in its d9 block,
    /// moved to a slab word by [Guard::retire_word] before that block is freed.
    word: AtomicPtr<AtomicU32>,
    handle: AtomicU32,
    state: UnsafeCell<DomainState>,
    /// Faces of objects freed where no guest was at hand ([Objs::bury]); lock holder only.
    buried: UnsafeCell<Vec<Faces>>,
    /// The device's off-thread queue (ctx::cs::Queue, leaked like the domain), null until
    /// the immediate context records its first call through it. Every lock take but the worker's
    /// replays what it queued first ([set_catch_up]). Invariant: ext is null or holds the one
    /// leaked ctx::cs::Queue of this domain, stored once by ctx::cs::queue() with a
    /// compare-exchange and never replaced or freed; ctx::cs's catch_up and on_kill (the kill
    /// hook, [set_kill_hook]) cast it to a Queue on that basis.
    pub(crate) ext: AtomicPtr<()>,
    /// Threads spinning for this lock past their first CAS: the CS worker gives the lock up after
    /// its current operation while this is not 0.
    pub(crate) spinners: AtomicU32,
    /// D9N: the domain's own drain ([Domain::set_drain]), run at every lock take after the
    /// catch-up; null for none.
    drain: AtomicPtr<()>,
    /// D9N: the word can move ([Guard::retire_word]), so lock takes count themselves in users.
    retirable: bool,
    /// D9N: lock takes of a retirable domain between loading its word and their last access to
    /// it (an Err return, or the guard's unlock); [Domain::quiesce] waits for 0.
    users: AtomicU32,
}

// SAFETY: state and buried are accessed only by the holder of word's lock (Guard).
unsafe impl Sync for Domain {}
// SAFETY: as above.
unsafe impl Send for Domain {}

impl Domain {
    /// The device or factory this domain belongs to.
    pub fn handle(&self) -> Handle {
        Handle(self.handle.load(Ordering::Acquire))
    }

    pub fn word(&self) -> LockWord {
        // SeqCst against retire_word's store and quiesce's load (a taker counted in users either
        // reads the moved word or is waited for)
        LockWord(NonNull::new(self.word.load(Ordering::SeqCst)).expect("a domain has a lock word"))
    }

    /// D9N: wait until no lock take still uses the word this domain had before
    /// [Guard::retire_word] (call after the retiring guard dropped, before the old word's memory
    /// can be freed). Bounded: the domain is dead, so every holder unlocks at once.
    pub fn quiesce(&self) {
        while self.users.load(Ordering::SeqCst) != 0 {
            std::thread::yield_now();
        }
    }

    /// Count a lock take in users (retirable domains only); true when counted.
    fn enter(&self) -> bool {
        if self.retirable {
            self.users.fetch_add(1, Ordering::SeqCst);
        }
        self.retirable
    }

    fn leave(&self, counted: bool) {
        if counted {
            self.users.fetch_sub(1, Ordering::Release);
        }
    }

    /// D9N: run f at every lock take of this domain (a native D3D9 device's setter ring drain,
    /// §6f S1), after the off-thread queue catch-up.
    pub fn set_drain(&self, f: CatchUpFn) {
        self.drain.store(f as *mut (), Ordering::Release);
    }

    /// Threads spinning for the lock now (the CS worker yields to them).
    pub fn spinners(&self) -> u32 {
        self.spinners.load(Ordering::Acquire)
    }
}

/// Set in the lock word, beside HELD, while a native thread (the CS worker) holds it.
/// Such a holder never ends a call with a WAKE tail, so a spinner does not set CONTENDED behind it
/// (it would sleep in the wait stub until W2's 100 ms bound): it keeps spinning, yielding, until
/// the worker lets go after its current operation. Never set together with CONTENDED.
pub const NATIVE_HELD: u32 = 4;

/// VMMATE_D3D_CS_PARK=1: set beside [NATIVE_HELD] by a native-side taker that sleeps
/// on the word (os_sync_wait_on_address) instead of spinning; the worker's unlock wakes the word.
/// Only ever set while NATIVE_HELD is (the worker's swap to 0 clears both).
pub const NATIVE_WAIT: u32 = 8;

/// A taker behind [NATIVE_HELD] spins this long (from its first CAS) before it sleeps on the word.
const NATIVE_SPIN: Duration = Duration::from_micros(20);
/// The longest sleep on the word before the taker looks again (a missed wake costs this, never a hang).
const NATIVE_NAP_NS: u64 = 1_000_000;

/// Stats on only: takes that waited behind the worker past their spin budget, the nanoseconds
/// they waited, and how many sleeps on the word they made (ctx::cs prints them).
pub static BEHIND: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Tests: override for [cs_park] (starts true, the shipping default).
#[cfg(test)]
pub static PARK_TEST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Tests that read or change [PARK_TEST] hold this lock, so one test's PARK_TEST=false cannot
/// reach another's assertion.
#[cfg(test)]
pub static PARK_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// VMMATE_D3D_CS_PARK parser: default on, exact `0` off.
pub fn park_from(v: Option<&str>) -> bool {
    v != Some("0")
}

/// VMMATE_D3D_CS_PARK (default on since V989E; `0` off): L1, takers behind the worker
/// sleep on the lock word; L2, the worker's idle park looks at its device once a second instead of
/// every 50 ms.
pub fn cs_park() -> bool {
    #[cfg(test)]
    {
        PARK_TEST.load(Ordering::Relaxed)
    }
    #[cfg(not(test))]
    {
        static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *S.get_or_init(|| park_from(std::env::var("VMMATE_D3D_CS_PARK").ok().as_deref()))
    }
}

/// VMMATE_D3D_CS_SPIN: the CS worker's nap while a guest thread holds d's lock: it sleeps on
/// the word while the word keeps that value, at most ns (nothing wakes it early: a guest unlock
/// wakes only guest waiters, so the nap is a bounded timed wait, not a lost wakeup).
pub fn nap_on_word(d: &'static Domain, ns: u64) {
    let counted = d.enter();
    let word = d.word();
    let w = word.get();
    let cur = w.load(Ordering::Relaxed);
    if cur & lock_word::HELD != 0 {
        word_sync::wait(w, cur, ns);
    }
    d.leave(counted);
}

#[cfg(target_os = "macos")]
mod word_sync {
    use std::ffi::c_void;
    use std::sync::atomic::AtomicU32;

    unsafe extern "C" {
        fn os_sync_wait_on_address_with_timeout(
            addr: *mut c_void,
            value: u64,
            size: usize,
            flags: u32,
            clockid: u32,
            timeout_ns: u64,
        ) -> i32;
        fn os_sync_wake_by_address_all(addr: *mut c_void, size: usize, flags: u32) -> i32;
    }

    /// `OS_CLOCK_MACH_ABSOLUTE_TIME`.
    const CLOCK_MACH_ABSOLUTE: u32 = 32;

    /// Sleeps while *w == expect, at most timeout_ns.
    pub fn wait(w: &AtomicU32, expect: u32, timeout_ns: u64) {
        // SAFETY: a live aligned 32-bit word of this process; a timeout or a changed value returns.
        unsafe {
            os_sync_wait_on_address_with_timeout(
                w.as_ptr().cast(),
                u64::from(expect),
                4,
                0,
                CLOCK_MACH_ABSOLUTE,
                timeout_ns,
            )
        };
    }

    pub fn wake_all(w: &AtomicU32) {
        // SAFETY: a live aligned 32-bit word; ENOENT (nobody sleeping) is fine.
        unsafe { os_sync_wake_by_address_all(w.as_ptr().cast(), 4, 0) };
    }
}

#[cfg(not(target_os = "macos"))]
mod word_sync {
    use std::sync::atomic::AtomicU32;

    pub fn wait(_: &AtomicU32, _: u32, _: u64) {
        std::thread::yield_now();
    }

    pub fn wake_all(_: &AtomicU32) {}
}

/// What every lock take but the worker's runs first (ctx::cs::catch_up).
pub type CatchUpFn = fn(&mut Guard<'_>);

static CATCH_UP: AtomicPtr<()> = AtomicPtr::new(std::ptr::null_mut());

pub fn set_catch_up(f: CatchUpFn) {
    CATCH_UP.store(f as *mut (), Ordering::Release);
}

fn catch_up(g: &mut Guard<'_>) {
    let d = g.domain.drain.load(Ordering::Acquire);
    if g.domain.ext.load(Ordering::Acquire).is_null() {
        run_drain(g, d);
        return;
    }
    let p = CATCH_UP.load(Ordering::Acquire);
    if !p.is_null() {
        // SAFETY: CATCH_UP only ever holds a CatchUpFn (set_catch_up).
        let f: CatchUpFn = unsafe { std::mem::transmute::<*mut (), CatchUpFn>(p) };
        f(g);
    }
    run_drain(g, d);
}

fn run_drain(g: &mut Guard<'_>, d: *mut ()) {
    if !d.is_null() {
        // SAFETY: Domain::drain only ever holds a CatchUpFn (set_drain).
        let f: CatchUpFn = unsafe { std::mem::transmute::<*mut (), CatchUpFn>(d) };
        f(g);
    }
}

/// What [Guard::kill] runs after marking a domain Dead when it has a queue (ctx::cs).
pub type KillFn = fn(&'static Domain);

static KILL_HOOK: AtomicPtr<()> = AtomicPtr::new(std::ptr::null_mut());

/// Register the kill hook called by [Guard::kill] on domains with a queue.
pub fn set_kill_hook(f: KillFn) {
    KILL_HOOK.store(f as *mut (), Ordering::Release);
}

fn run_kill_hook(d: &'static Domain) {
    if d.ext.load(Ordering::Acquire).is_null() {
        return;
    }
    let p = KILL_HOOK.load(Ordering::Acquire);
    if !p.is_null() {
        // SAFETY: KILL_HOOK only ever holds a KillFn (set_kill_hook).
        let f: KillFn = unsafe { std::mem::transmute::<*mut (), KillFn>(p) };
        f(d);
    }
}

/// The lock was held past the spin budget; CONTENDED is set on word, so the holder's unlock wakes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Contended {
    pub word: u64,
}

/// What the lock-free [Table::peek] knows about a live handle. Re-check it under the lock.
#[derive(Clone, Copy)]
pub struct Peek {
    pub kind: Kind,
    pub domain: &'static Domain,
}

impl std::fmt::Debug for Peek {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Peek")
            .field("kind", &self.kind)
            .field("domain", &self.domain.handle())
            .finish()
    }
}

/// The unlock wake. Contract rev 2: a LOCK waiter sleeps in RtlWaitOnAddress on the guest lock
/// word, so only guest code can wake it: the unlocking call ends with a WAKE tail (vmm_w64_wake
/// calls RtlWakeAddressAll(word) and returns the call's eax). The default records the word for the
/// calling thread; the call skeleton takes it with [take_wake] and tails. Tests may replace it.
pub type WakeFn = fn(&AtomicU32);

static WAKE: AtomicPtr<()> = AtomicPtr::new(std::ptr::null_mut());

/// Replace the unlock wake (tests count wakes).
pub fn set_wake(f: WakeFn) {
    WAKE.store(f as *mut (), Ordering::Release);
}

/// A lock word (host address) this thread's call must wake before it returns, through a WAKE
/// tail, once; 0: none.
pub fn take_wake(th: &CallTls) -> u64 {
    let [a, b] = th.pending_wake.get();
    th.pending_wake.set([b, 0]);
    a
}

fn owe_wake(word: u64) {
    let w = &CallTls::here().pending_wake;
    let [a, b] = w.get();
    w.set(match (a, b) {
        _ if a == word || b == word => [a, b],
        (0, _) => [word, b],
        _ => [a, word],
    });
}

pub(crate) fn wake(w: &AtomicU32) {
    let p = WAKE.load(Ordering::Acquire);
    if p.is_null() {
        owe_wake(w.as_ptr() as usize as u64);
    } else {
        // SAFETY: WAKE only ever holds a WakeFn (set_wake).
        let f: WakeFn = unsafe { std::mem::transmute::<*mut (), WakeFn>(p) };
        f(w);
    }
}

struct Alloc {
    /// The next never-used slot.
    next: u32,
    quarantine: VecDeque<u32>,
    live: u32,
}

/// The object table.
pub struct Table {
    chunks: [AtomicPtr<Entry>; CHUNKS],
    alloc: Mutex<Alloc>,
    quarantine: usize,
}

// SAFETY: entry bodies are accessed only under their domain's lock (Guard); the rest is atomic.
unsafe impl Sync for Table {}

/// The process's table.
pub static TABLE: Table = Table::new();

impl Default for Table {
    fn default() -> Table {
        Table::new()
    }
}

impl Table {
    pub const fn new() -> Table {
        Table::with_quarantine(QUARANTINE as usize)
    }

    /// A table whose freed slots wait quarantine frees (tests use small values).
    pub const fn with_quarantine(quarantine: usize) -> Table {
        Table {
            chunks: [const { AtomicPtr::new(std::ptr::null_mut()) }; CHUNKS],
            alloc: Mutex::new(Alloc {
                next: 1,
                quarantine: VecDeque::new(),
                live: 0,
            }),
            quarantine,
        }
    }

    fn entry(&self, slot: u32) -> Option<&Entry> {
        let c = (slot >> CHUNK_BITS) as usize;
        let p = self.chunks.get(c)?.load(Ordering::Acquire);
        if p.is_null() {
            return None;
        }
        // SAFETY: a chunk holds CHUNK entries and is never freed while the table lives.
        Some(unsafe { &*p.add(slot as usize & (CHUNK - 1)) })
    }

    fn entry_or_grow(&self, slot: u32) -> &Entry {
        let c = (slot >> CHUNK_BITS) as usize;
        if self.chunks[c].load(Ordering::Acquire).is_null() {
            let chunk: Box<[Entry]> = (0..CHUNK).map(|_| Entry::new()).collect();
            let p = Box::into_raw(chunk) as *mut Entry;
            // only the allocator (under alloc's mutex) grows, so nobody races this store
            self.chunks[c].store(p, Ordering::Release);
        }
        self.entry(slot).expect("chunk just allocated")
    }

    /// Live objects (all domains).
    pub fn live(&self) -> u32 {
        self.alloc.lock().unwrap_or_else(|e| e.into_inner()).live
    }

    /// Lock-free: the kind and domain of a live handle (validate). None for 0, stale or forged.
    pub fn peek(&self, h: Handle) -> Option<Peek> {
        let e = self.entry(h.slot())?;
        let s = e.state.load(Ordering::Acquire);
        if s & LIVE == 0 || s & GEN_MASK != h.generation() || h.slot() == 0 {
            return None;
        }
        let kind = Kind::from_u8((s >> KIND_SHIFT) as u8)?;
        let d = e.domain.load(Ordering::Acquire);
        // SAFETY: domains are leaked, never freed: a non-null pointer stays valid.
        let domain: &'static Domain = unsafe { d.as_ref()? };
        Some(Peek { kind, domain })
    }

    /// Lock-free: the handle behind a guest interface pointer, read through guest. The face must
    /// carry NATIVE, name a live handle, and be one of that object's own faces (a forged face or a
    /// copy of a real one elsewhere gives None). Re-check under the lock with [Objs::get].
    pub fn resolve(&self, guest: &impl Guest, face: u32) -> Option<(Handle, Peek)> {
        if face == 0 || !face.is_multiple_of(4) {
            return None;
        }
        let [_vtbl, _count, handle, kind] = guest.read_words::<4>(face).ok()?;
        if kind & face_flags::NATIVE == 0 || kind & face_flags::DEAD != 0 {
            return None;
        }
        let h = Handle(handle);
        let p = self.peek(h)?;
        let e = self.entry(h.slot())?;
        let faces = Faces {
            first: e.first_face.load(Ordering::Acquire),
            n: e.nfaces.load(Ordering::Acquire),
            count: 0,
        };
        faces.has(face).then_some((h, p))
    }

    /// Create a lock domain (a device or a factory) and its object. Returns the handle and the
    /// domain, locked. None when the table is full.
    pub fn create_domain(
        &self,
        word: LockWord,
        kind: Kind,
        state: DomainState,
        obj: Obj,
        faces: Faces,
    ) -> Option<(Handle, Guard<'_>)> {
        assert!(kind.is_domain(), "{kind:?} is not a domain");
        let d: &'static Domain = Box::leak(Box::new(Domain {
            word: AtomicPtr::new(word.0.as_ptr()),
            handle: AtomicU32::new(0),
            state: UnsafeCell::new(state),
            buried: UnsafeCell::new(Vec::new()),
            ext: AtomicPtr::new(std::ptr::null_mut()),
            spinners: AtomicU32::new(0),
            drain: AtomicPtr::new(std::ptr::null_mut()),
            retirable: kind == Kind::Device9,
            users: AtomicU32::new(0),
        }));
        let mut g = self.lock(d);
        let h = g.objs().alloc(kind, obj, faces)?;
        d.handle.store(h.0, Ordering::Release);
        Some((h, g))
    }

    /// Take a domain's lock: CAS, then spin up to spin; past it set CONTENDED and return Err (the
    /// caller tails to the wait stub; the holder's unlock wakes the word).
    /// A take that finds the device's off-thread queue non-empty replays it first, so the
    /// caller sees every call the immediate context made before.
    pub fn try_lock(&self, d: &'static Domain, spin: Duration) -> Result<Guard<'_>, Contended> {
        let mut g = self.try_lock_raw(d, spin)?;
        catch_up(&mut g);
        Ok(g)
    }

    /// For the CS worker: the lock if it is free right now, marked [NATIVE_HELD]; no catch-up.
    pub fn try_lock_native(&self, d: &'static Domain) -> Option<Guard<'_>> {
        let counted = d.enter();
        let word = d.word();
        let took = word.get().load(Ordering::Relaxed) == 0
            && word
                .get()
                .compare_exchange(
                    0,
                    lock_word::HELD | NATIVE_HELD,
                    Ordering::Acquire,
                    Ordering::Relaxed,
                )
                .is_ok();
        if !took {
            d.leave(counted);
            return None;
        }
        Some(Guard::new(self, d, word, counted))
    }

    fn try_lock_raw(&self, d: &'static Domain, spin: Duration) -> Result<Guard<'_>, Contended> {
        let counted = d.enter();
        let word = d.word();
        let r = self.take_word(d, word, counted, spin);
        if r.is_err() {
            d.leave(counted);
        }
        r
    }

    fn take_word(
        &self,
        d: &'static Domain,
        word: LockWord,
        counted: bool,
        spin: Duration,
    ) -> Result<Guard<'_>, Contended> {
        let w = word.get();
        if w.compare_exchange(0, lock_word::HELD, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            return Ok(Guard::new(self, d, word, counted));
        }
        struct Spinning(&'static AtomicU32);
        impl Drop for Spinning {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        d.spinners.fetch_add(1, Ordering::AcqRel);
        let _spinning = Spinning(&d.spinners);
        let start = Instant::now();
        let mut native_spins = 0u32;
        let mut behind: Option<Instant> = None;
        let mut naps = 0u64;
        let tally = |behind: Option<Instant>, naps: u64| {
            if let Some(t0) = behind
                && crate::ctx::cs::stats_on()
            {
                BEHIND[0].fetch_add(1, Ordering::Relaxed);
                BEHIND[1].fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                BEHIND[2].fetch_add(naps, Ordering::Relaxed);
            }
        };
        loop {
            std::hint::spin_loop();
            let cur = w.load(Ordering::Relaxed);
            if cur & lock_word::HELD == 0 {
                if w.compare_exchange(cur, lock_word::HELD, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
                {
                    tally(behind, naps);
                    return Ok(Guard::new(self, d, word, counted));
                }
                continue;
            }
            if start.elapsed() < spin {
                continue;
            }
            if cur & NATIVE_HELD != 0 {
                behind.get_or_insert_with(Instant::now);
                if cs_park() && start.elapsed() >= NATIVE_SPIN {
                    let sleep_on = cur | NATIVE_WAIT;
                    if cur & NATIVE_WAIT != 0
                        || w.compare_exchange(cur, sleep_on, Ordering::Relaxed, Ordering::Relaxed)
                            .is_ok()
                    {
                        naps += 1;
                        word_sync::wait(w, sleep_on, NATIVE_NAP_NS);
                    }
                    continue;
                }
                native_spins = native_spins.wrapping_add(1);
                if native_spins.is_multiple_of(64) {
                    std::thread::yield_now();
                }
                continue;
            }
            if cur & lock_word::CONTENDED != 0
                || w.compare_exchange(
                    cur,
                    cur | lock_word::CONTENDED,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                tally(behind, naps);
                return Err(Contended { word: word.addr() });
            }
        }
    }

    /// Take a domain's lock, yielding while it is held (tests and paths outside T1).
    pub fn lock(&self, d: &'static Domain) -> Guard<'_> {
        loop {
            if let Ok(g) = self.try_lock(d, Duration::from_micros(2)) {
                return g;
            }
            std::thread::yield_now();
        }
    }
}

impl Drop for Table {
    fn drop(&mut self) {
        for c in &self.chunks {
            let p = c.swap(std::ptr::null_mut(), Ordering::AcqRel);
            if !p.is_null() {
                // SAFETY: p came from Box::into_raw of a CHUNK-entry boxed slice (entry_or_grow).
                drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(p, CHUNK)) });
            }
        }
    }
}

/// A held domain lock. Unlocks on drop (waking the word when CONTENDED was set).
pub struct Guard<'t> {
    table: &'t Table,
    domain: &'static Domain,
    /// The word this guard took (the domain's word may move meanwhile: [Guard::retire_word]).
    word: LockWord,
    /// Counted in the domain's users ([Domain::quiesce]) until the unlock.
    counted: bool,
    _not_send: PhantomData<*const ()>,
}

impl<'t> Guard<'t> {
    fn new(table: &'t Table, domain: &'static Domain, word: LockWord, counted: bool) -> Guard<'t> {
        Guard {
            table,
            domain,
            word,
            counted,
            _not_send: PhantomData,
        }
    }

    /// D9N: point a dead domain at another lock word (a slab cell that lives for the process)
    /// before the guest memory of its own word is freed, so a stale handle's lock take never
    /// touches freed memory. This guard still unlocks the word it took; the old word's memory may
    /// be freed only after this guard dropped and [Domain::quiesce] returned. Only after
    /// [Guard::kill], on a retirable (D3D9 device) domain.
    pub fn retire_word(&mut self, to: LockWord) {
        debug_assert!(matches!(self.state(), DomainState::Dead));
        debug_assert!(self.domain.retirable);
        self.domain.word.store(to.0.as_ptr(), Ordering::SeqCst);
    }

    pub fn domain(&self) -> &'static Domain {
        self.domain
    }

    /// The device or factory whose lock this is.
    pub fn handle(&self) -> Handle {
        self.domain.handle()
    }

    pub fn state(&mut self) -> &mut DomainState {
        self.split().0
    }

    /// The device state, None for a factory or a destroyed device.
    pub fn device(&mut self) -> Option<&mut DeviceState> {
        match self.state() {
            DomainState::Device(d) => Some(d),
            _ => None,
        }
    }

    /// D9N: the native Direct3D 9 device state, None for any other domain or a destroyed device.
    pub fn device9(&mut self) -> Option<&mut crate::d9dev::Dev9> {
        match self.state() {
            DomainState::Device9(d) => Some(d),
            _ => None,
        }
    }

    pub fn factory(&mut self) -> Option<&mut FactoryState> {
        match self.state() {
            DomainState::Factory(f) => Some(f),
            _ => None,
        }
    }

    /// Drop the domain's state (its device or factory is destroyed): later lock holders see Dead.
    pub fn kill(&mut self) -> DomainState {
        let old = std::mem::replace(self.state(), DomainState::Dead);
        run_kill_hook(self.domain);
        old
    }

    pub fn objs(&mut self) -> Objs<'_> {
        self.split().1
    }

    /// The domain's state and its objects, borrowed apart.
    pub fn split(&mut self) -> (&mut DomainState, Objs<'_>) {
        // SAFETY: this guard holds the domain's lock, so nothing else touches its state; the
        // returned borrow ends before the guard drops.
        let st = unsafe { &mut *self.domain.state.get() };
        (
            st,
            Objs {
                table: self.table,
                domain: self.domain,
                _guard: PhantomData,
            },
        )
    }
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        let w = self.word.get();
        let old = w.swap(0, Ordering::Release);
        if old & lock_word::CONTENDED != 0 {
            wake(w);
        }
        if old & NATIVE_WAIT != 0 {
            word_sync::wake_all(w);
        }
        self.domain.leave(self.counted);
    }
}

/// The objects of one locked domain.
pub struct Objs<'g> {
    table: &'g Table,
    domain: &'static Domain,
    _guard: PhantomData<&'g mut ()>,
}

impl Objs<'_> {
    /// The entry of h when it is live and in this domain (the V1 re-check under the lock).
    fn mine(&self, h: Handle) -> Option<(&Entry, Kind)> {
        if h.slot() == 0 {
            return None;
        }
        let e = self.table.entry(h.slot())?;
        let s = e.state.load(Ordering::Acquire);
        if s & LIVE == 0 || s & GEN_MASK != h.generation() {
            return None;
        }
        if !std::ptr::eq(e.domain.load(Ordering::Acquire), self.domain) {
            return None;
        }
        Some((e, Kind::from_u8((s >> KIND_SHIFT) as u8)?))
    }

    pub fn kind(&self, h: Handle) -> Option<Kind> {
        self.mine(h).map(|(_, k)| k)
    }

    /// The device or factory whose lock this is.
    pub fn domain_handle(&self) -> Handle {
        self.domain.handle()
    }

    /// h's record, if h is live, in this domain and (when given) of kind.
    pub fn body(&self, h: Handle) -> Option<(Kind, &Body)> {
        let (e, k) = self.mine(h)?;
        // SAFETY: live entries of this domain are only touched under its lock, which we hold;
        // the shared borrow is tied to &self, so no get_mut can overlap it.
        let b = unsafe { (*e.body.get()).as_ref()? };
        Some((k, b))
    }

    pub fn body_mut(&mut self, h: Handle) -> Option<(Kind, &mut Body)> {
        let (e, k) = self.mine(h)?;
        // SAFETY: as in body, and &mut self makes this the only borrow.
        let b = unsafe { (*e.body.get()).as_mut()? };
        Some((k, b))
    }

    /// h's payload when h is live, in this domain and of kind.
    pub fn get(&self, h: Handle, kind: Kind) -> Option<&Obj> {
        self.body(h)
            .filter(|(k, _)| *k == kind)
            .map(|(_, b)| &b.obj)
    }

    pub fn get_mut(&mut self, h: Handle, kind: Kind) -> Option<&mut Obj> {
        self.body_mut(h)
            .filter(|(k, _)| *k == kind)
            .map(|(_, b)| &mut b.obj)
    }

    /// Add an internal hold. False for a dead or foreign handle.
    pub fn hold(&mut self, h: Handle) -> bool {
        match self.body_mut(h) {
            Some((_, b)) => {
                b.holds = b.holds.saturating_add(1);
                true
            }
            None => false,
        }
    }

    /// Keep the faces of an object freed without a guest at hand (the contexts' destroy hook); the
    /// next device path that has one gives them to the slab ([Objs::take_buried]).
    pub fn bury(&mut self, f: Faces) {
        // SAFETY: this Objs comes from a Guard holding the domain's lock.
        unsafe { (*self.domain.buried.get()).push(f) }
    }

    pub fn take_buried(&mut self) -> Vec<Faces> {
        // SAFETY: as in bury.
        unsafe { std::mem::take(&mut *self.domain.buried.get()) }
    }

    /// Drop an internal hold; the holds left, None for a dead or foreign handle. The caller
    /// destroys the object when this and [Objs::public] are both 0.
    pub fn unhold(&mut self, h: Handle) -> Option<u32> {
        let (_, b) = self.body_mut(h)?;
        b.holds = b.holds.saturating_sub(1);
        Some(b.holds)
    }

    /// Whether nothing keeps h any more: no hold, no public count, and the crossing that took the
    /// public count to 0 has run (dom_ref is clear). While that crossing is pending it is the one
    /// that destroys h, after replaying the calls queued before it, which may hold h again.
    pub fn unused(&self, h: Handle) -> bool {
        self.body(h)
            .is_some_and(|(_, b)| b.holds == 0 && !b.dom_ref)
            && self.public(h).unwrap_or(0) == 0
    }

    /// Takes back the count [Objs::alloc]'s caller made h with, for an object that stays internal:
    /// h's public count and its one count on its device or factory dom.
    pub fn keep_internal(&mut self, h: Handle, dom: Handle) {
        if self.release(h) == Some(0)
            && let Some((_, b)) = self.body_mut(h)
        {
            b.dom_ref = false;
        }
        self.release(dom);
    }

    fn count_word(&self, h: Handle) -> Option<&AtomicU32> {
        let (_, b) = self.body(h)?;
        if b.faces.count == 0 {
            return None;
        }
        // SAFETY: the slab handed out this 4-byte aligned count word for h (Faces::count) and keeps
        // it committed while h lives; it is only accessed atomically (the thunks use lock xadd).
        Some(unsafe { &*(b.faces.count as usize as *const AtomicU32) })
    }

    /// The guest address of h's face that answers the interface vtable (a VTABLES index); None
    /// when h is dead, foreign or does not answer it. Hand it out with [Objs::add_ref].
    pub fn face(&self, h: Handle, vtable: u16) -> Option<u32> {
        let (k, b) = self.body(h)?;
        b.faces.face(crate::faces::face_for(k, vtable)?)
    }

    /// The public count (the slab's count word).
    pub fn public(&self, h: Handle) -> Option<u32> {
        self.count_word(h).map(|w| w.load(Ordering::Acquire))
    }

    /// A native AddRef on the public count (a Get* or QueryInterface handing out a face); may
    /// raise it from 0, which is why it runs under the lock. Returns the new count.
    pub fn add_ref(&mut self, h: Handle) -> Option<u32> {
        self.count_word(h)
            .map(|w| w.fetch_add(1, Ordering::AcqRel).wrapping_add(1))
    }

    /// A native Release of the public count. Returns the new count; the caller destroys at 0 with
    /// no holds.
    pub fn release(&mut self, h: Handle) -> Option<u32> {
        let w = self.count_word(h)?;
        let mut cur = w.load(Ordering::Acquire);
        loop {
            if cur == 0 {
                return Some(0);
            }
            match w.compare_exchange(cur, cur - 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Some(cur - 1),
                Err(c) => cur = c,
            }
        }
    }

    /// A new object in this domain. None when the table is full (E_OUTOFMEMORY).
    pub fn alloc(&mut self, kind: Kind, obj: Obj, faces: Faces) -> Option<Handle> {
        let t = self.table;
        let mut a = t.alloc.lock().unwrap_or_else(|e| e.into_inner());
        let (slot, generation) = if a.quarantine.len() > t.quarantine {
            let slot = a.quarantine.pop_front()?;
            let old = t.entry(slot)?.state.load(Ordering::Acquire);
            (slot, (old & GEN_MASK).wrapping_add(1) & GEN_MASK)
        } else if a.next < SLOTS {
            a.next += 1;
            (a.next - 1, 0)
        } else {
            return None;
        };
        a.live += 1;
        let e = t.entry_or_grow(slot);
        drop(a);
        // SAFETY: the slot is not LIVE (fresh or quarantined), so no reader dereferences its body
        // (every body access first sees LIVE with this generation, stored below with Release).
        unsafe {
            *e.body.get() = Some(Body {
                obj,
                holds: 0,
                private: Private::default(),
                faces,
                dom_ref: true,
            });
        }
        e.domain.store(
            self.domain as *const Domain as *mut Domain,
            Ordering::Release,
        );
        e.first_face.store(faces.first, Ordering::Release);
        e.nfaces.store(faces.n, Ordering::Release);
        e.state
            .store(state_word(generation, kind), Ordering::Release);
        Some(Handle::new(slot, generation))
    }

    /// Free h: its slot goes into quarantine; returns its record (the caller releases what it
    /// held). None for a dead or foreign handle. Freeing the domain's own object (the device or
    /// factory) is the destroy's last step; then [Guard::kill] drops the domain's state.
    pub fn free(&mut self, h: Handle) -> Option<Body> {
        let (e, kind) = self.mine(h)?;
        e.state.store(
            h.generation() | (kind as u32) << KIND_SHIFT,
            Ordering::Release,
        );
        e.first_face.store(0, Ordering::Release);
        e.nfaces.store(0, Ordering::Release);
        // SAFETY: LIVE is clear now, so no other lock holder can reach the body, and this domain's
        // lock is held.
        let body = unsafe { (*e.body.get()).take() };
        let mut a = self.table.alloc.lock().unwrap_or_else(|e| e.into_inner());
        a.live -= 1;
        a.quarantine.push_back(h.slot());
        body
    }

    /// Every live handle of this domain (destroy order walks it). O(slots used).
    pub fn handles(&self) -> Vec<(Handle, Kind)> {
        let next = self
            .table
            .alloc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next;
        (1..next)
            .filter_map(|slot| {
                let e = self.table.entry(slot)?;
                let s = e.state.load(Ordering::Acquire);
                let h = Handle::new(slot, s & GEN_MASK);
                self.mine(h).map(|(_, k)| (h, k))
            })
            .collect()
    }
}

#[cfg(test)]
#[path = "table_tests.rs"]
mod tests;
