//! The device side of d3d9-tables.md section O as amended from Windows run 10 (d3d9-tables-o.md
//! O.8's case lists, at the level that needs no executor): CheckDeviceFormat's arguments, the
//! unlock and dirty-region answers, StretchRect's rectangles, priorities, the shared handle and
//! Clear's stencil flag. Run under Linux Wine (x86_64 and i686).

use super::*;

const IC: i32 = c::D3DERR_INVALIDCALL;
const NA: i32 = c::D3DERR_NOTAVAILABLE;

fn image(
    r: Option<&mut Recorder>,
    kind: ImageKind,
    f: u32,
    size: (u32, u32, u32),
    pool: u32,
) -> Image {
    let g = Arc::new(Graveyard::default());
    c::create_image(
        r,
        &g,
        ImageDesc {
            kind,
            d3dfmt: f,
            width: size.0,
            height: size.1,
            depth: size.2,
            levels: 1,
            usage: match kind {
                ImageKind::RenderTarget => c::usage::RENDERTARGET,
                ImageKind::DepthStencil => c::usage::DEPTHSTENCIL,
                _ => 0,
            },
            pool,
            samples: 1,
            lockable: false,
        },
    )
    .expect("image")
}

fn code<T>(r: Result<T>) -> i32 {
    r.map_or_else(|e| e.code().0, |_| 0)
}

/// OF-T1 (OF-1, OF-1a).
#[test]
fn check_device_format_arguments() {
    const XXXX: u32 = u32::from_le_bytes(*b"XXXX");
    let d: IDirect3D9Ex = Direct3D9 { ex: false }.into();
    let check = |adapter: u32, ty: i32, af: u32, rtype: i32, f: u32| {
        // SAFETY: a live interface.
        code(unsafe {
            d.CheckDeviceFormat(
                adapter,
                D3DDEVTYPE(ty),
                D3DFORMAT(af),
                0,
                D3DRESOURCETYPE(rtype),
                D3DFORMAT(f),
            )
        })
    };
    let (x8, a8) = (d3dfmt::X8R8G8B8, d3dfmt::A8R8G8B8);
    assert_eq!(check(1, 1, x8, 3, a8), IC);
    for ty in 1..=3 {
        assert_eq!(check(0, ty, d3dfmt::UNKNOWN, 3, a8), IC, "type {ty}");
        assert_eq!(check(0, ty, d3dfmt::UNKNOWN, 3, XXXX), IC, "type {ty}");
    }
    for af in [d3dfmt::UNKNOWN, x8, d3dfmt::DXT1] {
        assert_eq!(check(0, 4, af, 3, a8), 0, "NULLREF af {af:#x}");
        assert_eq!(check(0, 4, af, 3, XXXX), NA, "NULLREF af {af:#x}");
    }
    for ty in [0, 5] {
        assert_eq!(check(0, ty, x8, 3, a8), IC, "type {ty}");
    }
    for f in [a8, XXXX] {
        assert_eq!(check(0, 2, x8, 3, f), check(0, 1, x8, 3, f), "REF {f:#x}");
        assert_eq!(check(0, 3, x8, 3, f), NA, "SW {f:#x}");
    }
    assert_eq!(check(0, 1, x8, 3, a8), 0);
    for af in [a8, d3dfmt::DXT1, d3dfmt::D24S8] {
        assert_eq!(check(0, 1, af, 3, a8), NA, "HAL af {af:#x}");
        assert_eq!(check(0, 2, af, 3, a8), NA, "REF af {af:#x}");
    }
    for f in [a8, XXXX, d3dfmt::L8] {
        assert_eq!(
            check(0, 1, d3dfmt::R5G6B5, 3, f),
            check(0, 1, x8, 3, f),
            "{f:#x}"
        );
    }
    for rtype in [0, 6, 7, 8] {
        assert_eq!(check(0, 1, x8, rtype, a8), IC, "rtype {rtype}");
    }
}

