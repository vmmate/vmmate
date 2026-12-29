//! VMMate's Direct3D 9 on the same recorder, ring and Metal executor as Direct3D 11
//! (docs/designs/d3d9-metal.md).
//!
//! - [`core`]: the platform-independent device (D3D9 state and resources -> recorder).
//! - `com` (Windows only): the COM objects and the `Direct3DCreate9(Ex)` exports.
//! - `d3d8` (Windows only): Direct3D 8 wrapped around those objects (`Direct3DCreate8`).
//! - `ddraw` (Windows only): DirectDraw 7 + Direct3D 7 on the same device (`DirectDrawCreateEx`).

pub mod core;

/// Direct3D 9's pure device rules without Windows types (D9N W0c): com.rs's device and the
/// native one call the same ones.
#[cfg_attr(
    not(windows),
    allow(
        dead_code,
        reason = "called by com.rs (Windows) and by the native device"
    )
)]
pub(crate) mod rules9;

/// Direct3D 9 state blocks over a device's [`core::Core`] and its holds (D9N W0c).
#[cfg_attr(
    not(windows),
    allow(
        dead_code,
        reason = "called by com.rs (Windows) and by the native device"
    )
)]
pub(crate) mod stateblock;

/// `VMMATE_D3D9_MSAA=1` (block M9, default off; docs/designs/d3d9-msaa.md): multisampled
/// render targets, depth surfaces and back buffers, the INTZ/DF24/DF16 depth textures and the
/// RESZ depth resolve. Off: no multisampling, those formats unknown (the answers before M9).
/// `=2` is `=1` plus [`msaa_discard`].
pub fn msaa_on() -> bool {
    #[cfg(test)]
    if let Some(on) = MSAA_TEST.with(std::cell::Cell::get) {
        return on;
    }
    msaa_level() >= 1
}

/// `VMMATE_D3D9_MSAA=2` (d3d9-tables-n.md NM-1): after Present, the contents of a multisampled
/// D3DSWAPEFFECT_DISCARD back buffer are undefined, because the executor does not keep the
/// samples; Microsoft lets an application assume nothing about a discarded back buffer. Every
/// other case keeps the presented image in the back buffer: a back buffer that is not
/// multisampled, `VMMATE_D3D9_MSAA=1`, and the FLIP and COPY swap effects, whose back buffers
/// Present must not change.
pub fn msaa_discard() -> bool {
    msaa_level() == 2
}

fn msaa_level() -> u8 {
    static LEVEL: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(|| msaa_level_of(std::env::var("VMMATE_D3D9_MSAA").ok().as_deref()))
}

/// The level a value of `VMMATE_D3D9_MSAA` names: 1, 2, or 0 (off) for anything else.
fn msaa_level_of(value: Option<&str>) -> u8 {
    match value {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    }
}

/// d3d9-tables-n.md NM-1: only `VMMATE_D3D9_MSAA=2` lets Present discard a multisampled DISCARD
/// back buffer; unset, `=1` and any other value keep the presented image.
#[test]
fn nm_1_only_msaa_2_discards() {
    let env = std::env::var("VMMATE_D3D9_MSAA").ok();
    assert_eq!(msaa_discard(), env.as_deref() == Some("2"), "{env:?}");
    for (value, level) in [
        (None, 0),
        (Some("0"), 0),
        (Some("1"), 1),
        (Some("2"), 2),
        (Some("3"), 0),
        (Some(" 2"), 0),
    ] {
        assert_eq!(msaa_level_of(value), level, "{value:?}");
    }
}

