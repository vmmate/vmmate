//! D3D12 methods that return a structure: the callee must hand back the hidden return pointer.
//!
//! Under the Microsoft C++ ABI (x64 and x86) a member function returning a structure takes a
//! hidden pointer right after `this`, fills it, and returns that pointer in RAX/EAX. mingw's
//! d3d12.h (WIDL_EXPLICIT_AGGREGATE_RETURNS) and d3dx12.h rely on that return value:
//! `const auto& Desc = *pResource->GetDesc(&tmp);` in GetRequiredIntermediateSize. windows-rs'
//! implementation shims fill the structure but return nothing, so callers read whatever was
//! left in RAX (HelloTexture got a zero-sized upload buffer: CreateCommittedResource
//! E_INVALIDARG, 2026-10-28). These shims call the windows-rs slot and return the pointer.
//!
//! The vtables are static per object type, so each slot is patched once per process, on the
//! first object of the type (`patch_slots`).

use super::*;
use windows::Win32::Foundation::LUID;

macro_rules! ret_shim {
    ($name:ident, $orig:ident, $t:ty $(, $a:ident : $at:ty)*) => {
        static $orig: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "system" fn $name(this: *mut c_void, ret: *mut $t $(, $a: $at)*) -> *mut $t {
            type F = unsafe extern "system" fn(*mut c_void, *mut $t $(, $at)*);
            // SAFETY: the saved windows-rs slot, of this signature.
            let f = unsafe { std::mem::transmute::<usize, F>(crate::com::saved_slot(&$orig)) };
            // SAFETY: the caller's arguments, passed on.
            unsafe { f(this, ret $(, $a)*) };
            ret
        }
    };
}

ret_shim!(res_get_desc, ORIG_RES_GET_DESC, D3D12_RESOURCE_DESC);
ret_shim!(
    heap_get_desc,
    ORIG_HEAP_GET_DESC,
    D3D12_DESCRIPTOR_HEAP_DESC
);
ret_shim!(
    heap_cpu_start,
    ORIG_HEAP_CPU_START,
    D3D12_CPU_DESCRIPTOR_HANDLE
);
ret_shim!(
    heap_gpu_start,
    ORIG_HEAP_GPU_START,
    D3D12_GPU_DESCRIPTOR_HANDLE
);
ret_shim!(
    queue_get_desc,
    ORIG_QUEUE_GET_DESC,
    D3D12_COMMAND_QUEUE_DESC
);
ret_shim!(
    placed_heap_get_desc,
    ORIG_PLACED_HEAP_GET_DESC,
    D3D12_HEAP_DESC
);
ret_shim!(dev_alloc_info, ORIG_DEV_ALLOC_INFO, D3D12_RESOURCE_ALLOCATION_INFO, mask: u32, n: u32, descs: *const D3D12_RESOURCE_DESC);
ret_shim!(dev_custom_heap, ORIG_DEV_CUSTOM_HEAP, D3D12_HEAP_PROPERTIES, node: u32, ty: D3D12_HEAP_TYPE);
ret_shim!(dev_adapter_luid, ORIG_DEV_ADAPTER_LUID, LUID);
ret_shim!(dev_alloc_info1, ORIG_DEV_ALLOC_INFO1, D3D12_RESOURCE_ALLOCATION_INFO, mask: u32, n: u32, descs: *const D3D12_RESOURCE_DESC, info1: *mut D3D12_RESOURCE_ALLOCATION_INFO1);
ret_shim!(dev_alloc_info2, ORIG_DEV_ALLOC_INFO2, D3D12_RESOURCE_ALLOCATION_INFO, mask: u32, n: u32, descs: *const D3D12_RESOURCE_DESC1, info1: *mut D3D12_RESOURCE_ALLOCATION_INFO1);

/// Patches `slots` on `iface`'s vtable unless the first one is done already (the common case:
/// no lock).
fn patch(iface: *mut c_void, slots: &[(usize, usize, &AtomicUsize)]) {
    if slots[0].2.load(Ordering::Acquire) == 0 {
        crate::com::patch_slots(iface, slots);
    }
}

pub(crate) fn fix_resource(r: &ID3D12Resource) {
    patch(
        r.as_raw(),
        &[(
            std::mem::offset_of!(ID3D12Resource_Vtbl, GetDesc),
            res_get_desc as *const () as usize,
            &ORIG_RES_GET_DESC,
        )],
    );
}

pub(crate) fn fix_heap(h: &ID3D12DescriptorHeap) {
    patch(
        h.as_raw(),
        &[
            (
                std::mem::offset_of!(ID3D12DescriptorHeap_Vtbl, GetDesc),
                heap_get_desc as *const () as usize,
                &ORIG_HEAP_GET_DESC,
            ),
            (
                std::mem::offset_of!(
                    ID3D12DescriptorHeap_Vtbl,
                    GetCPUDescriptorHandleForHeapStart
                ),
                heap_cpu_start as *const () as usize,
                &ORIG_HEAP_CPU_START,
            ),
            (
                std::mem::offset_of!(
                    ID3D12DescriptorHeap_Vtbl,
                    GetGPUDescriptorHandleForHeapStart
                ),
                heap_gpu_start as *const () as usize,
                &ORIG_HEAP_GPU_START,
            ),
        ],
    );
}

pub(crate) fn fix_placed_heap(h: &ID3D12Heap) {
    patch(
        h.as_raw(),
        &[(
            std::mem::offset_of!(ID3D12Heap_Vtbl, GetDesc),
            placed_heap_get_desc as *const () as usize,
            &ORIG_PLACED_HEAP_GET_DESC,
        )],
    );
}

pub(crate) fn fix_queue(q: &ID3D12CommandQueue) {
    patch(
        q.as_raw(),
        &[(
            std::mem::offset_of!(ID3D12CommandQueue_Vtbl, GetDesc),
            queue_get_desc as *const () as usize,
            &ORIG_QUEUE_GET_DESC,
        )],
    );
}

pub(crate) fn fix_device(d: &ID3D12Device) {
    patch(
        d.as_raw(),
        &[
            (
                std::mem::offset_of!(ID3D12Device_Vtbl, GetResourceAllocationInfo),
                dev_alloc_info as *const () as usize,
                &ORIG_DEV_ALLOC_INFO,
            ),
            (
                std::mem::offset_of!(ID3D12Device_Vtbl, GetCustomHeapProperties),
                dev_custom_heap as *const () as usize,
                &ORIG_DEV_CUSTOM_HEAP,
            ),
            (
                std::mem::offset_of!(ID3D12Device_Vtbl, GetAdapterLuid),
                dev_adapter_luid as *const () as usize,
                &ORIG_DEV_ADAPTER_LUID,
            ),
            // the object's one vtable is ID3D12Device10's: ID3D12Device4/8 slots follow the base
            (
                std::mem::offset_of!(ID3D12Device4_Vtbl, GetResourceAllocationInfo1),
                dev_alloc_info1 as *const () as usize,
                &ORIG_DEV_ALLOC_INFO1,
            ),
            (
                std::mem::offset_of!(ID3D12Device8_Vtbl, GetResourceAllocationInfo2),
                dev_alloc_info2 as *const () as usize,
                &ORIG_DEV_ALLOC_INFO2,
            ),
        ],
    );
}
