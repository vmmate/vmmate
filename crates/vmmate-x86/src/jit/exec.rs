//! Execute permission of guest code pages (DEP / NX, PAGE_GUARD and ATL thunk emulation on
//! instruction fetch).
//!
//! x86 hardware faults when it fetches from a page that is not executable (with DEP on) or is a
//! guard page. The emulator reads guest code as data, so before it translates from a 4 KiB guest
//! page for the first time it asks Wine about that page (`NtQueryVirtualMemory`, and
//! `NtQueryInformationProcess(ProcessExecuteFlags)` from the engine's ntdll.so). Pages that may
//! run are remembered in a small lock-free table. They are forgotten when translations of their
//! range are invalidated: protection changes, frees and unmaps notify the emulator. The query runs
//! outside the translation-cache lock because it takes Wine's own locks; a thread inside Wine's
//! virtual-memory lock may be waiting for ours to flush.
//!
//! The rules follow Windows, as kernel32:virtual's test_atl_thunk_emulation and
//! test_execute_fault_with_guard check them:
//! - Executing a guard page clears the guard and raises STATUS_GUARD_PAGE_VIOLATION with
//!   ExceptionInformation[0] = 8 (execute).
//! - Executing a committed page without execute rights raises STATUS_ACCESS_VIOLATION (8, the
//!   address) when DEP is on, and runs normally when DEP is off.
//! - With DEP on and ATL thunk emulation allowed (i386), the five ATL thunk shapes run anyway,
//!   without an exception.
//!
//! `VMMATE_X86_NX=0` switches the checks off.

use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};

/// The verdict for a page: it may run (executable, or DEP is off).
pub const OK: u32 = 0;
/// Not executable with DEP on (ATL thunk emulation off), or no access at all: an access
/// violation (execute) at the fetch.
pub const NO_EXEC: u32 = 1;
/// A guard page; the guard is now cleared: STATUS_GUARD_PAGE_VIOLATION at the fetch.
pub const GUARD: u32 = 2;
/// Not committed, or no answer: decide by readability (unreadable code faults as before).
pub const UNKNOWN: u32 = 3;
/// Not executable, DEP on, ATL thunk emulation allowed (i386 only): an ATL thunk at the fetch
/// runs; anything else is an access violation.
pub const NO_EXEC_ATL: u32 = 4;

static ENABLED: AtomicBool = AtomicBool::new(false);
/// `VMMATE_X86_NX_TRACE`: log every verdict that is not OK (with Wine's answer).
static TRACE: AtomicBool = AtomicBool::new(false);
/// Pages asked about, and the verdicts that stopped a fetch (`VMMATE_X86_STATS`).
pub static QUERIES: AtomicU64 = AtomicU64::new(0);
pub static REFUSED: AtomicU64 = AtomicU64::new(0);
static QVM: AtomicPtr<libc::c_void> = AtomicPtr::new(std::ptr::null_mut());
static QIP: AtomicPtr<libc::c_void> = AtomicPtr::new(std::ptr::null_mut());
static PVM: AtomicPtr<libc::c_void> = AtomicPtr::new(std::ptr::null_mut());

/// A lossy lock-free set of 4 KiB pages (16,384 direct-mapped slots, 64 MiB of code; a
/// collision evicts): "known" pages, forgotten when translations of their range are invalidated.
/// (4,096 slots held 16 MiB: a program with half a gigabyte of code evicted its own pages.)
pub struct PageSet([AtomicU64; SLOTS]);

const SLOTS: usize = 16384;

impl PageSet {
    pub const fn new() -> Self {
        PageSet([const { AtomicU64::new(0) }; SLOTS])
    }

    fn slot(page: u64) -> usize {
        ((page ^ (page >> 12)) as usize) % SLOTS
    }

    #[inline]
    pub fn contains(&self, page: u64) -> bool {
        self.0[Self::slot(page)].load(Ordering::Acquire) == page << 1 | 1
    }

    pub fn insert(&self, page: u64) {
        self.0[Self::slot(page)].store(page << 1 | 1, Ordering::Release);
    }

    /// Forget the pages of `[addr, addr+len)`.
    pub fn forget(&self, addr: u64, len: u64) {
        if len == 0 {
            return;
        }
        let (lo, hi) = (addr >> 12, addr.saturating_add(len - 1) >> 12);
        if hi - lo < SLOTS as u64 {
            for page in lo..=hi {
                let s = &self.0[Self::slot(page)];
                if s.load(Ordering::Relaxed) == page << 1 | 1 {
                    s.store(0, Ordering::Release);
                }
            }
        } else {
            for s in self.0.iter() {
                let v = s.load(Ordering::Relaxed);
                if v != 0 && (lo..=hi).contains(&(v >> 1)) {
                    s.store(0, Ordering::Release);
                }
            }
        }
    }
}

impl Default for PageSet {
    fn default() -> Self {
        Self::new()
    }
}