#[cfg(test)]
thread_local! {
    /// The switch for this test thread ([`msaa_on`]); None: the environment's.
    pub(crate) static MSAA_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// The switch for this test thread ([`lock_nowait`]); None: the environment's.
    pub(crate) static LOCK_NOWAIT_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// The switch for this test thread ([`keep_copies`]); None: the environment's.
    pub(crate) static KEEP_COPIES_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// `VMMATE_D3D9_KEEP_COPIES=1` (default off; docs/designs/d3d9-section-o-clean.md): the
/// kill switch of the hand-over, and of nothing else. With it the device keeps every system-memory
/// copy of a texture or surface level current, so nothing reads back because of a hand-over and no
/// copy out of a level is refused because a fetch failed (d3d9-tables-o.md OM-5: keeping every copy
/// is conforming). Off: a copy the executor can return bit for bit is handed over once the executor
/// holds the level, its memory is given back, and the next copy out of the level reads it back
/// ([`core::Image::release_cpu`]). That is only the copies of default-pool images the application
/// cannot lock, the destination levels of UpdateTexture and UpdateSurface: every image the
/// application can lock (managed, system-memory, scratch, D3DUSAGE_DYNAMIC, offscreen plain
/// surfaces, lockable render targets) keeps its copies with and without the switch, so a lock
/// pointer never points into memory that was given back (OM-2a). The switch does not bring back the
/// previous lock code: what the rules order stays on with it, namely which locks of
/// level 0 map and send a face's other levels (OM-4, OM-4a) and what a system-memory level written
/// through level 0 copies out (OM-4, `Image::source_bytes`).
pub fn keep_copies() -> bool {
    #[cfg(test)]
    if let Some(on) = KEEP_COPIES_TEST.with(std::cell::Cell::get) {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_D3D9_KEEP_COPIES").is_ok_and(|v| v == "1"))
}

/// `VMMATE_D3D9_LOCK_NOWAIT=1` (default off; docs/designs/d3d9-lock-nowait.md):
/// a plain Lock of a dynamic in-place buffer waits for the last draw that read it, or moves to
/// a free region with the contents copied, instead of waiting for everything recorded. (Its
/// LockRect part, no read-back of a subresource whose CPU copy has seen the executor's last
/// write into it, holds with the switch off as well:
/// d3d9-tables-o.md OM-2b (3), OM-4a.)
pub fn lock_nowait() -> bool {
    #[cfg(test)]
    if let Some(on) = LOCK_NOWAIT_TEST.with(std::cell::Cell::get) {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::allon::on("VMMATE_D3D9_LOCK_NOWAIT"))
}

#[cfg(windows)]
const D3DCREATE_FPU_PRESERVE: u32 = 0x2;

/// F8-1: without D3DCREATE_FPU_PRESERVE, CreateDevice(Ex) and Reset(Ex) (and no other call) set
/// the calling thread's x87 control word to 0x7F (24-bit precision, round to nearest, all six
/// exceptions masked) after clearing pending exceptions, in Direct3D 8 and 9 alike. Only the
/// 32-bit build: a 64-bit process has no x87 state that applications use. Under the x86
/// translator this is ordinary guest code: the FLDCW changes the guest control word, which the
/// translator reads like any other (blocks keyed by precision control).
#[cfg(all(windows, target_arch = "x86"))]
fn fpu_setup() {
    let cw: u16 = 0x007F;
    // SAFETY: fnclex and fldcw change only this thread's x87 status and control words; the i686
    // target's own float code runs on SSE2.
    unsafe {
        std::arch::asm!(
            "fnclex",
            "fldcw word ptr [{cw}]",
            cw = in(reg) &cw,
            options(nostack, preserves_flags, readonly)
        );
    }
}

/// F8-1: nothing on 64-bit builds.
#[cfg(all(windows, not(target_arch = "x86")))]
fn fpu_setup() {}

/// `VMMATE_D3D9_FPU_SETUP` (default on, `=0` off): F8-1 for Direct3D 9's CreateDevice(Ex) and
/// Reset(Ex). Off: Direct3D 9 leaves the control word alone, as before; Direct3D 8 always sets it.
#[cfg(windows)]
fn fpu_setup9() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::allon::on("VMMATE_D3D9_FPU_SETUP"))
}

#[cfg(windows)]
pub(crate) mod com;

/// Per-call trace of the d3d9 objects for third-party hookers (`VMMATE_D3D9_TRACE=1`, x86-64).
#[cfg(windows)]
pub(crate) mod trace9;

/// Direct3D 8 on this Direct3D 9 (`Direct3DCreate8`, docs/designs/d3d9-metal.md "Direct3D 8").
#[cfg(windows)]
mod d3d8;

/// DirectDraw 7 / Direct3D 7 on this Direct3D 9 (`DirectDrawCreateEx`, docs/designs/d3d9-metal.md
/// "DirectDraw / Direct3D 7").
#[cfg(windows)]
mod ddraw;

/// Homebrew's i686 MinGW ships SJLJ libgcc while Rust's i686 std refers to the DWARF
/// `_Unwind_Resume`; the DLL is built with `panic = "abort"`, so unwinding never happens
/// (same stub as vmmate-helper and vmmate-capture). Not in test builds: the test harness
/// unwinds, so it links the toolchain's DWARF libgcc_eh, which defines this symbol itself.
#[cfg(all(windows, target_arch = "x86", not(test)))]
#[unsafe(no_mangle)]
pub extern "C" fn _Unwind_Resume() -> ! {
    std::process::abort()
}
