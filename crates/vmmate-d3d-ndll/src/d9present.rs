//! D9N §6f S2c (docs/designs/d3d9-wow64-native.md): the swap chain rows' native halves the i686
//! shims forward. CreateAdditionalSwapChain arrives through PRIVATE_CALL under its own row id with
//! the app's stack (S3 face9 Shim::CreateAdditionalSwapChain); PRESENT_COMMIT is the private step
//! the Present, PresentEx and IDirect3DSwapChain9::Present shims send after their refusal checks
//! and pacer, with args[0] pointing at a [d9::present] record.
//!
//! - **CreateAdditionalSwapChain** (com.rs create_additional_swap_chain): windowed only and only on
//!   a windowed device (NS-1, NS-2: the FsBlock's window), the device's focus window for a NULL
//!   hDeviceWindow, the defaults filled and written back (NS-3: a zero size from the window's
//!   client rectangle through the HOST CLIENT_SIZE query, before anything is committed), NP-6's
//!   checks, then back buffers with no automatic depth stencil. The swap chain holds one public
//!   count on its device (com.rs: "additional swap chains hold their device"); it is not one of
//!   [crate::d9dev::Dev9::swap_chains], so GetSwapChain, GetNumberOfSwapChains and the device's
//!   GetBackBuffer still see only the implicit one, as com.rs answers.
//! - **PRESENT_COMMIT** (com.rs SwapChain9 present after its pacer, and ndll swapchain.rs's
//!   present): never blocks on the frame latency: when the Present would wait it stops with
//!   [Stop::Fence] before anything is recorded and the retry records. The executor's kick for a
//!   window goes through the recorder's async kick ([crate::exec::defer_kick]), which
//!   ctx::call::finish turns into the WAKE tail's KICK slot. A removed device answers
//!   D3DERR_DEVICELOST (D3DERR_DEVICEHUNG for 9Ex) and gets the d9 block's REMOVED word.

use vmmate_d3d_w64abi::d9;

use crate::call::{Res, Stop, hr};
use crate::d9dev::{
    self, D3DERR_INVALIDCALL, Obj9, PP_WORDS, SwapChain9, chain_images, chain_surfaces, new_object,
    parts, present_params,
};
use crate::d9state::{fs_block, object, put_face};
use crate::guest::Guest;
use crate::objects::Obj;
use crate::table::{Guard, Handle, Kind, Table};

/// D3DERR_DEVICELOST.
pub const D3DERR_DEVICELOST: u32 = 0x8876_0868;
/// D3DERR_DEVICEHUNG (Direct3D 9Ex).
pub const D3DERR_DEVICEHUNG: u32 = 0x8876_0874;
/// S_PRESENT_MODE_CHANGED (d3d9-tables-n.md NL-5a).
pub const S_PRESENT_MODE_CHANGED: u32 = 0x0876_0877;
/// D3DSWAPEFFECT_DISCARD.
const SWAPEFFECT_DISCARD: u32 = 1;

/// What a removed device's Present answers (com.rs removed_hr).
pub fn removed_hr(ex: bool) -> u32 {
    if ex {
        D3DERR_DEVICEHUNG
    } else {
        D3DERR_DEVICELOST
    }
}

