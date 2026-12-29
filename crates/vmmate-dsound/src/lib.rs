// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-dsound/LICENSE)
//! vmmate's dsound.dll (docs/designs/wine-exit.md §6 rank 7, phase 2): DirectSound
//! playback in Rust on every face, built by scripts/build-module.py behind a dsound.dll front.
//!
//! Served here (with VMMATE_AUDIO=1; otherwise every call declines to Wine's dsound_wine.dll):
//! DirectSoundCreate, DirectSoundCreate8, DllGetClassObject for CLSID_DirectSound and
//! CLSID_DirectSound8, DllCanUnloadNow while objects of this DLL are alive. That covers the
//! whole playback side: IDirectSound8, the primary buffer (formats, DSSCL_WRITEPRIMARY, volume
//! and pan through the stream volume, IDirectSound3DListener), secondary buffers (Lock/Unlock,
//! play/stop/position, volume/pan/frequency, notifications, IDirectSound3DBuffer, effects
//! through DMOs, duplicates, IKsPropertySet) and the mixer.
//!
//! The mixer (device.rs) runs one pass per device period on its own thread, and the work of a
//! pass is one call of vmmate-dsmix's kernel: on the i386 face through the `vmmate_dsound_mix`
//! export, which VMMate's x86 emulator binds to the kernel built natively, so a 32-bit game's
//! mixing runs as arm64 code (Wine's DSOUND_MixToPrimary was 94.5 % of SCP:CB's dsound time,
//! translated).
//!
//! Wine's (dsound_wine.dll): capture (DirectSoundCapture*), full duplex, DirectSoundEnumerate*,
//! GetDeviceID, the private property set (CLSID_DirectSoundPrivate), registration.

pub mod logic;

/// A global allocator for the crate's tests that counts this thread's allocations, so a test can
/// assert the mixer's pass makes none.
#[cfg(all(test, windows))]
pub(crate) mod test_alloc {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        static COUNT: Cell<u64> = const { Cell::new(0) };
    }

    pub fn count() -> u64 {
        COUNT.with(Cell::get)
    }

    struct Counting;

    // SAFETY: forwards to System; the counter neither allocates nor unwinds
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            let _ = COUNT.try_with(|c| c.set(c.get() + 1));
            // SAFETY: the caller's layout
            unsafe { System.alloc(l) }
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            // SAFETY: from alloc above
            unsafe { System.dealloc(p, l) }
        }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
            let _ = COUNT.try_with(|c| c.set(c.get() + 1));
            // SAFETY: the caller's pointer, layout and size
            unsafe { System.realloc(p, l, n) }
        }
    }

    #[global_allocator]
    static A: Counting = Counting;
}

#[cfg(windows)]
mod com;
#[cfg(windows)]
mod device;
#[cfg(windows)]
mod sys;

#[cfg(windows)]
mod exports {
    use crate::com;
    use crate::device::enabled;
    use crate::logic::*;
    use crate::sys::*;
    use std::ffi::c_void;
    use std::sync::atomic::Ordering;

    type P = *mut c_void;

    vmmate_modrt::exports! {
        module DSOUND = "dsound";
        fn DirectSoundCreate(guid: *const GUID, out: *mut P, outer: P) -> HRESULT => create;
        fn DirectSoundCreate8(guid: *const GUID, out: *mut P, outer: P) -> HRESULT => create8;
        fn DllGetClassObject(clsid: *const GUID, iid: *const GUID, out: *mut P) -> HRESULT => class_object;
        fn DllCanUnloadNow() -> HRESULT => can_unload;
        fn DllRegisterServer() -> HRESULT => register;
    }

    /// Wine's registration, then its classes pointed back at this front (Wine's copy writes its
    /// own path: vmmate_modrt::comreg). With or without VMMATE_AUDIO: the front is installed.
    fn register() -> Option<HRESULT> {
        Some(DSOUND.register_server())
    }

    fn create(guid: *const GUID, out: *mut P, outer: P) -> Option<HRESULT> {
        enabled().then(|| com::direct_sound_create(guid, out, outer, false))
    }

    fn create8(guid: *const GUID, out: *mut P, outer: P) -> Option<HRESULT> {
        enabled().then(|| com::direct_sound_create(guid, out, outer, true))
    }

    fn class_object(clsid: *const GUID, iid: *const GUID, out: *mut P) -> Option<HRESULT> {
        if !enabled() || clsid.is_null() || iid.is_null() || out.is_null() {
            return None;
        }
        // SAFETY: the caller's GUIDs (checked non-null).
        let (c, i) = unsafe { (*clsid, *iid) };
        let f = if c == CLSID_DIRECTSOUND {
            &com::CF_DS
        } else if c == CLSID_DIRECTSOUND8 {
            &com::CF_DS8
        } else {
            return None;
        };
        // SAFETY: out checked.
        unsafe {
            *out = std::ptr::null_mut();
            if i != IID_ICLASSFACTORY && i != IID_IUNKNOWN {
                return Some(E_NOINTERFACE);
            }
            *out = f as *const com::Factory as P;
        }
        Some(DS_OK)
    }

    fn can_unload() -> Option<HRESULT> {
        (com::LIVE.load(Ordering::Acquire) > 0).then_some(S_FALSE)
    }
}
