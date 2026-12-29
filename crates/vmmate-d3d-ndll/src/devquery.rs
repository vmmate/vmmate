//! The device's query methods (W3b helper): CheckFormatSupport, CheckMultisampleQualityLevels{,1},
//! CheckFeatureSupport, GetFeatureLevel, GetCreationFlags, GetDeviceRemovedReason,
//! Set/GetExceptionMode, GetImmediateContext{,1,2,3}, ID3D11Device2::GetResourceTiling and
//! ID3D11Device4::Register/UnregisterDeviceRemovedEvent, with com.rs's answers (com.rs
//! check_format_support .. get_immediate_context1, caps11, zero_feature; dev11x.rs). The feature
//! structures are plain u32 words on i686. An out pointer that faults (null included) is an AV
//! tail, as the i686 vtable shim's unconditional write of a retval is.
//!
//! The switches com.rs reads are read the same way (VMMATE_D3D11_CAPS for the d3d11caps answers,
//! default next; VMMATE_D3D12_CAPS and VMMATE_D3D12_RASTER for the raster answers;
//! VMMATE_D3D11_DEFERRED_PAR for THREADING), and the executor's hello comes from the device's
//! recorder; vmmate-d3d's d3d11caps.rs (it links vmmate-d3d12) is mirrored by [Caps].

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::call::{Res, Stop, hr};
use crate::device::{immediate, lock_of, parts};
use crate::guest::{Fault, Guest};
use crate::resource::{probe_out, put_out};
use crate::table::{Handle, Kind, Table};

/// D3D11_FEATURE values com.rs answers.
pub mod feature {
    pub const THREADING: u32 = 0;
    pub const DOUBLES: u32 = 1;
    pub const FORMAT_SUPPORT: u32 = 2;
    pub const FORMAT_SUPPORT2: u32 = 3;
    pub const D3D10_X_HARDWARE_OPTIONS: u32 = 4;
    pub const D3D11_OPTIONS: u32 = 5;
    pub const ARCHITECTURE_INFO: u32 = 6;
    pub const D3D9_OPTIONS: u32 = 7;
    pub const SHADER_MIN_PRECISION_SUPPORT: u32 = 8;
    pub const D3D9_SHADOW_SUPPORT: u32 = 9;
    pub const D3D11_OPTIONS1: u32 = 10;
    pub const D3D9_SIMPLE_INSTANCING_SUPPORT: u32 = 11;
    pub const MARKER_SUPPORT: u32 = 12;
    pub const D3D9_OPTIONS1: u32 = 13;
    pub const D3D11_OPTIONS2: u32 = 14;
    pub const D3D11_OPTIONS3: u32 = 15;
    pub const GPU_VIRTUAL_ADDRESS_SUPPORT: u32 = 16;
    pub const D3D11_OPTIONS4: u32 = 17;
    pub const SHADER_CACHE: u32 = 18;
    pub const D3D11_OPTIONS5: u32 = 19;
}

/// The size in u32 words of each answered feature's D3D11_FEATURE_DATA_* (i686), by feature.
const WORDS: [u32; 20] = [2, 1, 2, 2, 1, 14, 1, 1, 2, 1, 4, 1, 1, 4, 8, 1, 2, 1, 1, 1];

/// D3D_FEATURE_LEVEL_11_0.
const FL_11_0: u32 = 0xb000;

/// D3D's TypedUAVLoadAdditionalFormats beyond R32 (d3d11caps.rs's TYPED_LOAD_FORMATS).
const TYPED_LOAD_FORMATS: [u32; 15] = [2, 3, 4, 10, 12, 14, 28, 30, 32, 54, 57, 59, 61, 62, 64];
/// D3D11_FORMAT_SUPPORT2_UAV_TYPED_LOAD / _STORE.
const UAV_TYPED_LOAD: u32 = 0x40;
const UAV_TYPED_STORE: u32 = 0x80;

/// A caps switch's mode is next (vmmate_d3d12::caps::Mode::parse_or_next: unset is next, 0 is
/// current, otherwise "next" or "legacy", anything else current).
fn next_mode(v: Option<&str>) -> bool {
    v.is_none_or(|s| s.trim() == "next")
}

