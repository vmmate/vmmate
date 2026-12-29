//! Direct3D 9's pure device rules, without Windows types (D9N W0c,
//! docs/designs/d3d9-wow64-native.md item 9): the answers of d3d9-tables-n.md and
//! d3d9-tables-o.md that need no Windows call and no COM object, here once for the i686 device
//! (com.rs, which converts its arguments and calls these) and the native one. Present parameters
//! come as [`PresentParams`], HRESULTs as i32.

use std::sync::atomic::Ordering;

use vmmate_d3d9::format::d3dfmt;
use vmmate_d3d9::resource as rules;

use super::core::{self as c, Image, ImageKind};

/// Fullscreen states (fullscreen9.rs `STATE_*`; com.rs asserts they agree).
pub(crate) const STATE_OK: u32 = 0;
pub(crate) const STATE_LOST: u32 = 1;
pub(crate) const STATE_FAILED: u32 = 3;

/// D3DERR_DEVICELOST.
pub(crate) const D3DERR_DEVICELOST: i32 = 0x8876_0868_u32 as i32;
/// S_PRESENT_OCCLUDED, MAKE_D3DSTATUS(2168).
pub(crate) const S_PRESENT_OCCLUDED: i32 = 0x0876_0878;

/// The D3DPRESENT_PARAMETERS fields the rules read or fill.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PresentParams {
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub count: u32,
    pub multisample: u32,
    pub multisample_quality: u32,
    pub swap_effect: u32,
    pub windowed: bool,
    pub auto_depth_stencil: bool,
    pub auto_depth_stencil_format: u32,
    pub flags: u32,
    pub interval: u32,
}

/// The D3DDISPLAYMODEEX fields ResetEx and CreateDeviceEx check.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ModeArg {
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub refresh: u32,
}

/// The display mode argument of ResetEx and CreateDeviceEx (d3d9-tables-n.md NR-7a; WIN for both,
/// run 13): with fullscreen parameters a NULL mode is refused, with windowed parameters a mode is
/// refused, and so is a mode whose size differs from the back buffer's as the application passed
/// it, each with D3DERR_INVALIDCALL (NEEDS-SOURCE, retained: the HRESULT, and the refusal of a
/// mode with windowed parameters and of another size). Otherwise the mode the display goes to
/// (NF-4 (4)): its size, the colour depth of its format and its refresh rate; None for windowed
/// parameters.
pub(crate) fn reset_ex_mode(
    pp: &PresentParams,
    m: Option<ModeArg>,
) -> c::Hr<Option<crate::modes::Mode>> {
    if pp.windowed == m.is_some() {
        return Err(c::D3DERR_INVALIDCALL);
    }
    let Some(m) = m else {
        return Ok(None);
    };
    if m.width != pp.width || m.height != pp.height {
        return Err(c::D3DERR_INVALIDCALL);
    }
    Ok(Some(crate::modes::Mode {
        width: m.width,
        height: m.height,
        bpp: crate::modes::d3d9_depth(m.format).unwrap_or(32),
        hz: m.refresh,
    }))
}

/// d3d9-tables-n.md NL-4, before every other check of Present: the refusal, if any. A Direct3D
/// 9Ex device that is not operational is occluded, and so is an operational one whose fullscreen
/// device window a Reset left minimized with no watch (NL-3a (a), WIN run 17;
/// `minimized_unwatched` is asked only then); a Direct3D 9 device that is not operational answers
/// D3DERR_DEVICELOST, and D3DERR_INVALIDCALL after a failed Reset (NR-5; WIN).
pub(crate) fn present_refusal(
    ex: bool,
    state: u32,
    minimized_unwatched: impl FnOnce() -> bool,
) -> Option<i32> {
    match state {
        STATE_OK if ex && minimized_unwatched() => Some(S_PRESENT_OCCLUDED),
        STATE_OK => None,
        _ if ex => Some(S_PRESENT_OCCLUDED),
        STATE_FAILED => Some(c::D3DERR_INVALIDCALL),
        _ => Some(D3DERR_DEVICELOST),
    }
}

/// The swap chain shape and presentation interval rules (resource.rs), and the multisample
/// settings with `VMMATE_D3D9_MSAA` (before Reset releases anything).
pub(crate) fn check_present_params(pp: &PresentParams, ex: bool) -> c::Hr<()> {
    rules::check_swap_chain(pp.swap_effect, pp.count, ex)?;
    rules::check_present_interval(pp.interval, pp.windowed)?;
    if super::msaa_on() {
        let ms = |f: u32| {
            vmmate_d3d9::msaa::swap_chain_samples(
                f,
                pp.multisample,
                pp.multisample_quality,
                pp.flags,
                pp.swap_effect,
            )
        };
        ms(if pp.format == 0 {
            d3dfmt::X8R8G8B8
        } else {
            pp.format
        })?;
        if pp.auto_depth_stencil {
            ms(pp.auto_depth_stencil_format)?;
        }
    }
    Ok(())
}

