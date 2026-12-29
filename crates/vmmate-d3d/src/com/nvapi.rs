//! `nvapi64.dll` (forwarder, scripts/build-d3d.sh) -> [`nvapi_QueryInterface`]: the part of the NVIDIA
//! identity a DLSS game checks before it offers DLSS (NvAPI_Initialize, the GPU list, name,
//! architecture, driver version), served only while the NGX front end is
//! ([`super::upscale::ngx_enabled`]: a game launch's front ends and not `VMMATE_UPSCALE_NGX=0`,
//! or the front ends with `VMMATE_UPSCALE_NGX=1`; temporal alone keeps the real vendor). Otherwise every interface is missing and NvAPI_Initialize reports no
//! NVIDIA device, so anti-cheat and driver checks never see an NVIDIA GPU.
//!
//! Interface ids and structure layouts are those of NVIDIA's public nvapi_interface.h / nvapi.h
//! (MIT, github.com/NVIDIA/nvapi); the values answered (the card name "NVIDIA GeForce RTX 4090",
//! its AD100/AD102 architecture ids, a driver version of 99999 that no minimum check rejects)
//! follow DXMT's nvapi (src/nvapi/nvapi.cpp, github.com/3Shain/dxmt, Copyright (c) 2023-2026
//! Feifan He for CodeWeavers, LGPL-2.1-or-later; MIT, Copyright (c) 2023 Feifan He, up to v0.80);
//! values. Unknown ids return null, as NVIDIA's own nvapi does for an
//! interface the driver lacks.

use std::ffi::c_void;

const OK: i32 = 0;
const INVALID_ARGUMENT: i32 = -5;
const NVIDIA_DEVICE_NOT_FOUND: i32 = -6;
const INVALID_HANDLE: i32 = -8;
const INCOMPATIBLE_STRUCT_VERSION: i32 = -9;

/// The one GPU's handle (physical and logical): any non-null token the game hands back.
static GPU: u8 = 0;

/// What NvAPI_GPU_GetFullName reports.
pub const GPU_NAME: &str = "NVIDIA GeForce RTX 4090";
/// NV_GPU_ARCHITECTURE_AD100 / NV_GPU_ARCH_IMPLEMENTATION_AD102 (DLSS needs Turing, 0x160, or later).
const ARCH_AD100: u32 = 0x190;
const IMPL_AD102: u32 = 0x02;
/// 999.99: above every "minimum driver" a game checks.
const DRIVER_VERSION: u32 = 99999;
/// PCI ids of an RTX 4090 (NvAPI_GPU_GetPCIIdentifiers: device << 16 | vendor).
const PCI_DEVICE: u32 = 0x2684 << 16 | 0x10de;

fn served() -> bool {
    super::upscale::ngx_enabled()
}

fn gpu() -> *mut c_void {
    (&raw const GPU).cast_mut().cast()
}

/// Copies `s` NUL-terminated into an NvAPI_ShortString (char[64]).
///
/// # Safety
/// `out` is null or 64 writable bytes.
unsafe fn short_string(out: *mut u8, s: &str) -> i32 {
    if out.is_null() {
        return INVALID_ARGUMENT;
    }
    let mut b = [0u8; 64];
    crate::gpuident::copy_ansi(&mut b, s);
    // SAFETY: 64 writable bytes (the caller's contract).
    unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), out, 64) };
    OK
}

extern "C" fn initialize() -> i32 {
    if served() {
        OK
    } else {
        NVIDIA_DEVICE_NOT_FOUND
    }
}

extern "C" fn unload() -> i32 {
    OK
}

extern "C" fn get_error_message(_status: i32, out: *mut u8) -> i32 {
    // SAFETY: NvAPI_ShortString out parameter.
    unsafe { short_string(out, "NVAPI error") }
}

extern "C" fn get_interface_version_string(out: *mut u8) -> i32 {
    // SAFETY: NvAPI_ShortString out parameter.
    unsafe { short_string(out, "NVidia Complete Version 1.10") }
}

extern "C" fn sys_get_driver_and_branch_version(version: *mut u32, branch: *mut u8) -> i32 {
    if version.is_null() || branch.is_null() {
        return INVALID_ARGUMENT;
    }
    // SAFETY: writable out pointer (non-null).
    unsafe { version.write_unaligned(DRIVER_VERSION) };
    // SAFETY: NvAPI_ShortString out parameter.
    unsafe { short_string(branch, "r999_00") }
}

/// NvAPI_EnumPhysicalGPUs / NvAPI_EnumLogicalGPUs: one GPU.
extern "C" fn enum_gpus(handles: *mut *mut c_void, count: *mut u32) -> i32 {
    if handles.is_null() || count.is_null() {
        return INVALID_ARGUMENT;
    }
    // SAFETY: the caller's arrays (NVAPI_MAX_PHYSICAL_GPUS entries) and count, non-null.
    unsafe {
        handles.write_unaligned(gpu());
        count.write_unaligned(1);
    }
    OK
}

extern "C" fn gpu_get_full_name(h: *mut c_void, out: *mut u8) -> i32 {
    if h != gpu() {
        return INVALID_HANDLE;
    }
    // SAFETY: NvAPI_ShortString out parameter.
    unsafe { short_string(out, GPU_NAME) }
}

