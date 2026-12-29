//! VMMATE_D3D9_COMPAT (block D9a, docs/designs/d3d9-compat.md) on the COM side: the caps,
//! D3D9Ex system-memory resources on app memory, and the per-method call counters
//! (VMMATE_D3D_CALLS). No device, no executor: run under Linux Wine (linux-pregate.sh "tests
//! d3d under wine", x86_64 and i686).

use super::*;

/// The switch adds point and linear vertex texture filters (no anisotropy) and changes nothing
/// else.
#[test]
fn compat_caps_add_vertex_texture_filters_only() {
    for floor in [false, true] {
        let off = caps_for(floor);
        assert_eq!(off.VertexTextureFilterCaps, 0);
        let mut on = off;
        compat_caps(&mut on);
        assert_eq!(on.VertexTextureFilterCaps, on.VolumeTextureFilterCaps);
        assert_eq!(on.VertexTextureFilterCaps & !on.TextureFilterCaps, 0);
        assert_ne!(on.VertexTextureFilterCaps, 0);
        on.VertexTextureFilterCaps = 0;
        assert_eq!(format!("{on:?}"), format!("{off:?}"));
    }
}

fn sysmem_image(kind: ImageKind, f: u32, w: u32, h: u32) -> Image {
    let g = Arc::new(Graveyard::default());
    c::create_image(
        None,
        &g,
        ImageDesc {
            kind,
            d3dfmt: f,
            width: w,
            height: h,
            depth: 1,
            levels: 1,
            usage: 0,
            pool: c::pool::SYSTEMMEM,
            samples: 1,
            lockable: false,
        },
    )
    .expect("system-memory texture")
}

/// d3d9-tables-o.md OM-6, OM-6a, OM-6b (OM-T6): a system-memory texture or offscreen surface
/// created on the app's memory locks at that pointer and shows what the app wrote there.
/// Without the switch the image keeps its own copy (the behaviour of before). On application
/// memory a texture's pitch is the width times the bytes per texel, an offscreen surface's
/// OM-1's. A NULL *pSharedHandle is refused, with and without the switch.
#[test]
fn system_memory_on_app_memory_follows_the_switch() {
    let on_app = |on: bool, kind: ImageKind, f: u32, (w, h): (u32, u32)| {
        c::COMPAT_TEST.with(|s| s.set(Some(on)));
        let mem: &'static mut [u8] = Box::leak(vec![0xabu8; 64].into_boxed_slice());
        let base = mem.as_mut_ptr();
        let img = sysmem_image(kind, f, w, h);
        let mut sh = HANDLE(base.cast());
        app_memory(&img, &mut sh);
        let (p, pitch, _) = img.lock(None, 0, None, 0).expect("lock");
        c::COMPAT_TEST.with(|s| s.set(None));
        // SAFETY: p points at the locked level, the app's or the image's copy.
        (p == base, pitch, unsafe { *p })
    };
    for kind in [ImageKind::Texture, ImageKind::Offscreen] {
        for on in [false, true] {
            let (at_app, pitch, first) = on_app(on, kind, d3dfmt::A8R8G8B8, (4, 2));
            assert_eq!(at_app, on, "{kind:?} lock pointer, switch {on}");
            assert_eq!(pitch, 16, "{kind:?} switch {on}");
            assert_eq!(first, if on { 0xab } else { 0 }, "{kind:?} switch {on}");
        }
    }
    let tex = on_app(true, ImageKind::Texture, d3dfmt::R5G6B5, (5, 4));
    assert_eq!((tex.0, tex.1), (true, 10), "R5G6B5 texture on app memory");
    let off = on_app(true, ImageKind::Offscreen, d3dfmt::R5G6B5, (5, 4));
    assert_eq!(
        (off.0, off.1),
        (true, 12),
        "R5G6B5 offscreen surface on app memory"
    );
    for (t, levels) in [(rules::Shared::Texture, 1), (rules::Shared::Offscreen, 1)] {
        for on in [false, true] {
            c::COMPAT_TEST.with(|s| s.set(Some(on)));
            let r = rules::check_shared(
                t,
                c::pool::SYSTEMMEM,
                levels,
                shared_handle_set(&mut HANDLE::default()),
                true,
            );
            c::COMPAT_TEST.with(|s| s.set(None));
            assert_eq!(
                r,
                Err(c::D3DERR_INVALIDCALL),
                "{t:?} NULL *pSharedHandle, switch {on}"
            );
        }
    }
}

/// d3d9-tables-o.md OM-6b: a whole-level copy out of application memory goes row by row
/// between the two pitches (UpdateSurface, UpdateTexture).
#[test]
fn app_memory_rows_copy_between_pitches() {
    c::COMPAT_TEST.with(|s| s.set(Some(true)));
    let mem: &'static mut [u8] = Box::leak((0..40u8).collect::<Vec<_>>().into_boxed_slice());
    let src = sysmem_image(ImageKind::Texture, d3dfmt::R5G6B5, 5, 4);
    let mut sh = HANDLE(mem.as_mut_ptr().cast());
    app_memory(&src, &mut sh);
    c::COMPAT_TEST.with(|s| s.set(None));
    let mut r = Recorder::new_host().expect("recorder");
    let dst = sysmem_image(ImageKind::Texture, d3dfmt::R5G6B5, 5, 4);
    dst.copy_from_cpu(&mut r, &src, 0, 0, None, false)
        .expect("copy");
    let (p, pitch, _) = dst.lock(None, 0, None, 0).expect("lock");
    assert_eq!(pitch, 12);
    for y in 0..4usize {
        // SAFETY: the locked level, 12-byte rows.
        let row = unsafe { std::slice::from_raw_parts(p.add(y * 12), 10) };
        let want: Vec<u8> = (y as u8 * 10..y as u8 * 10 + 10).collect();
        assert_eq!(row, &want[..], "row {y}");
    }
}

/// VMMATE_D3D_CALLS: every hooked method has one counter; a counted call shows up in the
/// cumulative `calls:` line by its COM name.
#[test]
fn call_counters_name_every_index() {
    let mut names = generated::CALL_NAMES.to_vec();
    names.sort_unstable();
    let n = names.len();
    names.dedup();
    assert_eq!(names.len(), n, "one counter per method name");
    assert!(names.contains(&"IDirect3DDevice9::DrawIndexedPrimitive"));
    assert!(names.contains(&"IDirect3D9::CheckDeviceFormat"));
    CALLS_STATE.store(2, Ordering::Relaxed);
    let i = generated::CALL_NAMES
        .iter()
        .position(|m| *m == "IDirect3DDevice9::SetVertexShaderConstantF")
        .expect("counted method");
    let before = CALLS[i].load(Ordering::Relaxed);
    count_call(i);
    count_call(i);
    count_call(usize::MAX);
    assert_eq!(CALLS[i].load(Ordering::Relaxed), before + 2);
    let line = crate::com::calltrace::counts_line_of(call_counts());
    assert!(
        line.contains(&format!(
            "IDirect3DDevice9::SetVertexShaderConstantF={}",
            before + 2
        )),
        "{line}"
    );
}
