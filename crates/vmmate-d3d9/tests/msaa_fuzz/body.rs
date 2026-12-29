// The fuzz body of vmmate-d3d9's multisampling and depth-texture rules (block M9), shared by
// the cargo-fuzz target (fuzz-msaa/) and the i686 driver under wine32 (tests/msaa_fuzz32.rs).
// Inputs are an app's arguments: format, multisample type and quality, usage, resource type,
// present flags. No panic, no overflow (run with -a), and the answers stay consistent.

use vmmate_d3d9::format::{self, d3dfmt};
use vmmate_d3d9::msaa;
use vmmate_d3d9::resource::{self, CreateDesc, Kind};

const FORMATS: [u32; 20] = [
    d3dfmt::A8R8G8B8,
    d3dfmt::X8R8G8B8,
    d3dfmt::R5G6B5,
    d3dfmt::A16B16G16R16F,
    d3dfmt::D16,
    d3dfmt::D16_LOCKABLE,
    d3dfmt::D24S8,
    d3dfmt::D24X8,
    d3dfmt::D32F_LOCKABLE,
    d3dfmt::DXT1,
    d3dfmt::DXT5,
    d3dfmt::INTZ,
    d3dfmt::DF16,
    d3dfmt::DF24,
    d3dfmt::RESZ,
    d3dfmt::NULL,
    d3dfmt::ATI2,
    d3dfmt::YUY2,
    d3dfmt::P8,
    d3dfmt::UNKNOWN,
];

fn word(d: &[u8], i: usize) -> u32 {
    let mut b = [0u8; 4];
    for (k, x) in b.iter_mut().enumerate() {
        *x = d.get(i * 4 + k).copied().unwrap_or(0);
    }
    u32::from_le_bytes(b)
}

pub fn run(data: &[u8]) {
    if data.len() < 8 {
        return;
    }
    let sel = word(data, 0);
    let f = if sel & 0x8000_0000 != 0 {
        word(data, 6)
    } else {
        FORMATS[(sel as usize) % FORMATS.len()]
    };
    // small types and qualities most of the time, any value otherwise
    let ty = if sel & 0x4000_0000 != 0 { word(data, 1) } else { word(data, 1) % 20 };
    let quality = if sel & 0x2000_0000 != 0 { word(data, 2) } else { word(data, 2) % 4 };
    let usage = word(data, 3);
    let rtype = word(data, 4) % 9;
    let flags = word(data, 5);

    // CheckDeviceMultiSampleType: every (type, quality < levels) it answers creates, with a
    // count the device has; what it refuses never creates
    match msaa::check_multisample_type(f, ty) {
        Ok(levels) => {
            assert!((1..=16).contains(&levels));
            for q in 0..levels {
                let n = msaa::samples(f, ty, q).expect("an answered type creates");
                assert!(n == 1 || msaa::COUNTS & 1 << (n - 1) != 0);
            }
            if ty != msaa::ms::NONE {
                assert!(msaa::samples(f, ty, levels).is_err());
            }
        }
        Err(e) => {
            assert!(e == resource::D3DERR_NOTAVAILABLE || e == resource::D3DERR_INVALIDCALL);
            if ty != msaa::ms::NONE {
                assert!(msaa::samples(f, ty, 0).is_err());
            }
        }
    }
    if let Ok(n) = msaa::samples(f, ty, quality) {
        assert!(n == 1 || msaa::COUNTS & 1 << (n - 1) != 0);
        assert!(n == 1 || msaa::multisamples(f));
    }
    let swap_effect = usage & 7;
    if let Ok(n) = msaa::swap_chain_samples(f, ty, quality, flags, swap_effect) {
        assert!(ty == msaa::ms::NONE || flags & msaa::LOCKABLE_BACKBUFFER == 0);
        assert!(ty == msaa::ms::NONE || swap_effect == 1);
        assert_eq!(Ok(n), msaa::samples(f, ty, quality));
    }

    // CheckDeviceFormat / Create* with and without the switch: off is the plain rule, and on
    // differs only for the formats the switch adds
    let off = resource::check_device_format(usage, rtype, f);
    assert_eq!(off, resource::check_device_format_ext(usage, rtype, f, format::Ext::msaa(false)));
    let on = resource::check_device_format_ext(usage, rtype, f, format::Ext::msaa(true));
    if format::depth_texture(f).is_none() && f != d3dfmt::RESZ {
        assert_eq!(on, off);
    }
    let kinds = [
        Kind::Texture,
        Kind::Cube,
        Kind::Volume,
        Kind::RenderTarget,
        Kind::DepthStencil,
        Kind::Offscreen,
    ];
    let d = CreateDesc {
        kind: kinds[(word(data, 7) as usize) % kinds.len()],
        format: f,
        pool: word(data, 8) % 5,
        usage,
        width: word(data, 9) % 4097,
        height: word(data, 10) % 4097,
        depth: word(data, 11) % 9,
        levels: word(data, 12) % 16,
        ex: sel & 0x1000_0000 != 0,
    };
    let off = resource::check_create(&d);
    assert_eq!(off, resource::check_create_ext(&d, format::Ext::msaa(false)));
    let on = resource::check_create_ext(&d, format::Ext::msaa(true));
    if format::depth_texture(f).is_none() {
        assert_eq!(on, off);
    }
    // (scratch: d3d9-tables-o.md OC-4; system memory: OC-6)
    if on.is_ok() && d.pool == resource::pool::DEFAULT && format::depth_texture(f).is_some() {
        assert!(d.kind == Kind::Texture && d.usage & resource::usage::DEPTHSTENCIL != 0);
    }
    let _ = msaa::resz_target(f);
    let _ = format::info_ext(f, format::Ext::msaa(true)).map(|i| i.surface_bytes(d.width, d.height));
}