/// OF-T1b (OF-1a, added 13 Nov 2026 from Windows run 17): on HAL and REF the four display
/// formats are adapter formats and every other value is NA; NULLREF does not look at it; SW is
/// NA with an adapter format that is no format.
#[test]
fn check_device_format_adapter_formats() {
    let d: IDirect3D9Ex = Direct3D9 { ex: false }.into();
    let check = |ty: i32, af: u32| {
        // SAFETY: a live interface.
        code(unsafe {
            d.CheckDeviceFormat(
                0,
                D3DDEVTYPE(ty),
                D3DFORMAT(af),
                0,
                D3DRESOURCETYPE(3),
                D3DFORMAT(d3dfmt::A8R8G8B8),
            )
        })
    };
    for ty in [1, 2] {
        for af in [d3dfmt::X1R5G5B5, d3dfmt::A2R10G10B10] {
            assert_eq!(check(ty, af), 0, "type {ty} af {af}");
        }
        for af in [d3dfmt::A1R5G5B5, 200, d3dfmt::X4R4G4B4] {
            assert_eq!(check(ty, af), NA, "type {ty} af {af}");
        }
    }
    assert_eq!(check(4, 200), 0, "NULLREF");
    assert_eq!(check(3, 200), NA, "SW");
}

/// OL-T1 (OL-1): UnlockRect on a level that is not locked, by interface and pool.
#[test]
fn unlock_of_an_unlocked_level() {
    let size = (8, 8, 1);
    for pool in [
        c::pool::MANAGED,
        c::pool::SYSTEMMEM,
        c::pool::SCRATCH,
        c::pool::DEFAULT,
    ] {
        let tex = image(None, ImageKind::Texture, d3dfmt::A8R8G8B8, size, pool);
        assert_eq!(
            tex.unlocked_answer(false),
            Ok(()),
            "texture level, pool {pool}"
        );
        let cube = image(None, ImageKind::Cube, d3dfmt::A8R8G8B8, size, pool);
        let via_cube = if pool == c::pool::DEFAULT {
            Err(IC)
        } else {
            Ok(())
        };
        assert_eq!(
            cube.unlocked_answer(true),
            via_cube,
            "cube texture, pool {pool}"
        );
        assert_eq!(
            cube.unlocked_answer(false),
            Err(IC),
            "cube face surface, pool {pool}"
        );
    }
    for (kind, f, pool, depth) in [
        (
            ImageKind::Offscreen,
            d3dfmt::A8R8G8B8,
            c::pool::SYSTEMMEM,
            1,
        ),
        (
            ImageKind::RenderTarget,
            d3dfmt::A8R8G8B8,
            c::pool::DEFAULT,
            1,
        ),
        (
            ImageKind::DepthStencil,
            d3dfmt::D16_LOCKABLE,
            c::pool::DEFAULT,
            1,
        ),
        (ImageKind::Volume, d3dfmt::A8R8G8B8, c::pool::MANAGED, 4),
    ] {
        let img = image(None, kind, f, (8, 8, depth), pool);
        assert_eq!(img.unlocked_answer(false), Err(IC), "{kind:?}");
    }
}

/// OL-T4 (OL-4): with a context out, the first UnlockRect on its surface succeeds; the second
/// is OL-1's answer, a default-pool offscreen surface apart; another level or face succeeds.
#[test]
fn unlock_while_a_context_is_out() {
    let answers = |kind: ImageKind, pool: u32| {
        let img = image(None, kind, d3dfmt::X8R8G8B8, (8, 8, 1), pool);
        *img.dc.lock().unwrap() = Some((0, 0, 0));
        img.dc_unlocked.store(false, Ordering::Relaxed);
        let a = [
            dc_unlock(&img, 0, false),
            dc_unlock(&img, 0, false),
            dc_unlock(&img, 1, false),
        ];
        *img.dc.lock().unwrap() = None;
        assert_eq!(dc_unlock(&img, 0, false), None, "no context out");
        a
    };
    let ok = Some(Ok(()));
    assert_eq!(answers(ImageKind::Texture, c::pool::MANAGED), [ok, ok, ok]);
    assert_eq!(
        answers(ImageKind::Offscreen, c::pool::SYSTEMMEM)[..2],
        [ok, Some(Err(IC))]
    );
    assert_eq!(
        answers(ImageKind::Cube, c::pool::MANAGED),
        [ok, Some(Err(IC)), ok]
    );
    assert_eq!(
        answers(ImageKind::Offscreen, c::pool::DEFAULT)[..2],
        [ok, ok]
    );
}