/// VMMATE_D3D11_CAPS is next (com.rs's caps11_next; hostcaps::d3d11_mode, read once).
pub(crate) fn caps11_next() -> bool {
    static NEXT: OnceLock<bool> = OnceLock::new();
    *NEXT.get_or_init(|| next_mode(vmmate_brand::var("VMMATE_D3D11_CAPS").ok().as_deref()))
}

/// hostcaps::d3d11_raster: VMMATE_D3D12_CAPS is next and VMMATE_D3D12_RASTER on (read once).
fn d3d11_raster() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        next_mode(vmmate_brand::var("VMMATE_D3D12_CAPS").ok().as_deref())
            && crate::allon::on_value(vmmate_brand::var("VMMATE_D3D12_RASTER").ok().as_deref())
    })
}

/// deferred::par::env_mode() != 0: VMMATE_D3D11_DEFERRED_PAR is not 0 (read once).
fn deferred_par() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_D3D11_DEFERRED_PAR").ok().as_deref() != Some("0"))
}

/// d3d11caps::answers at a device's level and its executor's hello flags (None: no hello).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    pub next: bool,
    pub copy_with_overlap: bool,
    pub typed_uav_load_additional: bool,
    pub map_on_default_textures: bool,
}

impl Caps {
    pub fn new(next: bool, level: u32, hello: Option<u32>) -> Caps {
        use vmmate_gpucmd::hello_flags as f;
        let fl11 = level >= FL_11_0;
        let has = |bit: u32| hello.is_some_and(|h| h & bit != 0);
        Caps {
            next,
            copy_with_overlap: next && has(f::COPY_OVERLAP),
            typed_uav_load_additional: next && fl11 && has(f::READ_WRITE_TIER2),
            map_on_default_textures: next && fl11,
        }
    }

    /// d3d11caps::format_support2: typed loads added for the tier-2 formats stored typed.
    pub fn format_support2(&self, f: u32, today: u32) -> u32 {
        if self.typed_uav_load_additional
            && today & UAV_TYPED_STORE != 0
            && TYPED_LOAD_FORMATS.contains(&f)
        {
            today | UAV_TYPED_LOAD
        } else {
            today
        }
    }
}

/// What the device's lock gives the query methods.
struct Dev {
    level: u32,
    flags: u32,
    hello: Option<u32>,
}

/// The device's level, flags and hello (None: a stale, foreign or destroyed device).
fn dev_of(t: &Table, dev: Handle) -> Res<Option<Dev>> {
    let Some(mut guard) = lock_of(t, dev)? else {
        return Ok(None);
    };
    let Some((st, objs)) = parts(&mut guard) else {
        return Ok(None);
    };
    if objs.kind(dev) != Some(Kind::Device) {
        return Ok(None);
    }
    Ok(Some(Dev {
        level: st.level,
        flags: st.flags,
        hello: st
            .recorder
            .as_ref()
            .and_then(|r| r.gpu_hello())
            .map(|h| h.flags),
    }))
}

fn write_words(g: &impl Guest, out: u32, w: &[u32]) -> Result<(), Stop> {
    let bytes: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
    g.write(out, &bytes)?;
    Ok(())
}

/// ID3D11Device::CheckFormatSupport(format, out): what the executor creates and draws with;
/// E_FAIL (out untouched) for a format it does not support.
pub fn check_format_support(t: &Table, g: &impl Guest, dev: Handle, f: u32, out: u32) -> Res {
    let Some(d) = dev_of(t, dev)? else {
        return Ok(hr::E_INVALIDARG);
    };
    match crate::format::format_support_at(f, d.level) {
        0 => Ok(hr::E_FAIL),
        s => {
            g.write_u32(out, s)?;
            Ok(hr::S_OK)
        }
    }
}

/// ID3D11Device::CheckMultisampleQualityLevels(format, count, out).
pub fn check_multisample_quality_levels(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    f: u32,
    count: u32,
    out: u32,
) -> Res {
    let Some(d) = dev_of(t, dev)? else {
        return Ok(hr::E_INVALIDARG);
    };
    g.write_u32(
        out,
        crate::format::msaa_quality_levels_at(f, count, d.level),
    )?;
    Ok(hr::S_OK)
}

