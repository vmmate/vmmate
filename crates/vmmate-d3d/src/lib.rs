//! vmmate-d3d: VMMate's own Direct3D 11 / DXGI, written in Rust (Windows side).
//!
//! - [`recorder`]: platform-independent D3D11 -> vmmate-gpucmd command recording (lazy
//!   state, pass formation, upload heap, object ids). Host-testable; the COM layer only
//!   translates D3D11 structs and calls it.
//! - [`format`]: DXGI format sizes.
//! - [`vblank`]: the virtual display's refresh clock and frame pacing (host-testable).
//! - `com` (Windows only): the COM objects (factory, adapter, output, device, immediate
//!   context, resources, views, shaders, states, swap chain) and the DLL exports, `DllMain`
//!   included (`com::dllmain`: one per DLL, with a fixed list of detach functions).
//! - `d2dfx` (Windows only): the `vmmate_d2dfx_*` exports Wine's d2d1 calls to draw
//!   Direct2D effect graphs (crates/vmmate-d2dfx, docs/designs/d2d-effects.md).
//! - `d2dgeom` (Windows only): the `vmmate_d2dgeom_*` exports for d2d1's geometry booleans
//!   (crates/vmmate-d2dgeom).

mod allon;
pub mod app_latency;
pub mod bstats;
pub mod d12arena;
pub mod d12lists;
pub mod d12native;
pub mod d3d12route;
pub mod d3d9;
pub mod dynpool;
pub mod fasthash;
pub mod format;
pub mod gamma;
pub mod gpuident;
pub mod hdr;
pub mod indirect;
pub mod indirect12;
#[cfg_attr(
    not(all(windows, any(target_arch = "arm64ec", target_arch = "x86_64"))),
    allow(dead_code, reason = "the 64-bit x64 builds' (com/hotpatch.rs)")
)]
pub mod loadnotice;
pub mod modes;
pub mod parscan;
pub mod pipestats;
pub mod planar;
pub mod pool;
pub mod prof;
pub mod pwait;
pub mod readback2;
pub mod recorder;
pub mod resdesc;
pub mod retire2;
pub mod shaderck;
pub mod so12;
pub mod sodecl;
pub mod stall;
pub mod stats;
pub mod unlocked_wait;
pub mod vblank;
pub mod viewdesc;
/// The i686 COM faces of the native WoW64 D3D11 front.
pub mod wow64face;

pub mod clearpack;
pub use recorder::rectclear;
#[cfg(windows)]
mod com;
pub mod compplace;
#[cfg(windows)]
mod d2dfx;
#[cfg(windows)]
mod d2dgeom;
pub mod d3d11caps;
pub mod deferred_use;

/// Every heap block 16-byte aligned in the 32-bit DLL. D3D11 Map and D3D9 Lock hand the app
/// memory it fills with aligned SSE stores (MOVAPS); Windows drivers return 16-byte aligned
/// pointers, but Rust's allocator on i686 Windows is HeapAlloc, which aligns only to 8, and the
/// mapped memory of small resources is a `Vec<u8>`: an aligned store into it would fault.
/// x86_64 HeapAlloc already aligns to 16.
#[cfg(all(windows, target_arch = "x86"))]
mod align16 {
    use std::alloc::{GlobalAlloc, Layout, System};

    struct Align16;

    fn up(l: Layout) -> Layout {
        l.align_to(16).unwrap_or(l)
    }

    // SAFETY: forwards to System with the same (raised) alignment for every call on a block.
    unsafe impl GlobalAlloc for Align16 {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            // SAFETY: the caller's layout has a non-zero size; raising its alignment keeps that.
            unsafe { System.alloc(up(l)) }
        }
        unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
            // SAFETY: as in `alloc`.
            unsafe { System.alloc_zeroed(up(l)) }
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            // SAFETY: `p` came from this allocator with `l`, so System allocated it with `up(l)`.
            unsafe { System.dealloc(p, up(l)) }
        }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
            // SAFETY: `p` came from this allocator with `l` (System saw `up(l)`); the caller guarantees
            // a valid non-zero `new`. The block keeps alignment 16, which the next call raises to again.
            unsafe { System.realloc(p, up(l), new) }
        }
    }

    #[global_allocator]
    static A: Align16 = Align16;
}

#[cfg(test)]
mod indirect12_tests;
#[cfg(test)]
mod readback2_tests;
#[cfg(test)]
mod recorder_tests;
#[cfg(test)]
mod retire2_tests;
#[cfg(all(test, loom))]
mod unlocked_wait_loom;
#[cfg(test)]
mod unlocked_wait_tests;
#[cfg(test)]
mod wrap_tests;