/// OL-T4a (OL-4, added 13 Nov 2026 from Windows run 17): a context out on level 0 of a managed
/// two-level texture, and on face +X of a managed cube texture. Through face -X's or level 1's
/// surface: LockRect IC, UnlockRect D3D_OK, then LockRect and UnlockRect as with no context
/// out, and one more UnlockRect OL-1's answer (D3D_OK on the texture's level, IC on the cube
/// face). The context's own level stays refused. GDI's draw and ReleaseDC need the device.
#[test]
fn another_level_or_face_is_freed_by_an_unlock() {
    for (kind, last) in [(ImageKind::Texture, Ok(())), (ImageKind::Cube, Err(IC))] {
        let g = Arc::new(Graveyard::default());
        let desc = ImageDesc {
            kind,
            d3dfmt: d3dfmt::X8R8G8B8,
            width: 8,
            height: 8,
            depth: 1,
            levels: 2,
            usage: 0,
            pool: c::pool::MANAGED,
            samples: 1,
            lockable: false,
        };
        let img = c::create_image(None, &g, desc).expect("image");
        assert_eq!(img.levels, 2);
        let other = if kind == ImageKind::Cube {
            img.levels
        } else {
            1
        };
        *img.dc.lock().unwrap() = Some((0, 0, 0));
        img.dc_unlocked.store(false, Ordering::Relaxed);
        assert!(dc_blocks_lock(&img, other), "{kind:?} lock");
        assert_eq!(
            dc_unlock(&img, other, false),
            Some(Ok(())),
            "{kind:?} unlock"
        );
        assert!(
            !dc_blocks_lock(&img, other),
            "{kind:?} lock after the unlock"
        );
        assert_eq!(dc_unlock(&img, other, false), None, "{kind:?} as usual");
        assert_eq!(img.unlocked_answer(false), last, "{kind:?} last unlock");
        // through IDirect3DTexture9 or IDirect3DCubeTexture9 (OL-4, amended 13 Nov 2026 from
        // Windows run 20): the same answers, but the last UnlockRect of a cube face is D3D_OK
        let via = kind == ImageKind::Cube;
        let next = if via { 3 * img.levels } else { 1 };
        img.dc_freed[next as usize].store(false, Ordering::Relaxed);
        assert!(dc_blocks_lock(&img, next), "{kind:?} via the texture: lock");
        assert_eq!(
            dc_unlock(&img, next, via),
            Some(Ok(())),
            "{kind:?} via the texture"
        );
        assert!(!dc_blocks_lock(&img, next));
        assert_eq!(dc_unlock(&img, next, via), None);
        assert_eq!(
            img.unlocked_answer(via),
            Ok(()),
            "{kind:?} via the texture: last"
        );
        assert!(dc_blocks_lock(&img, 0), "{kind:?} the context's own level");
        if kind == ImageKind::Cube {
            assert!(
                dc_blocks_lock(&img, 2 * img.levels),
                "another face not freed"
            );
        }
        *img.dc.lock().unwrap() = None;
        assert!(!dc_blocks_lock(&img, 0), "{kind:?} no context out");
    }
}