/// ID3D11Device2::CheckMultisampleQualityLevels1(format, count, flags, out): flags 0 as
/// CheckMultisampleQualityLevels; TILED_RESOURCE (1) answers 0 (no tiled resources).
pub fn check_multisample_quality_levels1(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    f: u32,
    count: u32,
    flags: u32,
    out: u32,
) -> Res {
    match flags {
        0 => check_multisample_quality_levels(t, g, dev, f, count, out),
        1 => {
            g.write_u32(out, 0)?;
            Ok(hr::S_OK)
        }
        _ => Ok(hr::E_INVALIDARG),
    }
}

/// ID3D11Device::CheckFeatureSupport(which, data, size): every feature com.rs answers, each
/// size checked against its structure (E_INVALIDARG otherwise, nothing written); an unknown
/// feature is E_INVALIDARG.
pub fn check_feature_support(
    t: &Table,
    g: &impl Guest,
    dev: Handle,
    which: u32,
    data: u32,
    size: u32,
) -> Res {
    use feature as f;
    if data == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    let Some(&words) = WORDS.get(which as usize) else {
        return Ok(hr::E_INVALIDARG);
    };
    if size != 4 * words {
        return Ok(hr::E_INVALIDARG);
    }
    if u64::from(data) + u64::from(size) > 1 << 32 {
        return Err(Stop::Av(Fault {
            addr: data,
            write: true,
        }));
    }
    let Some(d) = dev_of(t, dev)? else {
        return Ok(hr::E_INVALIDARG);
    };
    let caps = Caps::new(caps11_next(), d.level, d.hello);
    let mut w = vec![0u32; words as usize];
    match which {
        f::FORMAT_SUPPORT => {
            let s = crate::format::format_support_at(g.read_u32(data)?, d.level);
            g.write_u32(data + 4, s)?;
            return Ok(if s == 0 { hr::E_FAIL } else { hr::S_OK });
        }
        f::FORMAT_SUPPORT2 => {
            let format = g.read_u32(data)?;
            let s = caps.format_support2(format, crate::format::format_support2(format));
            g.write_u32(data + 4, s)?;
            return Ok(hr::S_OK);
        }
        f::D3D11_OPTIONS => {
            // DiscardAPIsSeenByDriver, ClearView, CopyWithOverlap, ConstantBufferPartialUpdate,
            // ConstantBufferOffsetting, MapNoOverwriteOnDynamicConstantBuffer / BufferSRV
            w[2] = caps.next.into();
            w[4] = caps.next.into();
            w[5] = caps.copy_with_overlap.into();
            w[6] = 1;
            w[7] = 1;
            w[8] = caps.next.into();
            w[9] = caps.next.into();
        }
        f::D3D10_X_HARDWARE_OPTIONS
        | f::ARCHITECTURE_INFO
        | f::D3D9_OPTIONS
        | f::D3D9_SHADOW_SUPPORT
        | f::D3D9_SIMPLE_INSTANCING_SUPPORT => w[0] = 1,
        // DriverConcurrentCreates; DriverCommandLists (deferred_use::command_lists)
        f::THREADING => w = vec![1, u32::from(caps.next || deferred_par())],
        // MapOnDefaultBuffers
        f::D3D11_OPTIONS1 => w[3] = (d.level >= FL_11_0).into(),
        // PSSpecifiedStencilRefSupported, TypedUAVLoadAdditionalFormats, MapOnDefaultTextures
        f::D3D11_OPTIONS2 => {
            w[0] = d3d11_raster().into();
            w[1] = caps.typed_uav_load_additional.into();
            w[5] = caps.map_on_default_textures.into();
        }
        // VPAndRTArrayIndexFromAnyShaderFeedingRasterizer (hostcaps::d3d11_vp_rt_index)
        f::D3D11_OPTIONS3 => {
            w[0] = (d3d11_raster()
                && d.hello
                    .is_some_and(|h| h & vmmate_gpucmd::hello_flags::RASTER_ORDER != 0))
            .into()
        }
        // doubles, min precision, markers, D3D9 options 1, GPU virtual addresses, options 4 and
        // 5, shader cache: "not supported", all zero
        _ => {}
    }
    write_words(g, data, &w)?;
    Ok(hr::S_OK)
}