/// NV_GPU_ARCH_INFO V1 and V2 (the same 16 bytes: version, architecture, implementation,
/// revision).
#[repr(C)]
struct ArchInfo {
    version: u32,
    architecture: u32,
    implementation: u32,
    revision: u32,
}

extern "C" fn gpu_get_arch_info(h: *mut c_void, info: *mut ArchInfo) -> i32 {
    if h != gpu() {
        return INVALID_HANDLE;
    }
    if info.is_null() {
        return INVALID_ARGUMENT;
    }
    // SAFETY: the caller's struct (non-null); the version is read before anything is written.
    let v = unsafe { std::ptr::addr_of!((*info).version).read_unaligned() };
    if !arch_version_ok(v) {
        return INCOMPATIBLE_STRUCT_VERSION;
    }
    // SAFETY: a 16-byte NV_GPU_ARCH_INFO (its version says so).
    unsafe {
        info.write_unaligned(ArchInfo {
            version: v,
            architecture: ARCH_AD100,
            implementation: IMPL_AD102,
            revision: 0xa1,
        })
    };
    OK
}

/// MAKE_NVAPI_VERSION(NV_GPU_ARCH_INFO, 1 or 2): size 16, version in the high word.
fn arch_version_ok(v: u32) -> bool {
    v & 0xFFFF == 16 && matches!(v >> 16, 1 | 2)
}

extern "C" fn gpu_get_pci_identifiers(
    h: *mut c_void,
    device: *mut u32,
    subsys: *mut u32,
    revision: *mut u32,
    ext_device: *mut u32,
) -> i32 {
    if h != gpu() {
        return INVALID_HANDLE;
    }
    if device.is_null() || subsys.is_null() || revision.is_null() || ext_device.is_null() {
        return INVALID_ARGUMENT;
    }
    // SAFETY: writable out pointers (non-null).
    unsafe {
        device.write_unaligned(PCI_DEVICE);
        subsys.write_unaligned(0);
        revision.write_unaligned(0xa1);
        ext_device.write_unaligned(PCI_DEVICE >> 16);
    }
    OK
}

/// The function behind interface `id` (null: unknown, or the identity is not served).
pub(crate) fn lookup(id: u32, on: bool) -> *const c_void {
    if !on {
        return std::ptr::null();
    }
    let f: *const c_void = match id {
        0x0150_e828 => initialize as *const c_void,
        0xd22b_dd7e => unload as *const c_void,
        0x6c2d_048c => get_error_message as *const c_void,
        0x0105_3fa5 => get_interface_version_string as *const c_void,
        0x2926_aaad => sys_get_driver_and_branch_version as *const c_void,
        0xe5ac_921f | 0x48b3_ea59 => enum_gpus as *const c_void,
        0xceee_8e9f => gpu_get_full_name as *const c_void,
        0xd826_5d24 => gpu_get_arch_info as *const c_void,
        0x2ddf_b66e => gpu_get_pci_identifiers as *const c_void,
        _ => std::ptr::null(),
    };
    f
}

/// `nvapi_QueryInterface`: nvapi64.dll's one export.
#[unsafe(no_mangle)]
extern "C" fn nvapi_QueryInterface(id: u32) -> *const c_void {
    lookup(id, served())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interfaces_only_while_served() {
        assert!(lookup(0x0150_e828, false).is_null());
        assert!(!lookup(0x0150_e828, true).is_null());
        assert!(lookup(0x1234_5678, true).is_null());
        assert_eq!(lookup(0xe5ac_921f, true), lookup(0x48b3_ea59, true));
    }

    #[test]
    fn gpu_answers() {
        let mut hs = [std::ptr::null_mut(); 64];
        let mut n = 0;
        assert_eq!(enum_gpus(hs.as_mut_ptr(), &mut n), OK);
        assert_eq!((n, hs[0]), (1, gpu()));
        let mut name = [0u8; 64];
        assert_eq!(gpu_get_full_name(gpu(), name.as_mut_ptr()), OK);
        assert!(name.starts_with(b"NVIDIA GeForce RTX 4090\0"));
        assert_eq!(
            gpu_get_full_name(std::ptr::null_mut(), name.as_mut_ptr()),
            INVALID_HANDLE
        );
        let mut a = ArchInfo {
            version: 16 | 2 << 16,
            architecture: 0,
            implementation: 0,
            revision: 0,
        };
        assert_eq!(gpu_get_arch_info(gpu(), &mut a), OK);
        assert_eq!((a.architecture, a.implementation), (ARCH_AD100, IMPL_AD102));
        a.version = 24 | 2 << 16;
        assert_eq!(
            gpu_get_arch_info(gpu(), &mut a),
            INCOMPATIBLE_STRUCT_VERSION
        );
        let (mut v, mut b) = (0, [0u8; 64]);
        assert_eq!(
            sys_get_driver_and_branch_version(&mut v, b.as_mut_ptr()),
            OK
        );
        assert_eq!(v, DRIVER_VERSION);
        assert_eq!(
            sys_get_driver_and_branch_version(std::ptr::null_mut(), b.as_mut_ptr()),
            INVALID_ARGUMENT
        );
    }
}
