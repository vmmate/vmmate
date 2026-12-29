// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! MMCSS audio threads join the output device's audio workgroup (FUNDAMENTALS-FIXES G29).
//!
//! A Windows thread that asks MMCSS for "Pro Audio" or "Audio" gets the Mach time-constraint policy
//! ([`crate::mmcss`]). On Apple Silicon that alone does not tell the scheduler which deadline the
//! thread works for: CoreAudio's own I/O thread runs in the device's `os_workgroup`, and Apple asks
//! real-time threads that produce audio for that device to join it, so the performance controller
//! sizes cores and clocks for the whole cycle (WWDC20 "Meet Audio Workgroups"). A translated game
//! mixer outside it can sit on an E core at low clock while the I/O thread waits for it.
//!
//! On by default (`mmwg`, PROC family; kill switch `VMMATE_NT_OFF=mmwg`) a thread that takes the
//! time constraint joins the default output device's I/O workgroup, and leaves it when the
//! constraint ends or the thread exits. CoreAudio is never loaded for this: the workgroup is looked up
//! only when the process already has CoreAudio (`RTLD_NOLOAD`), which is the case once a stream
//! exists. Any failure leaves the thread as it was (time-constrained, outside the workgroup).

#[cfg(target_os = "macos")]
mod imp {
    use core::cell::UnsafeCell;
    use core::ffi::c_void;
    use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, Ordering};

    /// `os_workgroup_join_token_s` on LP64: a signature word and 36 opaque bytes.
    #[repr(C, align(8))]
    struct Token([u32; 10]);

    unsafe extern "C" {
        fn os_workgroup_join(wg: *mut c_void, token: *mut Token) -> i32;
        fn os_workgroup_leave(wg: *mut c_void, token: *mut Token);
        fn os_release(obj: *mut c_void);
    }

    #[repr(C)]
    struct Address {
        selector: u32,
        scope: u32,
        element: u32,
    }

    const fn fourcc(s: &[u8; 4]) -> u32 {
        u32::from_be_bytes(*s)
    }
    const SYSTEM_OBJECT: u32 = 1;
    const DEFAULT_OUTPUT: u32 = fourcc(b"dOut");
    const IO_WORKGROUP: u32 = fourcc(b"oswg");
    const SCOPE_GLOBAL: u32 = fourcc(b"glob");

    type GetData =
        unsafe extern "C" fn(u32, *const Address, u32, *const c_void, *mut u32, *mut c_void) -> i32;

    /// The default output device's I/O workgroup, retained (the caller releases it), when CoreAudio is
    /// already loaded in the process.
    fn device_workgroup() -> Option<*mut c_void> {
        // SAFETY: a system framework path; RTLD_NOLOAD only finds an image already loaded, and the
        // handle is never closed.
        let h = unsafe {
            libc::dlopen(
                c"/System/Library/Frameworks/CoreAudio.framework/CoreAudio".as_ptr(),
                libc::RTLD_LAZY | libc::RTLD_LOCAL | libc::RTLD_NOLOAD,
            )
        };
        if h.is_null() {
            return None;
        }
        // SAFETY: a valid handle and a NUL-terminated name.
        let p = unsafe { libc::dlsym(h, c"AudioObjectGetPropertyData".as_ptr()) };
        if p.is_null() {
            return None;
        }
        // SAFETY: CoreAudio's exported function has exactly this C signature.
        let get: GetData = unsafe { core::mem::transmute::<*mut c_void, GetData>(p) };
        let mut dev: u32 = 0;
        let mut size = 4u32;
        let a = Address {
            selector: DEFAULT_OUTPUT,
            scope: SCOPE_GLOBAL,
            element: 0,
        };
        // SAFETY: a 4-byte AudioObjectID out-parameter with its size.
        let r = unsafe {
            get(
                SYSTEM_OBJECT,
                &a,
                0,
                core::ptr::null(),
                &mut size,
                (&mut dev as *mut u32).cast(),
            )
        };
        if r != 0 || dev == 0 {
            return None;
        }
        let mut wg: *mut c_void = core::ptr::null_mut();
        let mut size = size_of::<*mut c_void>() as u32;
        let a = Address {
            selector: IO_WORKGROUP,
            scope: SCOPE_GLOBAL,
            element: 0,
        };
        // SAFETY: a pointer-sized os_workgroup_t out-parameter (returned retained) with its size.
        let r = unsafe {
            get(
                dev,
                &a,
                0,
                core::ptr::null(),
                &mut size,
                (&mut wg as *mut *mut c_void).cast(),
            )
        };
        (r == 0 && !wg.is_null()).then_some(wg)
    }

    /// The threads in a workgroup: at most the time-constraint cap (half the fastest level's CPUs) at
    /// once, so a small static table does (no malloc in this crate). A slot is the joining thread's own
    /// from its claim to its leave; the thread's pthread key holds its index + 1, and the key's
    /// destructor leaves for a thread that exits joined.
    const SLOTS: usize = 16;

    struct Slot {
        used: AtomicBool,
        wg: AtomicPtr<c_void>,
        token: UnsafeCell<Token>,
    }

    // SAFETY: `token` is touched only by the thread that claimed the slot (`used`).
    unsafe impl Sync for Slot {}

    static TABLE: [Slot; SLOTS] = [const {
        Slot {
            used: AtomicBool::new(false),
            wg: AtomicPtr::new(core::ptr::null_mut()),
            token: UnsafeCell::new(Token([0; 10])),
        }
    }; SLOTS];

    static KEY_STATE: AtomicU8 = AtomicU8::new(0);
    static KEY: AtomicU32 = AtomicU32::new(u32::MAX);

    unsafe extern "C" fn on_exit(v: *mut c_void) {
        leave_slot(v as usize);
    }

    fn key() -> Option<libc::pthread_key_t> {
        if KEY_STATE.load(Ordering::Acquire) != 2 {
            if KEY_STATE
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                // kill-safe: the other threads spin until KEY_STATE is 2
                let _held = crate::sync::signals::Held::new();
                let mut k: libc::pthread_key_t = 0;
                // SAFETY: a new key whose destructor takes the slot number it was given.
                if unsafe { libc::pthread_key_create(&mut k, Some(on_exit)) } == 0 {
                    KEY.store(k as u32, Ordering::Relaxed);
                }
                KEY_STATE.store(2, Ordering::Release);
            } else {
                while KEY_STATE.load(Ordering::Acquire) != 2 {
                    core::hint::spin_loop();
                }
            }
        }
        let k = KEY.load(Ordering::Relaxed);
        (k != u32::MAX).then_some(k as libc::pthread_key_t)
    }

    /// Leaves the workgroup of slot `v` - 1 (0: none) and frees the slot.
    fn leave_slot(v: usize) {
        let Some(s) = v.checked_sub(1).and_then(|i| TABLE.get(i)) else {
            return;
        };
        let wg = s.wg.swap(core::ptr::null_mut(), Ordering::Relaxed);
        if !wg.is_null() {
            // SAFETY: the workgroup this thread joined with this slot's token; then our retain is
            // dropped.
            unsafe {
                os_workgroup_leave(wg, s.token.get());
                os_release(wg);
            }
        }
        s.used.store(false, Ordering::Release);
    }

    /// The calling thread joins the device workgroup (once); whether it is in it now.
    pub fn join() -> bool {
        let Some(k) = key() else { return false };
        // SAFETY: our own key; the value is a slot number, never dereferenced.
        if !unsafe { libc::pthread_getspecific(k) }.is_null() {
            return true;
        }
        let Some(i) = TABLE.iter().position(|s| {
            s.used
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
        }) else {
            return false;
        };
        let s = &TABLE[i];
        let Some(wg) = device_workgroup() else {
            s.used.store(false, Ordering::Release);
            return false;
        };
        // SAFETY: a retained workgroup and this slot's token buffer of the SDK's size.
        if unsafe { os_workgroup_join(wg, s.token.get()) } != 0 {
            // SAFETY: our retain of the workgroup.
            unsafe { os_release(wg) };
            s.used.store(false, Ordering::Release);
            return false;
        }
        s.wg.store(wg, Ordering::Relaxed);
        // SAFETY: our own key; the value is the slot number + 1.
        unsafe { libc::pthread_setspecific(k, (i + 1) as *const c_void) };
        true
    }

    /// The calling thread leaves the workgroup it joined, if any.
    pub fn leave() {
        let Some(k) = key() else { return };
        // SAFETY: our own key; the value is a slot number.
        let v = unsafe { libc::pthread_getspecific(k) } as usize;
        if v == 0 {
            return;
        }
        // SAFETY: as above.
        unsafe { libc::pthread_setspecific(k, core::ptr::null()) };
        leave_slot(v);
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    pub fn join() -> bool {
        false
    }
    pub fn leave() {}
}

pub use imp::{join, leave};

/// `mmwg` (on by default, `VMMATE_NT_OFF=mmwg` off), read once.
pub fn on() -> bool {
    use core::sync::atomic::{AtomicU8, Ordering};
    static STATE: AtomicU8 = AtomicU8::new(0);
    match STATE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = crate::config().opted_in(b"mmwg", crate::family::Family::Proc);
            STATE.store(if on { 1 } else { 2 }, Ordering::Relaxed);
            on
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    #[test]
    fn join_without_coreaudio_is_a_no_op() {
        // the test binary does not load CoreAudio: nothing to join, nothing to leave
        let _ = super::join();
        super::leave();
        super::leave();
    }
}