/// ID3D11Device::GetFeatureLevel (0 for a destroyed device).
pub fn get_feature_level(t: &Table, dev: Handle) -> Res<u32> {
    Ok(dev_of(t, dev)?.map_or(0, |d| d.level))
}

/// ID3D11Device::GetCreationFlags.
pub fn get_creation_flags(t: &Table, dev: Handle) -> Res<u32> {
    Ok(dev_of(t, dev)?.map_or(0, |d| d.flags))
}

/// ID3D11Device::GetDeviceRemovedReason: S_OK until the device is removed, then the reason it
/// recorded, or DXGI_ERROR_DEVICE_HUNG once the executor removed it (`VMMATE_GPU_REMOVE_LATCH`,
/// as com.rs answers).
pub fn get_device_removed_reason(t: &Table, dev: Handle) -> Res<u32> {
    let Some(mut guard) = lock_of(t, dev)? else {
        return Ok(hr::S_OK);
    };
    Ok(parts(&mut guard).map_or(hr::S_OK, |(st, _)| {
        if st.removed == 0 && st.recorder.as_ref().is_some_and(|r| r.gpu_removed()) {
            hr::DXGI_ERROR_DEVICE_HUNG
        } else {
            st.removed
        }
    }))
}

/// ID3D11Device::SetExceptionMode: accepted and ignored, as com.rs does.
pub fn set_exception_mode(_flags: u32) -> u32 {
    hr::S_OK
}

/// ID3D11Device::GetExceptionMode: 0, as com.rs answers.
pub fn get_exception_mode() -> u32 {
    0
}

/// ID3D11Device::GetImmediateContext(out) and ID3D11Device1/2/3::GetImmediateContext1/2/3 (the
/// immediate context answers every context interface): the context with a native AddRef into
/// out; nothing for a null out.
pub fn get_immediate_context(t: &Table, g: &impl Guest, dev: Handle, out: u32) -> Result<(), Stop> {
    if out == 0 {
        return Ok(());
    }
    probe_out(g, out)?;
    let Some(mut guard) = lock_of(t, dev)? else {
        return Ok(());
    };
    if guard.objs().kind(dev) != Some(Kind::Device) {
        return Ok(());
    }
    if let Ok((_, face)) = immediate(g, &mut guard) {
        put_out(g, out, face);
    }
    Ok(())
}

/// ID3D11Device2::GetResourceTiling(resource, ntiles, packed, shape, nsub, first, subs): no
/// tiled resources (tier 0), so every out says the resource has no tiling.
pub fn get_resource_tiling(
    g: &impl Guest,
    ntiles: u32,
    packed: u32,
    shape: u32,
    nsub: u32,
) -> Result<(), Stop> {
    // D3D11_PACKED_MIP_DESC: two bytes, padding, two UINTs; D3D11_TILE_SHAPE: three UINTs
    for (at, words) in [(ntiles, 1), (packed, 3), (shape, 3), (nsub, 1)] {
        if at != 0 {
            write_words(g, at, &[0; 3][..words])?;
        }
    }
    Ok(())
}

/// ID3D11Device4::RegisterDeviceRemovedEvent(event, cookie): the device is never removed, so the
/// event is never set; a cookie is handed out for Unregister. A null or INVALID_HANDLE_VALUE
/// event is E_INVALIDARG.
pub fn register_device_removed_event(g: &impl Guest, event: u32, cookie: u32) -> Res {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    if event == 0 || event == u32::MAX {
        return Ok(hr::E_INVALIDARG);
    }
    // probed first, so a faulting cookie pointer uses up no cookie
    g.write_u32(cookie, 0)?;
    g.write_u32(cookie, NEXT.fetch_add(1, Ordering::Relaxed))?;
    Ok(hr::S_OK)
}

/// ID3D11Device4::UnregisterDeviceRemoved: nothing to do.
pub fn unregister_device_removed(_cookie: u32) {}

#[cfg(test)]
#[path = "devquery_tests.rs"]
mod tests;