static PAGES: PageSet = PageSet::new();
/// Those of [`PAGES`] in a mapped image, as Wine answered ([`image`]).
static IMAGES: PageSet = PageSet::new();

/// Turn the checks on (process init, with Wine's fault hook): find the ntdll.so system calls.
pub fn enable() {
    if std::env::var("VMMATE_X86_NX").as_deref() == Ok("0") {
        return;
    }
    let q = super::smc::ntdll_sym(c"NtQueryVirtualMemory");
    let i = super::smc::ntdll_sym(c"NtQueryInformationProcess");
    let p = super::smc::ntdll_sym(c"NtProtectVirtualMemory");
    if q.is_null() || i.is_null() || p.is_null() {
        return;
    }
    TRACE.store(
        std::env::var_os("VMMATE_X86_NX_TRACE").is_some(),
        Ordering::Relaxed,
    );
    QVM.store(q, Ordering::Release);
    QIP.store(i, Ordering::Release);
    PVM.store(p, Ordering::Release);
    ENABLED.store(true, Ordering::Release);
}

/// Tests: the checks on without Wine (every page a guest runs must be [`allow`]ed first: an
/// unverified one would be asked about), or off again.
#[cfg(feature = "test-hooks")]
pub fn test_set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Release);
}

/// Whether execute permissions are checked (`VMMATE_X86_STATS`).
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Whether code on the 4 KiB page of `addr` may be translated without asking.
#[inline]
pub fn verified(addr: u64) -> bool {
    if !ENABLED.load(Ordering::Relaxed) {
        return true;
    }
    PAGES.contains(addr >> 12)
}

/// Whether the verified page of `addr` belongs to a mapped image, without looking for a header;
/// None when nobody was asked (the checks are off, or a test turned them on).
pub fn image(addr: u64) -> Option<bool> {
    (ENABLED.load(Ordering::Relaxed) && !QVM.load(Ordering::Acquire).is_null())
        .then(|| IMAGES.contains(addr >> 12))
}

/// Remember the page of `addr` as runnable.
pub fn allow(addr: u64) {
    PAGES.insert(addr >> 12);
}

/// Ask Wine about the page of `addr`, outside the translation lock. Remembers the page when it
/// may run.
pub fn verify(addr: u64) -> u32 {
    if !ENABLED.load(Ordering::Relaxed) {
        return OK;
    }
    // (tests turn the checks on without Wine: nothing to ask)
    if QVM.load(Ordering::Acquire).is_null() {
        return UNKNOWN;
    }
    let v = query(addr & !0xfff);
    QUERIES.fetch_add(1, Ordering::Relaxed);
    match v {
        OK => allow(addr),
        UNKNOWN => {}
        _ => {
            REFUSED.fetch_add(1, Ordering::Relaxed);
        }
    }
    v
}

/// Translations of `[addr, addr+len)` are being dropped (the pages' protection may have
/// changed): ask again next time.
pub fn forget(addr: u64, len: u64) {
    if ENABLED.load(Ordering::Relaxed) {
        PAGES.forget(addr, len);
        IMAGES.forget(addr, len);
    }
}

/// `MEMORY_BASIC_INFORMATION` (64-bit layout; ntdll.so's own).
#[repr(C)]
#[derive(Default)]
struct Mbi {
    base: u64,
    alloc_base: u64,
    alloc_protect: u32,
    partition: u16,
    _pad: u16,
    size: u64,
    state: u32,
    protect: u32,
    kind: u32,
    _pad2: u32,
}

const CURRENT_PROCESS: isize = -1;
const MEM_COMMIT: u32 = 0x1000;
const MEM_IMAGE: u32 = 0x0100_0000;
const PAGE_NOACCESS: u32 = 0x01;
const PAGE_GUARD: u32 = 0x100;
const PAGE_EXECUTE_ANY: u32 = 0xf0;
const PROCESS_EXECUTE_FLAGS: u32 = 34;
const MEM_EXECUTE_OPTION_DISABLE: u32 = 0x1;
const MEM_EXECUTE_OPTION_DISABLE_THUNK_EMULATION: u32 = 0x4;