/// OL-T5 (OL-5, OL-5a): which rectangles and boxes AddDirtyRect and AddDirtyBox take.
#[test]
fn dirty_rectangles_and_boxes() {
    let rect = |left, top, right, bottom| RECT {
        left,
        top,
        right,
        bottom,
    };
    let ok = [rect(0, 0, 64, 32), rect(0, 0, 1, 1), rect(63, 31, 64, 32)];
    let bad = [
        rect(0, 0, 65, 32),
        rect(0, 0, 64, 33),
        rect(-1, 0, 4, 4),
        rect(0, -1, 4, 4),
        rect(4, 4, 4, 8),
        rect(8, 8, 4, 4),
        rect(64, 0, 70, 4),
    ];
    let tex = image(
        None,
        ImageKind::Texture,
        d3dfmt::A8R8G8B8,
        (64, 32, 1),
        c::pool::MANAGED,
    );
    assert_eq!(code(dirty_rect(&tex, 0, std::ptr::null())), 0);
    for r in &ok {
        assert_eq!(code(dirty_rect(&tex, 0, r)), 0, "{r:?}");
    }
    for r in &bad {
        assert_eq!(code(dirty_rect(&tex, 0, r)), IC, "{r:?}");
    }
    let cube = image(
        None,
        ImageKind::Cube,
        d3dfmt::A8R8G8B8,
        (32, 32, 1),
        c::pool::MANAGED,
    );
    let edge = [rect(0, 0, 32, 32), rect(31, 31, 32, 32)];
    let past = [rect(0, 0, 33, 32), rect(-1, 0, 4, 4), rect(4, 4, 4, 8)];
    for face in [0, 5] {
        assert_eq!(
            code(dirty_rect(&cube, face, std::ptr::null())),
            0,
            "face {face}"
        );
        for r in &edge {
            assert_eq!(code(dirty_rect(&cube, face, r)), 0, "face {face} {r:?}");
        }
        for r in &past {
            assert_eq!(code(dirty_rect(&cube, face, r)), IC, "face {face} {r:?}");
        }
    }
    for face in [6, 7, 0x7FFF_FFFF] {
        assert_eq!(
            code(dirty_rect(&cube, face, std::ptr::null())),
            IC,
            "face {face}"
        );
        for r in edge.iter().chain(&past) {
            assert_eq!(code(dirty_rect(&cube, face, r)), IC, "face {face} {r:?}");
        }
    }
    let vol = image(
        None,
        ImageKind::Volume,
        d3dfmt::A8R8G8B8,
        (8, 8, 8),
        c::pool::MANAGED,
    );
    assert_eq!(dirty_region(&vol, 0, None), Ok(()));
    for b in [[0, 0, 0, 8, 8, 8], [0, 0, 0, 1, 1, 1]] {
        assert_eq!(dirty_region(&vol, 0, Some(b)), Ok(()), "{b:?}");
    }
    for b in [
        [2, 2, 2, 2, 4, 4],
        [4, 0, 0, 2, 4, 4],
        [0, 0, 4, 4, 4, 2],
        [0, 0, 0, 9, 4, 4],
        [0, 0, 0, 4, 4, 9],
        [8, 8, 8, 12, 12, 12],
        [u32::MAX, 0, 0, 4, 4, 4],
    ] {
        assert_eq!(dirty_region(&vol, 0, Some(b)), Err(IC), "{b:?}");
    }
}

