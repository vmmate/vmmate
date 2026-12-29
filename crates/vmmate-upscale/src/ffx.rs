//! The AMD FidelityFX API 3.1 (`ffx_api.h`, `ffx_upscale.h`, `dx12/ffx_api_dx12.h`; MIT),
//! the C ABI of `amd_fidelityfx_dx12.dll`: descriptor structs chained through `pNext`,
//! told apart by a 64-bit type. Layouts are the 64-bit Windows ABI (x64 and ARM64EC: the
//! DLL is loaded by x64 games); the tests pin every offset we read.
//!
//! What we serve: the upscale effect (create, dispatch, the queries games ask first, destroy).
//! Frame generation and every other effect answer [`ret::ERROR_UNKNOWN_DESCTYPE`], which the
//! SDK's callers treat as "not available here".

use crate::Dispatch;
use crate::quality;
use core::ffi::c_void;

/// `ffxReturnCode_t` values.
pub mod ret {
    pub const OK: u32 = 0;
    pub const ERROR: u32 = 1;
    pub const ERROR_UNKNOWN_DESCTYPE: u32 = 2;
    pub const ERROR_RUNTIME_ERROR: u32 = 3;
    pub const ERROR_NO_PROVIDER: u32 = 4;
    pub const ERROR_MEMORY: u32 = 5;
    pub const ERROR_PARAMETER: u32 = 6;
}

/// Descriptor types (`ffxStructType_t`).
pub mod ty {
    pub const CREATE_CONTEXT_BACKEND_DX12: u64 = 0x0000_0002;
    pub const QUERY_GET_VERSIONS: u64 = 0x0000_0004;
    pub const OVERRIDE_VERSION: u64 = 0x0000_0005;
    pub const QUERY_GET_PROVIDER_VERSION: u64 = 0x0000_0006;
    pub const CREATE_CONTEXT_UPSCALE: u64 = 0x0001_0000;
    pub const DISPATCH_UPSCALE: u64 = 0x0001_0001;
    pub const QUERY_UPSCALE_RATIO_FROM_QUALITY: u64 = 0x0001_0002;
    pub const QUERY_UPSCALE_RENDER_RESOLUTION_FROM_QUALITY: u64 = 0x0001_0003;
    pub const QUERY_UPSCALE_JITTER_PHASE_COUNT: u64 = 0x0001_0004;
    pub const QUERY_UPSCALE_JITTER_OFFSET: u64 = 0x0001_0005;
    pub const DISPATCH_UPSCALE_GENERATE_REACTIVE_MASK: u64 = 0x0001_0006;
    pub const CONFIGURE_UPSCALE_KEYVALUE: u64 = 0x0001_0007;
    /// The effect id is the type's top 16 bits (upscale = 1, frame generation = 2, ...).
    pub fn effect(t: u64) -> u64 {
        (t >> 16) & 0xffff
    }
}

/// `FFX_UPSCALE_ENABLE_*` context flags.
pub mod flags {
    pub const HIGH_DYNAMIC_RANGE: u32 = 1 << 0;
    pub const DISPLAY_RESOLUTION_MOTION_VECTORS: u32 = 1 << 1;
    pub const MOTION_VECTORS_JITTER_CANCELLATION: u32 = 1 << 2;
    pub const DEPTH_INVERTED: u32 = 1 << 3;
    pub const DEPTH_INFINITE: u32 = 1 << 4;
    pub const AUTO_EXPOSURE: u32 = 1 << 5;
    pub const DYNAMIC_RESOLUTION: u32 = 1 << 6;
}

/// `ffxApiHeader`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Header {
    pub ty: u64,
    pub next: *mut Header,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Dims {
    pub width: u32,
    pub height: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Float2 {
    pub x: f32,
    pub y: f32,
}

/// `FfxApiResourceDescription` (unions flattened to their texture meaning).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ResourceDescription {
    pub ty: u32,
    pub format: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub mip_count: u32,
    pub flags: u32,
    pub usage: u32,
}

/// `FfxApiResource`: the native resource (an `ID3D12Resource*`) and its description.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Resource {
    pub resource: *mut c_void,
    pub description: ResourceDescription,
    pub state: u32,
}

