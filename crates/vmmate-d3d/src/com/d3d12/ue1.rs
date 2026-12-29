//! UE5 init-path answers (block UE1, docs/designs/d3d12-ue1.md), behind `VMMATE_D3D12_NYI2=1`
//! (default off: today's answers and refusals).
//!
//! - Placement alignment as the D3D12 runtime validates `D3D12_RESOURCE_DESC::Alignment`
//!   (buffers 64 KiB; textures 64 KiB, MSAA 4 MiB; 4 KiB asked only for "small" textures;
//!   anything else rejected with `SizeInBytes` UINT64_MAX), the rules vkd3d-proton tested on
//!   Windows. A small texture's 4 KiB request is granted 4 KiB, as Windows grants it (UE puts
//!   such textures in a 4 KiB pool and asserts on a larger answer, UE2), with a size that is a
//!   4 KiB multiple; where Metal cannot place it at that offset the executor gives the texture
//!   storage of its own.
//! - `ID3D12Device3::OpenExistingHeapFromAddress` over the app's own VirtualAlloc memory (UE's
//!   GPU breadcrumbs, which take another allocation path when it fails).
//! - Render target and depth views of the dimensions the D3D11 layer under this face already
//!   serves (1D, 1D arrays, MSAA arrays, 3D W slices).
//!
//! The descriptions in the refusal and allocation logs are written in both modes, so a run with
//! the switch off still names what an app asked for.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOCACHE, PAGE_READWRITE, VirtualQuery,
};

pub(crate) const SMALL_ALIGN: u64 = D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT as u64;
pub(crate) const DEFAULT_ALIGN: u64 = D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64;
pub(crate) const MSAA_ALIGN: u64 = D3D12_DEFAULT_MSAA_RESOURCE_PLACEMENT_ALIGNMENT as u64;

/// `VMMATE_D3D12_NYI2=1`: the UE1 answers above.
pub(crate) fn nyi2_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::allon::on("VMMATE_D3D12_NYI2"))
}

/// The placement alignment D3D12 gives `d`, or None for a description GetResourceAllocationInfo
/// rejects (an alignment other than 0, 4 KiB, 64 KiB or 4 MiB, 4 MiB without MSAA, a buffer
/// alignment other than 0 or 64 KiB, or 4 KiB on a texture that is not small). A small
/// texture's 4 KiB request gets 4 KiB, as on Windows: UE sorts textures into its 4 KiB pool by
/// its own estimate and asserts `InAllocationAlignment <= PoolAlignment` on a larger answer
/// (Marble, UE2). An MSAA texture's 64 KiB request gets 64 KiB.
pub(crate) fn placement_alignment(d: &D3D12_RESOURCE_DESC) -> Option<u64> {
    let msaa = d.SampleDesc.Count > 1;
    if d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        return matches!(d.Alignment, 0 | DEFAULT_ALIGN).then_some(DEFAULT_ALIGN);
    }
    match d.Alignment {
        0 if msaa => Some(MSAA_ALIGN),
        0 | DEFAULT_ALIGN => Some(DEFAULT_ALIGN),
        MSAA_ALIGN if msaa => Some(MSAA_ALIGN),
        SMALL_ALIGN if small_texture(d) => Some(SMALL_ALIGN),
        _ => None,
    }
}

/// D3D12's "small resource" rule for 4 KiB placement (D3D12_RESOURCE_DESC, "Alignment"):
/// UNKNOWN layout, no render target or depth flag, one sample, and the most detailed level's
/// estimated size at most 64 KiB. Microsoft estimates in 4 KiB standard-swizzle tiles; this
/// counts the plain slice (Width x Height in bytes, by blocks for BC formats, DepthOrArraySize
/// ignored: vkd3d-proton's measurement on Windows), which grants every texture the tile rule
/// grants (tiles only round up) and some thin ones it may not. Granting more is harmless here
/// (the size answer covers the texture, and Metal's placement falls back to storage of its
/// own), while refusing a texture UE's own estimate calls small reproduces UE's pool assert.
pub(crate) fn small_texture(d: &D3D12_RESOURCE_DESC) -> bool {
    let rt_ds =
        D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET.0 | D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL.0;
    if d.Layout != D3D12_TEXTURE_LAYOUT_UNKNOWN
        || d.Flags.0 & rt_ds != 0
        || d.SampleDesc.Count > 1
        || d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER
    {
        return false;
    }
    let b = block_of(d.Format);
    if b.bytes == 0 {
        return false;
    }
    let texels = u128::from(d.Width) * u128::from(d.Height.max(1));
    let block_texels = u128::from(b.w.max(1)) * u128::from(b.h.max(1));
    texels * u128::from(b.bytes) / block_texels <= u128::from(DEFAULT_ALIGN)
}