fn query(page: u64) -> u32 {
    type Qvm = unsafe extern "C" fn(isize, u64, u32, *mut Mbi, usize, *mut usize) -> i32;
    type Qip = unsafe extern "C" fn(isize, u32, *mut u32, u32, *mut u32) -> i32;
    type Pvm = unsafe extern "C" fn(isize, *mut u64, *mut usize, u32, *mut u32) -> i32;
    // SAFETY: ntdll.so's exports with Wine's (C ABI) signatures, resolved in enable().
    unsafe {
        let qvm: Qvm = std::mem::transmute(QVM.load(Ordering::Acquire));
        let qip: Qip = std::mem::transmute(QIP.load(Ordering::Acquire));
        let pvm: Pvm = std::mem::transmute(PVM.load(Ordering::Acquire));
        let mut m = Mbi::default();
        let st = qvm(
            CURRENT_PROCESS,
            page,
            0, // MemoryBasicInformation
            &mut m,
            std::mem::size_of::<Mbi>(),
            std::ptr::null_mut(),
        );
        if TRACE.load(Ordering::Relaxed)
            && (st != 0
                || m.state != MEM_COMMIT
                || m.protect & 0x1f0 != 0x10 && m.protect & 0xf0 == 0)
        {
            eprintln!(
                "vmmate-x86: nx query {page:#x}: status {st:#x} base {:#x} size {:#x} state {:#x} protect {:#x} alloc protect {:#x}",
                m.base, m.size, m.state, m.protect, m.alloc_protect
            );
        }
        if st != 0 || m.state != MEM_COMMIT {
            return UNKNOWN;
        }
        if m.protect & PAGE_GUARD != 0 {
            // a fetch from a guard page consumes the guard (as a read or write does)
            let (mut a, mut n, mut old) = (page, 0x1000usize, 0u32);
            if pvm(
                CURRENT_PROCESS,
                &mut a,
                &mut n,
                m.protect & !PAGE_GUARD,
                &mut old,
            ) != 0
            {
                return UNKNOWN;
            }
            return GUARD;
        }
        if m.protect & PAGE_EXECUTE_ANY != 0 {
            if m.kind == MEM_IMAGE {
                IMAGES.insert(page >> 12);
            } else {
                IMAGES.forget(page, 1);
            }
            return OK;
        }
        if m.protect & 0xff == PAGE_NOACCESS {
            // committed but inaccessible: a fault even where the host page around it is
            // readable (4 KiB guest pages on a 16 KiB host)
            return NO_EXEC;
        }
        let mut flags = MEM_EXECUTE_OPTION_DISABLE;
        if qip(
            CURRENT_PROCESS,
            PROCESS_EXECUTE_FLAGS,
            &mut flags,
            4,
            std::ptr::null_mut(),
        ) != 0
        {
            flags = MEM_EXECUTE_OPTION_DISABLE;
        }
        if flags & MEM_EXECUTE_OPTION_DISABLE == 0 {
            OK
        } else if flags & MEM_EXECUTE_OPTION_DISABLE_THUNK_EMULATION == 0 {
            NO_EXEC_ATL
        } else {
            NO_EXEC
        }
    }
}

/// The number of instructions of the ATL thunk at `rip` (i386), if there is one. The shapes are
/// the ones Windows' ATL thunk emulation recognises:
/// 1. `mov dword [esp+4], imm32; jmp rel32`
/// 2. `mov ecx, imm32; jmp rel32`
/// 3. `mov edx, imm32; mov ecx, imm32; jmp ecx`
/// 4. `mov ecx, imm32; mov eax, imm32; jmp eax`
/// 5. `pop ecx; pop eax; push ecx; jmp [eax+4]`
///
/// The caller runs them in the interpreter.
pub fn atl_thunk(rip: u64) -> Option<u32> {
    if !super::code_readable(rip) {
        return None;
    }
    let b = super::xcopy::read::<13>(rip)?;
    let t1 = b[..4] == [0xc7, 0x44, 0x24, 0x04] && b[8] == 0xe9;
    let t2 = b[0] == 0xb9 && b[5] == 0xe9;
    let t3 = b[0] == 0xba && b[5] == 0xb9 && b[10..12] == [0xff, 0xe1];
    let t4 = b[0] == 0xb9 && b[5] == 0xb8 && b[10..12] == [0xff, 0xe0];
    if t1 || t2 {
        Some(2)
    } else if t3 || t4 {
        Some(3)
    } else if b[..6] == [0x59, 0x58, 0x51, 0xff, 0x60, 0x04] {
        Some(4)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atl_shapes() {
        let t1 = [
            0xC7u8, 0x44, 0x24, 0x04, 0x44, 0x33, 0x22, 0x11, 0xE9, 0, 0, 0, 0, 0, 0, 0,
        ];
        let t2 = [
            0xB9u8, 0x44, 0x33, 0x22, 0x11, 0xE9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        let t3 = [
            0xBAu8, 0x44, 0x33, 0x22, 0x11, 0xB9, 0, 0, 0, 0, 0xFF, 0xE1, 0, 0, 0, 0,
        ];
        let t4 = [
            0xB9u8, 0x44, 0x33, 0x22, 0x11, 0xB8, 0, 0, 0, 0, 0xFF, 0xE0, 0, 0, 0, 0,
        ];
        let t5 = [
            0x59u8, 0x58, 0x51, 0xFF, 0x60, 0x04, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        let jmp = [0xE9u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(atl_thunk(t1.as_ptr() as u64), Some(2));
        assert_eq!(atl_thunk(t2.as_ptr() as u64), Some(2));
        assert_eq!(atl_thunk(t3.as_ptr() as u64), Some(3));
        assert_eq!(atl_thunk(t4.as_ptr() as u64), Some(3));
        assert_eq!(atl_thunk(t5.as_ptr() as u64), Some(4));
        assert_eq!(atl_thunk(jmp.as_ptr() as u64), None);
    }
}
