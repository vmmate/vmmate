// SPDX-License-Identifier: LGPL-2.1-or-later
//! The C ABI winevulkan.dll's glue calls (glue/vmmate_vkrec.h).

use crate::arena::Alloc;
use crate::rec::{Host, Log, Mode, NowMs, Recorder, UnixCall, table_ok};
use core::cell::UnsafeCell;
use core::ffi::{CStr, c_char, c_void};
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicI32, AtomicU8, Ordering};

/// C: `struct vmmate_vkrec_host`.
#[repr(C)]
pub struct CHost {
    pub alloc: unsafe extern "C" fn(usize) -> *mut c_void,
    pub free: unsafe extern "C" fn(*mut c_void),
    pub unix_call: UnixCall,
    pub log: Option<Log>,
    pub now_ms: Option<NowMs>,
    pub state_offset: u64,
    pub pool_list_offset: u64,
    pub pool_link_offset: u64,
    pub replay_id: u32,
    pub unix_count: u32,
}

/// Non-zero once `VMMATE_VK_BATCH` turned the recorder on (the glue's macro tests it).
#[unsafe(no_mangle)]
pub static vmmate_vkrec_on: AtomicI32 = AtomicI32::new(0);

struct Global {
    state: AtomicU8,
    rec: UnsafeCell<MaybeUninit<Recorder>>,
}

// SAFETY: rec is written once, before state reaches READY (release), and only read after (acquire).
unsafe impl Sync for Global {}

const READY: u8 = 2;
static REC: Global = Global {
    state: AtomicU8::new(0),
    rec: UnsafeCell::new(MaybeUninit::uninit()),
};

/// Reads the switch's value and sets the recorder up; once per process (winevulkan's DllMain).
/// Returns the mode (0 off, 1 count, 2 batch).
///
/// # Safety
/// `host` is valid; `value` is null (unset) or a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_vkrec_configure(
    host: *const CHost,
    value: *const c_char,
    bstats: i32,
) -> i32 {
    if host.is_null()
        || REC
            .state
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
    {
        return 0;
    }
    // SAFETY: valid (caller).
    let h = unsafe { &*host };
    // SAFETY: NUL-terminated (caller).
    let v = (!value.is_null()).then(|| unsafe { CStr::from_ptr(value) }.to_bytes());
    let mut mode = Mode::parse(v);
    if mode != Mode::Off && !table_ok(h.replay_id, h.unix_count) {
        if let Some(log) = h.log {
            // SAFETY: a NUL-terminated line.
            unsafe {
                log(c"vkrec: Wine's unix call table does not match the recorder's; off".as_ptr())
            };
        }
        mode = Mode::Off;
    }
    let host = Host {
        alloc: Alloc {
            alloc: h.alloc,
            free: h.free,
        },
        unix_call: h.unix_call,
        log: h.log,
        now_ms: h.now_ms,
        state_off: h.state_offset as usize,
        pool_list_off: h.pool_list_offset as usize,
        pool_link_off: h.pool_link_offset as usize,
        replay_id: h.replay_id,
    };
    // SAFETY: state 1 is held by this call alone; nothing reads rec before READY.
    unsafe { (*REC.rec.get()).write(Recorder::new(host, mode, bstats != 0)) };
    REC.state.store(READY, Ordering::Release);
    vmmate_vkrec_on.store((mode != Mode::Off) as i32, Ordering::Release);
    mode as i32
}

/// The glue's `UNIX_CALL` with the recorder on.
///
/// # Safety
/// `params` is winevulkan's params struct for unix call `code`; called only once
/// [`vmmate_vkrec_configure`] turned the recorder on.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_vkrec_call(code: u32, params: *mut c_void) -> u32 {
    if REC.state.load(Ordering::Acquire) != READY {
        // not configured: the glue never calls before, so this is a bug; refuse the call
        return 0xC000_0001;
    }
    // SAFETY: READY: rec is initialised and never written again.
    let rec = unsafe { (*REC.rec.get()).assume_init_ref() };
    // SAFETY: as for Recorder::call.
    unsafe { rec.call(code, params) }
}