/// Whether CreatePlacedResource refuses `d` (with VMMATE_D3D12_NYI2): a texture asking for
/// 4 KiB placement that is not small. GetResourceAllocationInfo rejects the same description
/// (`placement_alignment` None), and the D3D12 runtime refuses to place it.
pub(crate) fn small_alignment_refused(d: &D3D12_RESOURCE_DESC) -> bool {
    d.Dimension != D3D12_RESOURCE_DIMENSION_BUFFER
        && d.Alignment == SMALL_ALIGN
        && !small_texture(d)
}

/// The bytes a small texture granted 4 KiB placement takes: its copyable footprint (every mip
/// and slice), in whole 4 KiB pages, or u64::MAX for an invalid description. A 4 KiB multiple,
/// so the next small texture lands on a 4 KiB boundary as on Windows; Metal's own size may be
/// larger, and then the executor gives the texture storage of its own (`unplaced`) instead of
/// placing it, so no neighbour is overlapped.
pub(crate) fn small_bytes(d: &D3D12_RESOURCE_DESC) -> u64 {
    let mut dd = *d;
    if dd.MipLevels == 0 {
        dd.MipLevels = full_mips(&dd);
    }
    let shape = tex_shape(&dd);
    shape
        .footprints(0, shape.subresources(), 0)
        .and_then(|(_, s)| s.checked_next_multiple_of(SMALL_ALIGN))
        .filter(|&s| s > 0)
        .unwrap_or(u64::MAX)
}

/// GetResourceAllocationInfo's answer for a rejected description: UINT64_MAX bytes at the
/// default alignment (4 MiB when any description is MSAA), as the runtime answers.
pub(crate) fn rejected_info(descs: &[D3D12_RESOURCE_DESC]) -> D3D12_RESOURCE_ALLOCATION_INFO {
    let msaa = descs.iter().any(|d| d.SampleDesc.Count > 1);
    D3D12_RESOURCE_ALLOCATION_INFO {
        SizeInBytes: u64::MAX,
        Alignment: if msaa { MSAA_ALIGN } else { DEFAULT_ALIGN },
    }
}

/// One description as a log fragment.
pub(crate) fn resource_text(d: &D3D12_RESOURCE_DESC) -> String {
    format!(
        "dim {} {}x{}x{} mips {} format {} samples {} layout {} flags {:#x} align {}",
        d.Dimension.0,
        d.Width,
        d.Height,
        d.DepthOrArraySize,
        d.MipLevels,
        d.Format.0,
        d.SampleDesc.Count,
        d.Layout.0,
        d.Flags.0,
        d.Alignment
    )
}

/// Whether an allocation answer is the plain default: no requested alignment, at most
/// 64 KiB, not a rejection (those are not logged).
pub(crate) fn plain_allocation(
    descs: &[D3D12_RESOURCE_DESC],
    info: &D3D12_RESOURCE_ALLOCATION_INFO,
) -> bool {
    descs.is_empty()
        || (info.SizeInBytes != u64::MAX
            && info.Alignment <= DEFAULT_ALIGN
            && descs.iter().all(|d| d.Alignment == 0))
}

/// Lines logged once per distinct text, up to `cap` lines, apart from `once12`'s shared budget.
/// Once full, a caller's line is not even formatted (these sit on resource and view creation).
pub(crate) struct LogOnce {
    seen: Mutex<Vec<String>>,
    full: AtomicBool,
    cap: usize,
}

impl LogOnce {
    pub(crate) const fn new(cap: usize) -> Self {
        LogOnce {
            seen: Mutex::new(Vec::new()),
            full: AtomicBool::new(false),
            cap,
        }
    }