/// The defaults D3D9 writes back into D3DPRESENT_PARAMETERS (NS-3, NP-5): a zero width or height
/// from the device window's client rectangle (`client`: left, top, right, bottom; asked only
/// then), at least 1; format X8R8G8B8 for 0 (D3DFMT_UNKNOWN); one back buffer for 0.
pub(crate) fn fill_present_params(pp: &mut PresentParams, client: impl FnOnce() -> [i32; 4]) {
    if pp.width == 0 || pp.height == 0 {
        let [left, top, right, bottom] = client();
        if pp.width == 0 {
            pp.width = right.wrapping_sub(left).max(1) as u32;
        }
        if pp.height == 0 {
            pp.height = bottom.wrapping_sub(top).max(1) as u32;
        }
    }
    if pp.format == 0 {
        pp.format = d3dfmt::X8R8G8B8;
    }
    if pp.count == 0 {
        pp.count = 1;
    }
}

/// Reset of a Direct3D 9 device, NR-1 step 1 after step 5 (NR-2; NR-1a (2), NR-1b, NF-4a; WIN): a
/// device that was lost before the call (`state`, read before step 5), or one NL-2 acted on during
/// step 5's give-up (`acted`), fails with D3DERR_DEVICELOST, keeping the display and the window as
/// NL-2 left them.
pub(crate) fn reset_lost(state: u32, acted: bool) -> Option<i32> {
    (state == STATE_LOST || acted).then_some(D3DERR_DEVICELOST)
}

/// Reset of a Direct3D 9Ex device that succeeded, NR-1 step 8 (NL-5a; WIN): from fullscreen to
/// windowed, CheckDeviceState answers mode-changed until a Reset succeeds.
pub(crate) fn reset_mode_changed(was_fullscreen: bool, fullscreen: bool) -> bool {
    was_fullscreen && !fullscreen
}

/// Whether a resource of `pool` keeps a priority (d3d9-tables-o.md OP-1, OP-1b): managed
/// ones, and on a Direct3D 9Ex device (`ex`) default-pool ones.
pub(crate) fn keeps_priority(pool: u32, ex: bool) -> bool {
    pool == c::pool::MANAGED || (ex && pool == c::pool::DEFAULT)
}

/// GetDC's refusals that need no device (d3d9-tables-o.md OL-3, OL-3a): a format or pool GDI
/// does not take, an image that cannot be locked (a level of a default-pool texture that is not
/// dynamic, a render target not created lockable, a depth buffer), any level of the texture
/// locked, a multisampled surface.
pub(crate) fn dc_refused(img: &Image) -> bool {
    !rules::dc_format(img.d3dfmt, img.pool) || !img.lock_ok || img.is_locked() || img.samples > 1
}

/// UnlockRect while a DC is out on the texture (None: no DC is out). The DC's lock is
/// ReleaseDC's to end (d3d9-tables-o.md OL-4): the first UnlockRect on its surface succeeds,
/// a second is answered as for a surface that is not locked (OL-1), except on a default-pool
/// offscreen plain surface, which keeps D3D_OK. The first one on another level or face
/// succeeds and frees that level or face: from then on it locks and unlocks as usual (None).
pub(crate) fn dc_unlock(img: &Image, sub: u32, via_cube: bool) -> Option<c::Hr<()>> {
    let Ok(dc) = img.dc.lock() else {
        return Some(Ok(()));
    };
    let (dc_sub, _, _) = (*dc)?;
    if dc_sub != sub {
        let Some(freed) = img.dc_freed.get(sub as usize) else {
            return Some(Ok(()));
        };
        return (!freed.swap(true, Ordering::Relaxed)).then_some(Ok(()));
    }
    if !img.dc_unlocked.swap(true, Ordering::Relaxed) {
        return Some(Ok(()));
    }
    if img.kind == ImageKind::Offscreen && img.pool == c::pool::DEFAULT {
        return Some(Ok(()));
    }
    Some(img.unlocked_answer(via_cube))
}

/// The part of `sub`'s level that a lock's rectangle or box `b` (as the application passed
/// it) covers, inside the level, for OL-5b's dirty region; None for a whole-level lock and for a
/// region with no texel inside the level (the whole face is then made dirty).
pub(crate) fn locked_region(img: &Image, sub: u32, b: Option<[i32; 6]>) -> Option<[u32; 6]> {
    let b = b?;
    let (w, h, d) = img.level_size(img.level_of(sub));
    let size = [w, h, d];
    let mut out = [0u32; 6];
    for i in 0..3 {
        let lo = u32::try_from(b[i].max(0)).ok()?.min(size[i]);
        let hi = u32::try_from(b[i + 3].max(0)).ok()?.min(size[i]);
        if lo >= hi {
            return None;
        }
        out[i] = lo;
        out[i + 3] = hi;
    }
    Some(out)
}

/// LockRect of `sub` while a context is out on the texture (d3d9-tables-o.md OL-4): refused on
/// the context's own level or face, and on another until an UnlockRect there freed it.
pub(crate) fn dc_blocks_lock(img: &Image, sub: u32) -> bool {
    img.dc.lock().map_or(true, |d| {
        d.is_some_and(|(dc_sub, _, _)| dc_sub == sub || !dc_freed(img, sub))
    })
}

/// `sub`, another level or face than the context's, was unlocked once since GetDC (OL-4).
fn dc_freed(img: &Image, sub: u32) -> bool {
    img.dc_freed
        .get(sub as usize)
        .is_some_and(|f| f.load(Ordering::Relaxed))
}

#[cfg(test)]
#[path = "rules9_tests.rs"]
mod tests;