/// OL-5b's bookkeeping: a lock without D3DLOCK_NO_DIRTY_UPDATE makes the face dirty,
/// AddDirtyRect adds its rectangle and NULL the whole face, and clean() (a successful
/// UpdateTexture) leaves every face clean; a lower level's part is the region scaled down.
#[test]
fn dirty_regions_are_recorded() {
    let tex = image(
        None,
        ImageKind::Cube,
        d3dfmt::A8R8G8B8,
        (8, 8, 1),
        c::pool::SYSTEMMEM,
    );
    tex.clean();
    assert!(tex.dirty_boxes(0).is_empty());
    tex.lock_dirty(0, c::lock::NO_DIRTY_UPDATE, None);
    assert!(tex.dirty_boxes(0).is_empty(), "D3DLOCK_NO_DIRTY_UPDATE");
    let r = RECT {
        left: 0,
        top: 0,
        right: 4,
        bottom: 4,
    };
    assert_eq!(code(dirty_rect(&tex, 2, &r)), 0);
    assert_eq!(tex.dirty_boxes(2), [[0, 0, 0, 4, 4, 1]]);
    assert!(tex.dirty_boxes(0).is_empty(), "another face");
    let r = RECT {
        left: 6,
        top: 2,
        right: 7,
        bottom: 3,
    };
    assert_eq!(code(dirty_rect(&tex, 2, &r)), 0);
    // amended 13 Nov 2026 (OL-5b from Windows run 17): two rectangles are kept apart, where
    // this asserted their bounding box
    assert_eq!(
        tex.dirty_boxes(2),
        [[0, 0, 0, 4, 4, 1], [6, 2, 0, 7, 3, 1]],
        "kept apart"
    );
    assert_eq!(code(dirty_rect(&tex, 3, std::ptr::null())), 0);
    assert_eq!(tex.dirty_boxes(3), [[0, 0, 0, 8, 8, 1]]);
    tex.lock_dirty(0, 0, None);
    assert_eq!(tex.dirty_boxes(0), [[0, 0, 0, 8, 8, 1]]);
    tex.clean();
    assert!((0..6).all(|f| tex.dirty_boxes(f).is_empty()));
    // a lock of level 0 with a rectangle makes that rectangle dirty and nothing else; a box
    // inside one already held adds nothing, and the whole face replaces them
    tex.lock_dirty(0, 0, Some([4, 4, 0, 8, 8, 1]));
    tex.lock_dirty(0, 0, Some([5, 5, 0, 6, 6, 1]));
    assert_eq!(tex.dirty_boxes(0), [[4, 4, 0, 8, 8, 1]]);
    tex.add_dirty(0, None);
    assert_eq!(tex.dirty_boxes(0), [[0, 0, 0, 8, 8, 1]]);
    // the application grows the list: past the bound the boxes become their bounding box
    let wide = image(
        None,
        ImageKind::Texture,
        d3dfmt::A8R8G8B8,
        (256, 4, 1),
        c::pool::SYSTEMMEM,
    );
    // amended 13 Nov 2026 (OL-5b from Windows run 24): 31 rectangles are kept apart, and the
    // 32nd since the last copy makes the face dirty as a whole, where 64 were kept apart and
    // then merged into their bounding box
    wide.clean();
    for i in 0..31u32 {
        wide.add_dirty(0, Some([2 * i, 1, 0, 2 * i + 1, 2, 1]));
    }
    assert_eq!(wide.dirty_boxes(0).len(), 31);
    wide.add_dirty(0, Some([128, 0, 0, 129, 1, 1]));
    assert_eq!(wide.dirty_boxes(0), [[0, 0, 0, 256, 4, 1]], "32 rectangles");
    wide.clean();
    wide.add_dirty(0, Some([0, 0, 0, 1, 1, 1]));
    assert_eq!(
        wide.dirty_boxes(0),
        [[0, 0, 0, 1, 1, 1]],
        "counted from the last copy"
    );
    let tex = image(
        None,
        ImageKind::Texture,
        d3dfmt::A8R8G8B8,
        (8, 8, 1),
        c::pool::SYSTEMMEM,
    );
    assert_eq!(tex.region_at(0, [0, 0, 0, 4, 4, 1]), [0, 0, 0, 4, 4, 1]);
    assert_eq!(tex.region_at(1, [0, 0, 0, 4, 4, 1]), [0, 0, 0, 2, 2, 1]);
    assert_eq!(tex.region_at(2, [3, 3, 0, 5, 5, 1]), [0, 0, 0, 2, 2, 1]);
    assert_eq!(tex.region_at(3, [7, 7, 0, 8, 8, 1]), [0, 0, 0, 1, 1, 1]);
    let dxt = image(
        None,
        ImageKind::Texture,
        d3dfmt::DXT1,
        (16, 16, 1),
        c::pool::SYSTEMMEM,
    );
    assert_eq!(
        dxt.region_at(0, [5, 5, 0, 6, 6, 1]),
        [4, 4, 0, 8, 8, 1],
        "whole blocks"
    );
    assert_eq!(dxt.region_at(3, [0, 0, 0, 16, 16, 1]), [0, 0, 0, 2, 2, 1]);
}

/// OS-T2 (OS-2): StretchRect's rectangles on a 16 x 16 surface.
#[test]
fn stretch_rectangles() {
    let rect = |left, top, right, bottom| RECT {
        left,
        top,
        right,
        bottom,
    };
    assert_eq!(stretch_rect_of(None, 16, 16).ok(), Some([0, 0, 16, 16]));
    assert_eq!(
        stretch_rect_of(Some(&rect(0, 0, 4, 4)), 16, 16).ok(),
        Some([0, 0, 4, 4])
    );
    for r in [
        rect(0, 0, 0, 4),
        rect(4, 0, 2, 4),
        rect(0, 0, 17, 16),
        rect(0, 0, 16, 17),
        rect(-2, 0, 4, 4),
        rect(0, -2, 4, 4),
        rect(-8, -8, -1, -1),
    ] {
        assert_eq!(code(stretch_rect_of(Some(&r), 16, 16)), IC, "{r:?}");
    }
}

/// OP-T1 (OP-1, OP-1a, OP-1b): which pools keep a priority on each device.
#[test]
fn priorities_by_pool_and_device() {
    for ex in [false, true] {
        assert!(keeps_priority(c::pool::MANAGED, ex));
        assert_eq!(keeps_priority(c::pool::DEFAULT, ex), ex);
        assert!(!keeps_priority(c::pool::SYSTEMMEM, ex));
        assert!(!keeps_priority(c::pool::SCRATCH, ex));
        // a level surface's pool_of
        assert!(!keeps_priority(u32::MAX, ex));
    }
}