/// `ffxCreateContextDescUpscale`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CreateUpscale {
    pub header: Header,
    pub flags: u32,
    pub max_render_size: Dims,
    pub max_upscale_size: Dims,
    pub message: *const c_void,
}

/// `ffxCreateBackendDX12Desc`.
#[repr(C)]
pub struct CreateBackendDx12 {
    pub header: Header,
    pub device: *mut c_void,
}

/// `ffxDispatchDescUpscale`.
#[repr(C)]
pub struct DispatchUpscale {
    pub header: Header,
    pub command_list: *mut c_void,
    pub color: Resource,
    pub depth: Resource,
    pub motion_vectors: Resource,
    pub exposure: Resource,
    pub reactive: Resource,
    pub transparency_and_composition: Resource,
    pub output: Resource,
    pub jitter_offset: Float2,
    pub motion_vector_scale: Float2,
    pub render_size: Dims,
    pub upscale_size: Dims,
    /// C `bool` read from game memory: a byte, nonzero = true (a Rust `bool` holding any
    /// other value than 0 or 1 would be undefined behaviour; review metalfx LOW-1).
    pub enable_sharpening: u8,
    pub sharpness: f32,
    pub frame_time_delta: f32,
    pub pre_exposure: f32,
    /// C `bool` from game memory, as `enable_sharpening`.
    pub reset: u8,
    pub camera_near: f32,
    pub camera_far: f32,
    pub camera_fov_angle_vertical: f32,
    pub view_space_to_meters_factor: f32,
    pub flags: u32,
}

/// `ffxQueryDescUpscaleGetUpscaleRatioFromQualityMode`.
#[repr(C)]
pub struct QueryRatio {
    pub header: Header,
    pub quality_mode: u32,
    pub out_ratio: *mut f32,
}

/// `ffxQueryDescUpscaleGetRenderResolutionFromQualityMode`.
#[repr(C)]
pub struct QueryRenderResolution {
    pub header: Header,
    pub display_width: u32,
    pub display_height: u32,
    pub quality_mode: u32,
    pub out_width: *mut u32,
    pub out_height: *mut u32,
}

/// `ffxQueryDescUpscaleGetJitterPhaseCount`.
#[repr(C)]
pub struct QueryPhaseCount {
    pub header: Header,
    pub render_width: u32,
    pub display_width: u32,
    pub out_phase_count: *mut i32,
}

/// `ffxQueryDescUpscaleGetJitterOffset`.
#[repr(C)]
pub struct QueryJitterOffset {
    pub header: Header,
    pub index: i32,
    pub phase_count: i32,
    pub out_x: *mut f32,
    pub out_y: *mut f32,
}

/// Longest `pNext` chain we follow (a loop in a game's chain must not hang us).
const MAX_CHAIN: usize = 16;

/// The descriptors of a chain, first to last.
///
/// # Safety
/// `first` is null or the head of a chain of live headers (the FFX API contract).
pub unsafe fn chain(first: *const Header) -> impl Iterator<Item = *const Header> {
    let mut p = first;
    let mut n = 0;
    core::iter::from_fn(move || {
        if p.is_null() || n == MAX_CHAIN {
            return None;
        }
        let cur = p;
        n += 1;
        // SAFETY: a live header (the caller's contract).
        p = unsafe { (*cur).next.cast_const() };
        Some(cur)
    })
}

/// The first descriptor of type `t` in a chain.
///
/// # Safety
/// As [`chain`].
pub unsafe fn find(first: *const Header, t: u64) -> Option<*const Header> {
    // SAFETY: as the caller's.
    unsafe { chain(first) }.find(|&h| unsafe { (*h).ty } == t)
}

/// A new upscale context's settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpscaleCreate {
    pub flags: u32,
    pub max_render: (u32, u32),
    pub max_upscale: (u32, u32),
    /// The `ID3D12Device*` of the DX12 backend descriptor (null if none was chained).
    pub device: *mut c_void,
}

