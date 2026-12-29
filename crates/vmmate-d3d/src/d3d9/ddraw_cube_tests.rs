//! docs/specs/d3d9-tables.md CU-2 and CU-4 through `IDirectDraw7::CreateSurface`: a 32-bit
//! process's cube map holds exactly the faces it names, CreateSurface returns the first of
//! them (+X, -X, +Y, -Y, +Z, -Z order), the root's attachments are the other named faces, and
//! GetAttachedSurface answers DDERR_NOTFOUND for the root's own face and every unnamed one; a
//! 64-bit process refuses the same requests with E_NOINTERFACE.

use super::*;

/// The faces of a cube map surface (its chain's face bits, or its own).
fn faces_of(p: *mut Surf) -> u32 {
    // SAFETY: a live surface of the test's own cube map.
    unsafe { (*p).st().desc.caps.caps2 & rules::DDSCAPS2_CUBEMAP_ALLFACES }
}

#[test]
fn cube_creates_only_the_named_faces() {
    let dd = DDraw::new(0) as P;
    // SAFETY: a live DirectDraw object; DDSCL_NORMAL needs no window.
    assert_eq!(
        unsafe { dd_set_coop(dd, HWND::default(), rules::DDSCL_NORMAL) },
        DD_OK
    );
    let f = rules::cube_face;
    for (faces, root) in [
        (f(0), f(0)),
        (f(5), f(5)),
        (f(0) | f(1) | f(4), f(0)),
        (f(3) | f(2), f(2)),
    ] {
        let mut d = Desc2::default();
        d.size = size_of::<Desc2>() as u32;
        d.flags = rules::DDSD_CAPS | rules::DDSD_WIDTH | rules::DDSD_HEIGHT;
        d.width = 32;
        d.height = 32;
        d.caps.caps = rules::DDSCAPS_TEXTURE | rules::DDSCAPS_COMPLEX | rules::DDSCAPS_SYSTEMMEMORY;
        d.caps.caps2 = rules::DDSCAPS2_CUBEMAP | faces;
        let mut out: P = null_mut();
        let hr = create_surface(dd, &d, &mut out);
        if cfg!(target_pointer_width = "64") {
            assert_eq!(hr, E_NOINTERFACE, "{faces:#x}");
            assert!(out.is_null());
            continue;
        }
        assert_eq!(hr, DD_OK, "{faces:#x}");
        let s = surf(out);
        assert_eq!(faces_of(s.ptr()), root, "{faces:#x}: the returned face");
        // one surface per named face, each with its own bit
        let chain = s.st().chain.clone();
        assert_eq!(chain.len(), faces.count_ones() as usize, "{faces:#x}");
        let made = chain.iter().fold(0, |m, &c| {
            let b = faces_of(c);
            assert_eq!(b.count_ones(), 1);
            assert_eq!(m & b, 0, "{faces:#x}: face {b:#x} twice");
            m | b
        });
        assert_eq!(made, faces);
        // EnumAttachedSurfaces' list: the other named faces
        let attached = s.st().attached.iter().fold(0, |m, &(a, _)| m | faces_of(a));
        assert_eq!(attached, faces & !root, "{faces:#x}");
        for i in 0..6 {
            let want = Caps2 {
                caps2: f(i),
                ..Default::default()
            };
            let mut a: P = null_mut();
            // SAFETY: a live surface and valid pointers.
            let hr = unsafe { s_get_attached(out, &want, &mut a) };
            if faces & f(i) != 0 && f(i) != root {
                assert_eq!(hr, DD_OK, "{faces:#x} face {i}");
                assert_eq!(faces_of(a as *mut Surf), f(i));
                s_release(a as *mut Surf);
            } else {
                assert_eq!(hr, DDERR_NOTFOUND, "{faces:#x} face {i}");
                assert!(a.is_null());
            }
        }
        assert_eq!(s_release(out as *mut Surf), 0);
    }
    dd_release(dd as *const DDraw);
}