/// OC-T9 (OC-9), the device's part: a NULL *pSharedHandle is written after a default-pool
/// creation on Direct3D 9Ex, a non-NULL one is left alone, and shared_handle_set tells
/// rules::check_shared which of the two the call passed (OM-6a's refusal).
#[test]
fn shared_handle_is_written() {
    let img = tex16();
    let (mut a, mut b) = (HANDLE::default(), HANDLE::default());
    assert!(!shared_handle_set(&mut a));
    write_shared_handle(&mut a, TEX16, &img);
    write_shared_handle(&mut b, TEX16, &img);
    assert!(!a.0.is_null() && !b.0.is_null());
    assert_ne!(a, b);
    assert_ne!(a.0 as usize % 4, 0, "no kernel handle's value");
    assert!(shared_handle_set(&mut a));
    let kept = a;
    write_shared_handle(&mut a, TEX16, &img);
    assert_eq!(a, kept);
    write_shared_handle(std::ptr::null_mut(), TEX16, &img);
    assert!(!shared_handle_set(std::ptr::null_mut()));
    for t in [rules::Shared::Texture, rules::Shared::Offscreen] {
        let set = shared_handle_set(&mut HANDLE::default());
        assert_eq!(
            rules::check_shared(t, c::pool::SYSTEMMEM, 1, set, true),
            Err(IC),
            "{t:?}"
        );
    }
}

/// OD-T2a (OD-2a): D3DCLEAR_STENCIL on a depth buffer without stencil bits is an invalid call,
/// alone and with the other flags; on D24S8 the same calls succeed.
#[test]
fn clear_stencil_needs_stencil_bits() {
    let mut r = Recorder::new_host().expect("recorder");
    let g = Arc::new(Graveyard::default());
    let rt = Arc::new(image(
        Some(&mut r),
        ImageKind::RenderTarget,
        d3dfmt::A8R8G8B8,
        (4, 4, 1),
        c::pool::DEFAULT,
    ));
    let mut core = Core::new(g, 4, 4, false);
    core.set_render_target(0, Some((rt, 0)));
    let flags = [
        c::clear::STENCIL,
        c::clear::STENCIL | c::clear::TARGET,
        c::clear::STENCIL | c::clear::TARGET | c::clear::ZBUFFER,
    ];
    for (f, ok) in [
        (d3dfmt::D16, false),
        (d3dfmt::D16_LOCKABLE, false),
        (d3dfmt::D24S8, true),
    ] {
        let ds = Arc::new(image(
            Some(&mut r),
            ImageKind::DepthStencil,
            f,
            (4, 4, 1),
            c::pool::DEFAULT,
        ));
        core.set_depth_stencil(Some((ds, 0)));
        for fl in flags {
            let want = if ok { Ok(()) } else { Err(IC) };
            assert_eq!(
                core.clear(&mut r, &[], fl, 0, 1.0, 0),
                want,
                "{f:#x} flags {fl:#x}"
            );
        }
        assert_eq!(
            core.clear(&mut r, &[], c::clear::ZBUFFER, 0, 1.0, 0),
            Ok(()),
            "{f:#x} z only"
        );
    }
    core.set_depth_stencil(None);
    let z_target = c::clear::ZBUFFER | c::clear::TARGET;
    assert_eq!(
        core.clear(&mut r, &[], z_target, 0, 1.0, 0),
        Err(IC),
        "no depth buffer"
    );
}

/// OL-T3's cases of an image that cannot be locked (OL-3): GetDC refuses a level of a
/// default-pool texture that is not dynamic and a render target not created lockable, and takes
/// the dynamic texture and the lockable render target of the same format.
#[test]
fn getdc_refuses_an_image_that_cannot_be_locked() {
    let make = |kind: ImageKind, usage: u32, lockable: bool| {
        let g = Arc::new(Graveyard::default());
        c::create_image(
            None,
            &g,
            ImageDesc {
                kind,
                d3dfmt: d3dfmt::X8R8G8B8,
                width: 8,
                height: 8,
                depth: 1,
                levels: 1,
                usage,
                pool: c::pool::DEFAULT,
                samples: 1,
                lockable,
            },
        )
        .expect("image")
    };
    let rt = c::usage::RENDERTARGET;
    let cases = [
        (ImageKind::Texture, 0, false, true),
        (ImageKind::Texture, c::usage::DYNAMIC, false, false),
        (ImageKind::RenderTarget, rt, false, true),
        (ImageKind::RenderTarget, rt, true, false),
    ];
    for (kind, usage, lockable, refused) in cases {
        let img = make(kind, usage, lockable);
        assert_eq!(
            img.lock_ok, !refused,
            "{kind:?} usage {usage:#x} lockable {lockable}"
        );
        assert_eq!(
            dc_refused(&img),
            refused,
            "{kind:?} usage {usage:#x} lockable {lockable}"
        );
    }
}