/// Reads a create chain: an upscale context, or the return code for anything else.
///
/// # Safety
/// As [`chain`]; descriptors of the types we read have the layouts above.
pub unsafe fn parse_create(desc: *const Header) -> Result<UpscaleCreate, u32> {
    // SAFETY: as the caller's.
    let Some(h) = (unsafe { find(desc, ty::CREATE_CONTEXT_UPSCALE) }) else {
        return Err(ret::ERROR_UNKNOWN_DESCTYPE);
    };
    // SAFETY: a CREATE_CONTEXT_UPSCALE header heads an ffxCreateContextDescUpscale.
    let c = unsafe { &*h.cast::<CreateUpscale>() };
    // SAFETY: as the caller's (the same chain).
    let device = match unsafe { find(desc, ty::CREATE_CONTEXT_BACKEND_DX12) } {
        // SAFETY: a BACKEND_DX12 header heads an ffxCreateBackendDX12Desc.
        Some(b) => unsafe { (*b.cast::<CreateBackendDx12>()).device },
        None => core::ptr::null_mut(),
    };
    let max_render = (c.max_render_size.width, c.max_render_size.height);
    let max_upscale = (c.max_upscale_size.width, c.max_upscale_size.height);
    let ok = |(w, h): (u32, u32)| (1..=16384).contains(&w) && (1..=16384).contains(&h);
    if !ok(max_render) || !ok(max_upscale) {
        return Err(ret::ERROR_PARAMETER);
    }
    Ok(UpscaleCreate {
        flags: c.flags,
        max_render,
        max_upscale,
        device,
    })
}

/// One upscale dispatch: the native resources (`ID3D12Resource*`, null = none) and the
/// normalized settings.
#[derive(Clone, Copy, Debug)]
pub struct UpscaleDispatch {
    pub command_list: *mut c_void,
    pub color: *mut c_void,
    pub depth: *mut c_void,
    pub motion: *mut c_void,
    pub exposure: *mut c_void,
    pub reactive: *mut c_void,
    pub output: *mut c_void,
    pub upscale_size: (u32, u32),
    pub dispatch: Dispatch,
}

/// Reads an upscale dispatch for a context created with `create`.
///
/// # Safety
/// As [`parse_create`].
pub unsafe fn parse_dispatch(
    desc: *const Header,
    create: &UpscaleCreate,
) -> Result<UpscaleDispatch, u32> {
    // SAFETY: as the caller's.
    let Some(h) = (unsafe { find(desc, ty::DISPATCH_UPSCALE) }) else {
        return Err(ret::ERROR_UNKNOWN_DESCTYPE);
    };
    // SAFETY: a DISPATCH_UPSCALE header heads an ffxDispatchDescUpscale.
    let d = unsafe { &*h.cast::<DispatchUpscale>() };
    if d.color.resource.is_null() || d.output.resource.is_null() {
        return Err(ret::ERROR_PARAMETER);
    }
    let f = create.flags;
    let render = (d.render_size.width, d.render_size.height);
    if render.0 == 0
        || render.1 == 0
        || render.0 > create.max_render.0
        || render.1 > create.max_render.1
    {
        return Err(ret::ERROR_PARAMETER);
    }
    let temporal = !d.depth.resource.is_null() && !d.motion_vectors.resource.is_null();
    Ok(UpscaleDispatch {
        command_list: d.command_list,
        color: d.color.resource,
        depth: d.depth.resource,
        motion: d.motion_vectors.resource,
        exposure: d.exposure.resource,
        reactive: d.reactive.resource,
        output: d.output.resource,
        upscale_size: (d.upscale_size.width, d.upscale_size.height),
        dispatch: Dispatch {
            temporal,
            render,
            jitter: (d.jitter_offset.x, d.jitter_offset.y),
            motion_scale: (d.motion_vector_scale.x, d.motion_vector_scale.y),
            pre_exposure: d.pre_exposure,
            reset: d.reset != 0,
            depth_reversed: f & flags::DEPTH_INVERTED != 0,
            auto_exposure: f & flags::AUTO_EXPOSURE != 0,
            hdr: f & flags::HIGH_DYNAMIC_RANGE != 0,
            motion_output_res: f & flags::DISPLAY_RESOLUTION_MOTION_VECTORS != 0,
            motion_jittered: f & flags::MOTION_VECTORS_JITTER_CANCELLATION != 0,
            dynamic: f & flags::DYNAMIC_RESOLUTION != 0 || render != create.max_render,
        },
    })
}

