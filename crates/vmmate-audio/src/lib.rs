//! vmmate's audio engine (docs/designs/wine-exit.md §6 rank 7), phase 1: the bottom of
//! the stack. Shared-mode render streams under mmdevapi's IAudioClient/IAudioRenderClient/
//! IAudioClock/ISimpleAudioVolume, done in Rust on CoreAudio:
//!
//! - one HAL output unit per process and output device (Wine's driver makes one per stream, plus a
//!   probe unit for every IsFormatSupported), all streams mixed in Rust in its render callback;
//! - format decoding (8/16/24/32-bit PCM, 32/64-bit float, mu-law, A-law), channel mapping with
//!   the per-channel and session volumes applied per stream (Wine's driver sets the Mac's device
//!   volume instead), polyphase sample-rate conversion, IAudioClockAdjustment::SetSampleRate;
//! - event-driven streams woken by the mixer's passes; positions paired with the time of the
//!   pass that produced them;
//! - capture: none (Wine's driver keeps the microphone gating; render units only on devices
//!   without input streams).
//!
//! Built as winecoreaudio.so; Wine's own (winecoreaudio_wine.so) serves every other call, and all
//! of them unless VMMATE_AUDIO=1 (unix.rs).

pub mod abi;
pub mod format;
pub mod lifecycle;
pub mod lock;
pub mod mix;
pub mod resample;

#[cfg(target_os = "macos")]
pub mod host;
#[cfg(target_os = "macos")]
pub mod sys;
#[cfg(target_os = "macos")]
pub mod unix;

/// A global allocator for the crate's tests that counts this thread's allocations, so a test can
/// assert the real-time path makes none.
#[cfg(all(test, target_os = "macos"))]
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