/// OF-T1a (OF-1a, amended 13 Nov 2026, LIC-O-8): device types that are no member of
/// D3DDEVTYPE are invalid calls; SW with an UNKNOWN adapter format is IC, not NA; adapter 1 is
/// IC on NULLREF. No case for an unrecorded pair.
#[test]
fn check_device_format_other_device_types() {
    const XXXX: u32 = u32::from_le_bytes(*b"XXXX");
    let d: IDirect3D9Ex = Direct3D9 { ex: false }.into();
    let check = |adapter: u32, ty: i32, af: u32, f: u32| {
        // SAFETY: a live interface.
        code(unsafe {
            d.CheckDeviceFormat(
                adapter,
                D3DDEVTYPE(ty),
                D3DFORMAT(af),
                0,
                D3DRESOURCETYPE(3),
                D3DFORMAT(f),
            )
        })
    };
    for ty in [6, 7, 0x7FFF_FFFF, 0x8000_0000_u32 as i32] {
        for af in [d3dfmt::X8R8G8B8, d3dfmt::UNKNOWN] {
            for f in [d3dfmt::A8R8G8B8, XXXX] {
                assert_eq!(check(0, ty, af, f), IC, "type {ty:#x} af {af:#x} {f:#x}");
            }
        }
    }
    for f in [d3dfmt::A8R8G8B8, XXXX] {
        assert_eq!(check(0, 3, d3dfmt::UNKNOWN, f), IC, "SW {f:#x}");
        assert_eq!(
            check(1, 4, d3dfmt::X8R8G8B8, f),
            IC,
            "NULLREF adapter 1 {f:#x}"
        );
    }
}

/// A default-pool 16 x 16 X8R8G8B8 texture, as a shared handle's description.
const TEX16: SharedDesc = (0, d3dfmt::X8R8G8B8, (16, 16, 1));

/// A resource of [`TEX16`]'s description.
fn tex16() -> Arc<Image> {
    Arc::new(image(
        None,
        ImageKind::Texture,
        d3dfmt::X8R8G8B8,
        (16, 16, 1),
        c::pool::DEFAULT,
    ))
}

/// OC-T9a (OC-9a (a), amended 13 Nov 2026 from Windows run 17), at the level that needs no
/// Direct3D 9Ex device: with *pSharedHandle holding the address of a 64 KiB block of 0xA5, each
/// of the six kinds is E_INVALIDARG, the handle keeps the address and the block stays all 0xA5;
/// default-pool buffers are NA. The creations through the Ex device, and that nothing is
/// created, need the executor (Mac).
#[test]
fn a_shared_handle_that_names_nothing_is_refused() {
    const E_INVALIDARG_: i32 = 0x8007_0057_u32 as i32;
    let block = vec![0xA5u8; 64 * 1024];
    let addr = HANDLE(block.as_ptr() as *mut c_void);
    let mut h = addr;
    for kind in 0..6u8 {
        let desc = (kind, d3dfmt::X8R8G8B8, (16, 16, 1));
        assert_eq!(
            code(open_shared(&mut h, desc)),
            E_INVALIDARG_,
            "kind {kind}"
        );
        assert_eq!(h, addr, "kind {kind}");
    }
    assert_eq!(
        rules::check_shared(rules::Shared::Buffer, c::pool::DEFAULT, 1, true, true),
        Err(NA)
    );
    write_shared_handle(&mut h, TEX16, &tex16());
    assert_eq!(h, addr);
    assert!(block.iter().all(|&b| b == 0xA5));
}