    /// Logs `line()` unless it was logged before or the cap is reached.
    pub(crate) fn log(&self, line: impl FnOnce() -> String) {
        if self.full.load(Ordering::Relaxed) {
            return;
        }
        let line = line();
        let Ok(mut s) = self.seen.lock() else {
            return;
        };
        if s.len() >= self.cap {
            self.full.store(true, Ordering::Relaxed);
            return;
        }
        if s.contains(&line) {
            return;
        }
        s.push(line.clone());
        if s.len() >= self.cap {
            self.full.store(true, Ordering::Relaxed);
        }
        drop(s);
        log12(&line);
    }

    /// Whether the cap is reached (tests).
    #[cfg(test)]
    pub(crate) fn is_full(&self) -> bool {
        self.full.load(Ordering::Relaxed)
    }
}

/// GetResourceAllocationInfo answers (64 distinct lines).
static ALLOCATION_LOG: LogOnce = LogOnce::new(64);
/// CreateRenderTargetView refusals (32 distinct views).
pub(crate) static RTV_LOG: LogOnce = LogOnce::new(32);
/// CreateDepthStencilView refusals (32 distinct views).
pub(crate) static DSV_LOG: LogOnce = LogOnce::new(32);

/// Logs an allocation answer that is not the plain default, once per distinct line and at most
/// 64 lines: the evidence for an app that sizes pools from these answers (UE's pool-alignment
/// assert, UE1).
pub(crate) fn trace_allocation(
    descs: &[D3D12_RESOURCE_DESC],
    info: &D3D12_RESOURCE_ALLOCATION_INFO,
) {
    if plain_allocation(descs, info) {
        return;
    }
    ALLOCATION_LOG.log(|| {
        let mut line = format!(
            "GetResourceAllocationInfo ({}): size {} align {}",
            if nyi2_on() { "spec" } else { "current" },
            info.SizeInBytes,
            info.Alignment
        );
        for d in descs.iter().take(4) {
            line.push_str(" | ");
            line.push_str(&resource_text(d));
        }
        line
    });
}

/// A render target view description as a log fragment (format, dimension, mip, slices).
pub(crate) fn rtv_text(d: &D3D12_RENDER_TARGET_VIEW_DESC) -> String {
    // SAFETY: the union member read is the one `ViewDimension` selects (plain integers).
    let rest = unsafe {
        let a = &d.Anonymous;
        match d.ViewDimension {
            D3D12_RTV_DIMENSION_BUFFER => {
                format!(
                    "first {} count {}",
                    a.Buffer.FirstElement, a.Buffer.NumElements
                )
            }
            D3D12_RTV_DIMENSION_TEXTURE1D => format!("mip {}", a.Texture1D.MipSlice),
            D3D12_RTV_DIMENSION_TEXTURE1DARRAY => {
                let t = a.Texture1DArray;
                format!(
                    "mip {} slices {}+{}",
                    t.MipSlice, t.FirstArraySlice, t.ArraySize
                )
            }
            D3D12_RTV_DIMENSION_TEXTURE2D => {
                let t = a.Texture2D;
                format!("mip {} plane {}", t.MipSlice, t.PlaneSlice)
            }
            D3D12_RTV_DIMENSION_TEXTURE2DARRAY => {
                let t = a.Texture2DArray;
                format!(
                    "mip {} slices {}+{} plane {}",
                    t.MipSlice, t.FirstArraySlice, t.ArraySize, t.PlaneSlice
                )
            }
            D3D12_RTV_DIMENSION_TEXTURE2DMSARRAY => {
                let t = a.Texture2DMSArray;
                format!("slices {}+{}", t.FirstArraySlice, t.ArraySize)
            }
            D3D12_RTV_DIMENSION_TEXTURE3D => {
                let t = a.Texture3D;
                format!(
                    "mip {} wslices {}+{}",
                    t.MipSlice, t.FirstWSlice, t.WSize as i32
                )
            }
            _ => String::new(),
        }
    };
    format!(
        "format {} dimension {} {rest}",
        d.Format.0, d.ViewDimension.0
    )
}