/// Answers an upscale query (writes through its out pointers); the return code.
///
/// # Safety
/// As [`chain`]; out pointers are null or writable (the FFX API contract).
pub unsafe fn answer_query(desc: *const Header) -> u32 {
    if desc.is_null() {
        return ret::ERROR_PARAMETER;
    }
    // SAFETY: a live header (the caller's contract) of one of the layouts below.
    unsafe {
        match (*desc).ty {
            ty::QUERY_UPSCALE_RATIO_FROM_QUALITY => {
                let q = &*desc.cast::<QueryRatio>();
                match quality::ffx_ratio(q.quality_mode) {
                    Some(r) if !q.out_ratio.is_null() => {
                        q.out_ratio.write_unaligned(r);
                        ret::OK
                    }
                    _ => ret::ERROR_PARAMETER,
                }
            }
            ty::QUERY_UPSCALE_RENDER_RESOLUTION_FROM_QUALITY => {
                let q = &*desc.cast::<QueryRenderResolution>();
                match quality::ffx_render_size((q.display_width, q.display_height), q.quality_mode)
                {
                    Some((w, h)) => {
                        if !q.out_width.is_null() {
                            q.out_width.write_unaligned(w);
                        }
                        if !q.out_height.is_null() {
                            q.out_height.write_unaligned(h);
                        }
                        ret::OK
                    }
                    None => ret::ERROR_PARAMETER,
                }
            }
            ty::QUERY_UPSCALE_JITTER_PHASE_COUNT => {
                let q = &*desc.cast::<QueryPhaseCount>();
                if q.out_phase_count.is_null() {
                    return ret::ERROR_PARAMETER;
                }
                q.out_phase_count
                    .write_unaligned(quality::ffx_jitter_phase_count(
                        q.render_width,
                        q.display_width,
                    ));
                ret::OK
            }
            ty::QUERY_UPSCALE_JITTER_OFFSET => {
                let q = &*desc.cast::<QueryJitterOffset>();
                let (x, y) = quality::ffx_jitter_offset(q.index, q.phase_count);
                if !q.out_x.is_null() {
                    q.out_x.write_unaligned(x);
                }
                if !q.out_y.is_null() {
                    q.out_y.write_unaligned(y);
                }
                ret::OK
            }
            _ => ret::ERROR_UNKNOWN_DESCTYPE,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{offset_of, size_of};
    use core::ptr::{null, null_mut};

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn layouts_match_the_64_bit_abi() {
        assert_eq!(size_of::<Header>(), 16);
        assert_eq!(size_of::<ResourceDescription>(), 32);
        assert_eq!(size_of::<Resource>(), 48);
        assert_eq!(offset_of!(CreateUpscale, flags), 16);
        assert_eq!(offset_of!(CreateUpscale, max_render_size), 20);
        assert_eq!(offset_of!(CreateUpscale, max_upscale_size), 28);
        assert_eq!(offset_of!(CreateUpscale, message), 40);
        assert_eq!(offset_of!(CreateBackendDx12, device), 16);
        assert_eq!(offset_of!(DispatchUpscale, command_list), 16);
        assert_eq!(offset_of!(DispatchUpscale, color), 24);
        assert_eq!(offset_of!(DispatchUpscale, output), 24 + 6 * 48);
        assert_eq!(offset_of!(DispatchUpscale, jitter_offset), 360);
        assert_eq!(offset_of!(DispatchUpscale, motion_vector_scale), 368);
        assert_eq!(offset_of!(DispatchUpscale, render_size), 376);
        assert_eq!(offset_of!(DispatchUpscale, upscale_size), 384);
        assert_eq!(offset_of!(DispatchUpscale, enable_sharpening), 392);
        assert_eq!(offset_of!(DispatchUpscale, sharpness), 396);
        assert_eq!(offset_of!(DispatchUpscale, pre_exposure), 404);
        assert_eq!(offset_of!(DispatchUpscale, reset), 408);
        assert_eq!(offset_of!(DispatchUpscale, flags), 428);
        assert_eq!(size_of::<DispatchUpscale>(), 432);
        assert_eq!(offset_of!(QueryRenderResolution, out_width), 32);
        assert_eq!(offset_of!(QueryJitterOffset, out_x), 24);
    }

    fn res(p: usize) -> Resource {
        Resource {
            resource: p as *mut c_void,
            description: ResourceDescription::default(),
            state: 0,
        }
    }

    fn dispatch_desc() -> DispatchUpscale {
        DispatchUpscale {
            header: Header {
                ty: ty::DISPATCH_UPSCALE,
                next: null_mut(),
            },
            command_list: 0x10 as *mut c_void,
            color: res(1),
            depth: res(2),
            motion_vectors: res(3),
            exposure: res(0),
            reactive: res(5),
            transparency_and_composition: res(6),
            output: res(7),
            jitter_offset: Float2 { x: 0.25, y: -0.125 },
            motion_vector_scale: Float2 {
                x: 1280.0,
                y: 720.0,
            },
            render_size: Dims {
                width: 1280,
                height: 720,
            },
            upscale_size: Dims {
                width: 1920,
                height: 1080,
            },
            enable_sharpening: 1,
            sharpness: 0.8,
            frame_time_delta: 16.6,
            pre_exposure: 1.0,
            // a C bool byte other than 1: any nonzero value is true
            reset: 2,
            camera_near: 0.1,
            camera_far: 1000.0,
            camera_fov_angle_vertical: 1.0,
            view_space_to_meters_factor: 1.0,
            flags: 0,
        }
    }

    #[test]
    fn create_needs_the_upscale_desc_and_reads_the_backend() {
        let mut backend = CreateBackendDx12 {
            header: Header {
                ty: ty::CREATE_CONTEXT_BACKEND_DX12,
                next: null_mut(),
            },
            device: 0xd00 as *mut c_void,
        };
        let up = CreateUpscale {
            header: Header {
                ty: ty::CREATE_CONTEXT_UPSCALE,
                next: (&raw mut backend).cast(),
            },
            flags: flags::DEPTH_INVERTED | flags::AUTO_EXPOSURE,
            max_render_size: Dims {
                width: 1280,
                height: 720,
            },
            max_upscale_size: Dims {
                width: 1920,
                height: 1080,
            },
            message: null(),
        };
        // SAFETY: a chain of live descriptors on the stack.
        let c = unsafe { parse_create((&raw const up).cast()) }.expect("create");
        assert_eq!(c.max_render, (1280, 720));
        assert_eq!(c.max_upscale, (1920, 1080));
        assert_eq!(c.device as usize, 0xd00);
        // only a backend: not an upscale context
        // SAFETY: as above.
        let e = unsafe { parse_create((&raw const backend).cast()) };
        assert_eq!(e, Err(ret::ERROR_UNKNOWN_DESCTYPE));
        // a frame generation create (effect 2) is unknown to us
        let fg = Header {
            ty: 0x0002_0000,
            next: null_mut(),
        };
        // SAFETY: as above.
        let r = unsafe { parse_create(&raw const fg) };
        assert_eq!(r, Err(ret::ERROR_UNKNOWN_DESCTYPE));
        assert_eq!(ty::effect(0x0002_0000), 2);
        // a zero-sized context is refused
        let mut zero = up;
        zero.max_render_size.width = 0;
        zero.header.next = null_mut();
        // SAFETY: as above.
        let r = unsafe { parse_create((&raw const zero).cast()) };
        assert_eq!(r, Err(ret::ERROR_PARAMETER));
    }

    #[test]
    fn a_looping_chain_ends() {
        let mut a = Header {
            ty: 7,
            next: null_mut(),
        };
        a.next = &raw mut a;
        // SAFETY: a self-referencing live header.
        assert_eq!(unsafe { chain(&raw const a) }.count(), MAX_CHAIN);
        // SAFETY: as above.
        assert!(unsafe { find(&raw const a, 8) }.is_none());
    }

    #[test]
    fn dispatch_maps_every_input() {
        let create = UpscaleCreate {
            flags: flags::DEPTH_INVERTED | flags::HIGH_DYNAMIC_RANGE,
            max_render: (1280, 720),
            max_upscale: (1920, 1080),
            device: null_mut(),
        };
        let d = dispatch_desc();
        // SAFETY: a live descriptor on the stack.
        let u = unsafe { parse_dispatch((&raw const d).cast(), &create) }.expect("dispatch");
        assert_eq!(u.command_list as usize, 0x10);
        assert_eq!(
            [u.color, u.depth, u.motion, u.exposure, u.reactive, u.output].map(|p| p as usize),
            [1, 2, 3, 0, 5, 7]
        );
        let x = u.dispatch;
        assert!(x.temporal && x.reset && x.depth_reversed && x.hdr && !x.dynamic);
        assert!(!x.auto_exposure && !x.motion_output_res);
        assert_eq!(x.render, (1280, 720));
        assert_eq!(x.jitter, (0.25, -0.125));
        assert_eq!(x.motion_scale, (1280.0, 720.0));
        assert_eq!(u.upscale_size, (1920, 1080));
        // dynamic resolution: a smaller render size than the context's maximum
        let mut small = dispatch_desc();
        small.render_size = Dims {
            width: 1000,
            height: 560,
        };
        // SAFETY: as above.
        let u = unsafe { parse_dispatch((&raw const small).cast(), &create) }.expect("dispatch");
        assert!(u.dispatch.dynamic);
        // larger than the context allows, or without color: refused
        let mut big = dispatch_desc();
        big.render_size.width = 1281;
        // SAFETY: as above.
        assert!(unsafe { parse_dispatch((&raw const big).cast(), &create) }.is_err());
        let mut none = dispatch_desc();
        none.color.resource = null_mut();
        // SAFETY: as above.
        assert!(unsafe { parse_dispatch((&raw const none).cast(), &create) }.is_err());
        // no depth or motion vectors: spatial
        let mut spatial = dispatch_desc();
        spatial.depth.resource = null_mut();
        // SAFETY: as above.
        let u = unsafe { parse_dispatch((&raw const spatial).cast(), &create) }.expect("spatial");
        assert!(!u.dispatch.temporal);
    }

    #[test]
    fn queries_answer_like_the_sdk() {
        let mut ratio = 0.0f32;
        let q = QueryRatio {
            header: Header {
                ty: ty::QUERY_UPSCALE_RATIO_FROM_QUALITY,
                next: null_mut(),
            },
            quality_mode: quality::ffx_quality::BALANCED,
            out_ratio: &raw mut ratio,
        };
        // SAFETY: live descriptors with writable out pointers.
        unsafe {
            assert_eq!(answer_query((&raw const q).cast()), ret::OK);
            assert_eq!(ratio, 1.7);
            let (mut w, mut h) = (0u32, 0u32);
            let q = QueryRenderResolution {
                header: Header {
                    ty: ty::QUERY_UPSCALE_RENDER_RESOLUTION_FROM_QUALITY,
                    next: null_mut(),
                },
                display_width: 3840,
                display_height: 2160,
                quality_mode: quality::ffx_quality::QUALITY,
                out_width: &raw mut w,
                out_height: &raw mut h,
            };
            assert_eq!(answer_query((&raw const q).cast()), ret::OK);
            assert_eq!((w, h), (2560, 1440));
            let mut n = 0i32;
            let q = QueryPhaseCount {
                header: Header {
                    ty: ty::QUERY_UPSCALE_JITTER_PHASE_COUNT,
                    next: null_mut(),
                },
                render_width: 2560,
                display_width: 3840,
                out_phase_count: &raw mut n,
            };
            assert_eq!(answer_query((&raw const q).cast()), ret::OK);
            assert_eq!(n, 18);
            let (mut x, mut y) = (9.0f32, 9.0f32);
            let q = QueryJitterOffset {
                header: Header {
                    ty: ty::QUERY_UPSCALE_JITTER_OFFSET,
                    next: null_mut(),
                },
                index: 1,
                phase_count: 18,
                out_x: &raw mut x,
                out_y: &raw mut y,
            };
            assert_eq!(answer_query((&raw const q).cast()), ret::OK);
            assert_eq!((x, y), quality::ffx_jitter_offset(1, 18));
            let unknown = Header {
                ty: 0x0002_0003,
                next: null_mut(),
            };
            assert_eq!(
                answer_query(&raw const unknown),
                ret::ERROR_UNKNOWN_DESCTYPE
            );
            assert_eq!(answer_query(null()), ret::ERROR_PARAMETER);
        }
    }
}