/// OC-T9b (OC-9a (b), added 13 Nov 2026 from Windows run 17): the value written at a creation
/// with a NULL *pSharedHandle, passed back with the same description, creates a new resource
/// (Ok, the handle not written again); with 8 x 8 or with A8R8G8B8 it is E_INVALIDARG. After the
/// texture and every resource opened from the value are released, the value is E_INVALIDARG
/// (retained, NEEDS-SOURCE: valid while a resource it names lives; amended 13 Nov 2026 from
/// Windows run 24).
#[test]
fn a_shared_handle_this_process_wrote_opens_its_own_description() {
    const E_INVALIDARG_: i32 = 0x8007_0057_u32 as i32;
    let mut h = HANDLE::default();
    assert_eq!(code(open_shared(&mut h, TEX16)), 0, "NULL: a creation");
    let first = tex16();
    write_shared_handle(&mut h, TEX16, &first);
    let written = h;
    assert!(!written.0.is_null());
    assert_eq!(code(open_shared(&mut h, TEX16)), 0);
    let second = tex16();
    write_shared_handle(&mut h, TEX16, &second);
    assert_eq!(h, written, "not written again");
    let small = (0, d3dfmt::X8R8G8B8, (8, 8, 1));
    let other = (0, d3dfmt::A8R8G8B8, (16, 16, 1));
    let cube = (1, d3dfmt::X8R8G8B8, (16, 16, 1));
    for desc in [small, other, cube] {
        assert_eq!(code(open_shared(&mut h, desc)), E_INVALIDARG_, "{desc:?}");
        assert_eq!(h, written);
    }
    // the value names something while a resource it was written or opened for lives
    drop(first);
    assert_eq!(code(open_shared(&mut h, TEX16)), 0, "the opened one lives");
    drop(second);
    assert_eq!(
        code(open_shared(&mut h, TEX16)),
        E_INVALIDARG_,
        "both released"
    );
}

/// OC-T9 and OC-T9a, the out pointer (OC-9, OC-9a, amended 13 Nov 2026 from Windows run 20): a
/// creation with a non-NULL pSharedHandle that fails has set the out pointer to NULL. Without
/// Direct3D 9Ex always; on Direct3D 9Ex with *pSharedHandle pointing at memory, except a
/// texture, cube texture, volume texture or buffer in the managed pool, which keeps the value;
/// a NULL pSharedHandle, and on Direct3D 9Ex a NULL *pSharedHandle, leave it alone. The
/// creations themselves need the executor (Mac).
#[test]
fn a_failing_shared_creation_sets_the_out_pointer_to_null() {
    let block = [0xA5u8; 64];
    let out_after = |sh: *mut HANDLE, ex: bool, managed_keeps: bool| {
        let mut slot = 0x5A5A_5A5A_usize as *mut c_void;
        // SAFETY: an OutRef of an interface is a transparent pointer to an interface pointer;
        // the slot is never released as an interface.
        let out: OutRef<IDirect3DTexture9> = unsafe { std::mem::transmute(&mut slot) };
        null_out_for_shared(&out, sh, ex, managed_keeps);
        slot as usize
    };
    let mut memory = HANDLE(block.as_ptr() as *mut c_void);
    let mut null = HANDLE::default();
    for keeps in [false, true] {
        assert_eq!(out_after(&mut memory, false, keeps), 0, "without 9Ex");
        assert_eq!(
            out_after(&mut null, false, keeps),
            0,
            "without 9Ex, NULL handle"
        );
        assert_eq!(out_after(std::ptr::null_mut(), false, keeps), 0x5A5A_5A5A);
        assert_eq!(
            out_after(&mut null, true, keeps),
            0x5A5A_5A5A,
            "9Ex, NULL handle"
        );
    }
    assert_eq!(out_after(&mut memory, true, false), 0, "9Ex");
    assert_eq!(
        out_after(&mut memory, true, true),
        0x5A5A_5A5A,
        "9Ex, managed"
    );
    assert!(block.iter().all(|&b| b == 0xA5));
}

/// OC-9a (b) past many creations: a released resource's value is
/// dropped, so 5000 shared creations and releases leave a live resource's value opening and
/// the list no longer than the live shared resources.
#[test]
fn a_live_shared_handle_opens_after_many_released_ones() {
    let live = tex16();
    let mut h = HANDLE::default();
    write_shared_handle(&mut h, TEX16, &live);
    for _ in 0..5000 {
        let mut other = HANDLE::default();
        write_shared_handle(&mut other, TEX16, &tex16());
        assert_ne!(other, h);
    }
    let mut again = HANDLE::default();
    write_shared_handle(&mut again, TEX16, &tex16());
    assert_eq!(code(open_shared(&mut h, TEX16)), 0);
    assert!(
        SHARED.lock().unwrap().len() < 100,
        "released entries dropped"
    );
}