/// A depth stencil view description as a log fragment.
pub(crate) fn dsv_text(d: &D3D12_DEPTH_STENCIL_VIEW_DESC) -> String {
    // SAFETY: as in `rtv_text`.
    let rest = unsafe {
        let a = &d.Anonymous;
        match d.ViewDimension {
            D3D12_DSV_DIMENSION_TEXTURE1D => format!("mip {}", a.Texture1D.MipSlice),
            D3D12_DSV_DIMENSION_TEXTURE1DARRAY => {
                let t = a.Texture1DArray;
                format!(
                    "mip {} slices {}+{}",
                    t.MipSlice, t.FirstArraySlice, t.ArraySize
                )
            }
            D3D12_DSV_DIMENSION_TEXTURE2D => format!("mip {}", a.Texture2D.MipSlice),
            D3D12_DSV_DIMENSION_TEXTURE2DARRAY => {
                let t = a.Texture2DArray;
                format!(
                    "mip {} slices {}+{}",
                    t.MipSlice, t.FirstArraySlice, t.ArraySize
                )
            }
            D3D12_DSV_DIMENSION_TEXTURE2DMSARRAY => {
                let t = a.Texture2DMSArray;
                format!("slices {}+{}", t.FirstArraySlice, t.ArraySize)
            }
            _ => String::new(),
        }
    };
    format!(
        "format {} dimension {} flags {:#x} {rest}",
        d.Format.0, d.ViewDimension.0, d.Flags.0
    )
}

/// The app memory OpenExistingHeapFromAddress may wrap: `addr` starts a VirtualAlloc
/// allocation that is one committed PAGE_READWRITE region (no guard or uncached pages);
/// (address, bytes). Windows' rules, as vkd3d-proton checks them.
pub(crate) fn host_region(addr: *const c_void) -> Option<(*mut u8, u64)> {
    let query = |a: *const c_void| {
        let mut m = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: VirtualQuery only reads the address space map.
        let n = unsafe { VirtualQuery(Some(a), &mut m, size_of::<MEMORY_BASIC_INFORMATION>()) };
        (n != 0).then_some(m)
    };
    if addr.is_null() {
        return None;
    }
    let m = query(addr)?;
    // plain read/write: no guard page (the first touch, maybe the executor's readback write,
    // would raise STATUS_GUARD_PAGE_VIOLATION) and no uncached memory
    let writable = m.Protect.0 & 0xff == PAGE_READWRITE.0
        && m.Protect.0 & (PAGE_GUARD.0 | PAGE_NOCACHE.0) == 0;
    if m.AllocationBase.cast_const() != addr
        || m.BaseAddress.cast_const() != addr
        || m.State != MEM_COMMIT
        || !writable
        || m.RegionSize == 0
    {
        return None;
    }
    // one region: the pages past it belong to another allocation (or none)
    let end = addr
        .cast::<u8>()
        .wrapping_add(m.RegionSize)
        .cast::<c_void>();
    if query(end).is_some_and(|n| n.AllocationBase.cast_const() == addr) {
        return None;
    }
    Some((addr.cast_mut().cast(), m.RegionSize as u64))
}

/// The heap description OpenExistingHeapFromAddress reports: a custom write-back L0 heap of
/// buffers, shared (as the runtime and vkd3d-proton describe it).
pub(crate) fn existing_heap_desc(bytes: u64) -> D3D12_HEAP_DESC {
    D3D12_HEAP_DESC {
        SizeInBytes: bytes,
        Properties: D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            CreationNodeMask: 1,
            VisibleNodeMask: 1,
        },
        Alignment: DEFAULT_ALIGN,
        Flags: D3D12_HEAP_FLAGS(
            D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS.0
                | D3D12_HEAP_FLAG_SHARED.0
                | D3D12_HEAP_FLAG_SHARED_CROSS_ADAPTER.0,
        ),
    }
}

/// Whether placing `d` in a heap with `flags` is a texture in a buffers-only heap
/// (ALLOW_ONLY_BUFFERS, e.g. OpenExistingHeapFromAddress's): Windows refuses it with
/// E_INVALIDARG.
pub(crate) fn texture_in_buffer_heap(flags: D3D12_HEAP_FLAGS, d: &D3D12_RESOURCE_DESC) -> bool {
    let only_buffers = D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS.0;
    flags.0 & only_buffers == only_buffers && d.Dimension != D3D12_RESOURCE_DIMENSION_BUFFER
}