/// IDirect3DDevice9::CreateAdditionalSwapChain(pp, out)'s native half.
pub(crate) fn create_additional_swap_chain(
    g: &impl Guest,
    guard: &mut Guard<'_>,
    a: &[u32],
) -> Res {
    let (at, out) = (a[0], a[1]);
    if at == 0 || out == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let mut params = d9dev::read_present_params(g, at)?;
    g.write_u32(out, 0)?;
    let Some((d, _)) = parts(guard) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let (ex, focus) = (d.ex, d.creation[2]);
    let Some([_, _, fs_window]) = fs_block(g, d.block) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    if params[8] == 0 || fs_window != 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let hwnd = if params[7] == 0 { focus } else { params[7] };
    let mut pp = present_params(&params);
    let client = if pp.width == 0 || pp.height == 0 {
        let (w, h) = crate::swapchain::window_size(hwnd)?.unwrap_or((0, 0));
        [0, 0, w as i32, h as i32]
    } else {
        [0; 4]
    };
    crate::d3d9::rules9::fill_present_params(&mut pp, || client);
    params[..4].copy_from_slice(&[pp.width, pp.height, pp.format, pp.count]);
    let filled: Vec<u8> = params[..4].iter().flat_map(|w| w.to_le_bytes()).collect();
    g.write(at, &filled)?;
    if let Err(e) = crate::d3d9::rules9::check_present_params(&pp, ex) {
        return Ok(e as u32);
    }
    let mut stored = params;
    stored[7] = hwnd;
    let mut no_ds: [u32; PP_WORDS] = stored;
    no_ds[9] = 0;
    let dom = guard.handle();
    let Some((d, mut objs)) = parts(guard) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let (buffers, _) = match chain_images(d, &no_ds) {
        Ok(x) => x,
        Err(e) => return Ok(e),
    };
    let slab = d.slab.clone();
    let sc = Obj9::SwapChain(Box::new(SwapChain9 {
        params: stored,
        buffers: buffers.clone(),
        auto_ds: None,
        implicit: false,
        surfaces: Vec::new(),
        ds: None,
    }));
    let (h, face) = match new_object(g, &slab, &mut objs, dom, Kind::SwapChain9, sc) {
        Ok(x) => x,
        Err(e) => return Ok(e),
    };
    match chain_surfaces(g, &slab, &mut objs, h, &buffers, None) {
        Ok((surfaces, _)) => {
            if let Some(Obj::D9(Obj9::SwapChain(s))) = objs.get_mut(h, Kind::SwapChain9) {
                s.surfaces = surfaces;
            }
        }
        Err(e) => {
            if guard.objs().release(h) == Some(0) {
                d9dev::release_locked(g, guard, h);
            }
            return Ok(e);
        }
    }
    put_face(g, out, face);
    Ok(hr::S_OK)
}

/// PRESENT_COMMIT(args[0]: the [d9::present] record).
pub(crate) fn present_commit(t: &Table, g: &impl Guest, guard: &mut Guard<'_>, a: &[u32]) -> Res {
    use d9::present as p;
    let rec = g.read_words::<{ (p::LEN / 4) as usize }>(a[0])?;
    let w = |off: u32| rec[(off / 4) as usize];
    let sc: Option<Handle> = match w(p::SWAP_CHAIN) {
        0 => parts(guard).and_then(|(d, _)| d.swap_chains.first().copied()),
        face => object(t, g, guard, face, &[Kind::SwapChain9], D3DERR_INVALIDCALL).ok(),
    };
    let Some(sc) = sc else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let Some((bb, discard)) = (match guard.objs().get(sc, Kind::SwapChain9) {
        Some(Obj::D9(Obj9::SwapChain(s))) => s
            .buffers
            .first()
            .map(|b| (b.clone(), s.params[6] == SWAPEFFECT_DISCARD)),
        _ => None,
    }) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let ramp = if crate::gamma::enabled() && w(p::GAMMA) != 0 {
        let mut b = [0u8; crate::gamma::ENTRIES * 2];
        g.read(w(p::GAMMA), &mut b)?;
        let mut r = [0u16; crate::gamma::ENTRIES];
        for (v, c) in r.iter_mut().zip(b.as_chunks::<2>().0) {
            *v = u16::from_le_bytes(*c);
        }
        Some(r)
    } else {
        None
    };
    let Some((d, _)) = parts(guard) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let Some(r) = d.recorder.as_mut() else {
        return Ok(D3DERR_INVALIDCALL);
    };
    if r.gpu_removed() {
        d9dev::mark_removed(g, d.block);
        return Ok(removed_hr(d.ex));
    }
    let Some([_, fs_flags, _]) = fs_block(g, d.block) else {
        return Ok(D3DERR_DEVICELOST);
    };
    if w(p::FRAMES) != 0 {
        r.set_frames_in_flight(w(p::FRAMES));
    }
    if let Some(fence) = r.next_present_wait() {
        return Err(Stop::Fence(fence, d.wait_handle));
    }
    if bb.samples > 1 {
        d.core.present_discard = discard && crate::d3d9::msaa_discard();
    }
    let hwnd = u64::from(w(p::HWND));
    if crate::gamma::enabled() {
        r.set_gamma(hwnd, ramp.as_ref());
    }
    let src =
        (w(p::HAS_SRC) != 0).then(|| std::array::from_fn(|i| w(p::SRC + 4 * i as u32) as i32));
    r.time_present_waits(crate::pwait::on());
    d.core
        .present(r, &bb, hwnd, w(p::SYNC).min(4), src, w(p::STRETCH) != 0);
    if d.ex && fs_flags & d9::fs_flags::MODE_CHANGED != 0 {
        return Ok(S_PRESENT_MODE_CHANGED);
    }
    Ok(hr::S_OK)
}

#[cfg(test)]
#[path = "d9present_tests.rs"]
mod tests;
