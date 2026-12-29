//! Regression tests (Windows target; run under Wine via `scripts/d3d-wine-tests.py`
//! with the `com::` filter):
//! - Deferred `UpdateSubresource` with `SrcRowPitch == 0` (2D) and `SrcDepthPitch == 0` (3D),
//!   plus padded BC7, backed by a `VirtualAlloc` source buffer ending flush against a
//!   `PAGE_NOACCESS` guard page, replayed through `ExecuteCommandList`.
//! - Immediate `UpdateSubresource` with empty boxes (`left == right`, `top == bottom`,
//!   `front == back`) and non-3D `back > 1` using a `PAGE_NOACCESS` source pointer must read
//!   nothing and leave the destination untouched.

use super::release_tests::device;
use super::*;
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_PROTECTION_FLAGS, PAGE_READWRITE,
    VirtualAlloc, VirtualFree, VirtualProtect,
};

/// 64 KiB guard stride: page-aligned on both 4 KiB x86/Windows and 16 KiB Apple Silicon Wine.
const GUARD_STRIDE: usize = 0x1_0000;

/// A `VirtualAlloc` buffer whose byte `len` is the first byte of a `PAGE_NOACCESS` guard region:
/// any 1-byte read past `[as_ptr(), as_ptr() + len)` faults with an access violation.
struct GuardedBuf {
    base: *mut u8,
    start: *mut u8,
    len: usize,
}

impl GuardedBuf {
    fn new(len: usize) -> Self {
        let rw = len.max(1).next_multiple_of(GUARD_STRIDE);
        let total = rw + GUARD_STRIDE;
        // SAFETY: reserves and commits `rw + GUARD_STRIDE` RW bytes, then protects the trailing
        // `GUARD_STRIDE` bytes with `PAGE_NOACCESS`; freed in `Drop`.
        unsafe {
            let base = VirtualAlloc(None, total, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
            assert!(!base.is_null(), "VirtualAlloc");
            let guard = base.cast::<u8>().add(rw);
            let mut old = PAGE_PROTECTION_FLAGS(0);
            VirtualProtect(guard.cast(), GUARD_STRIDE, PAGE_NOACCESS, &mut old)
                .expect("VirtualProtect(PAGE_NOACCESS)");
            let start = guard.sub(len);
            Self {
                base: base.cast(),
                start,
                len,
            }
        }
    }

    fn as_ptr(&self) -> *const u8 {
        self.start
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `self.start..self.start + self.len` lies inside the RW pages before the guard.
        unsafe { std::slice::from_raw_parts_mut(self.start, self.len) }
    }
}

impl Drop for GuardedBuf {
    fn drop(&mut self) {
        // SAFETY: `self.base` came from `VirtualAlloc(MEM_RESERVE | MEM_COMMIT)` in `Self::new`.
        unsafe {
            let _ = VirtualFree(self.base.cast(), 0, MEM_RELEASE);
        }
    }
}

/// Rank-1 regression: deferred-context `UpdateSubresource` with `SrcRowPitch == 0` (2D) and
/// `SrcDepthPitch == 0` (3D, padded `SrcRowPitch`), plus padded non-multiple-of-4 BC7, backed by
/// source buffers ending flush against `PAGE_NOACCESS`, replayed through `ExecuteCommandList`.
///
/// On `origin/main` `e24f5fee54`, `deferred.rs::update_len` multiplied `(h - 1) * 0` (2D) and
/// `(d - 1) * 0` (3D), allocating `Box<[u8]>` for only row 0 / slice 0; replay then substituted
/// tight default pitches on the immediate context and over-read past `Box<[u8]>` (corrupting rows
/// 1..h / slices 1..d or faulting).
#[test]
fn deferred_update_subresource_zero_pitches_stay_within_tight_guard() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();

    // ---- (1) 2D texture with SrcRowPitch == 0, SrcDepthPitch == 0
    {
        let (w, h) = (16u32, 8u32);
        let row_bytes = (w * 4) as usize;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init_px = vec![0x11u8; row_bytes * h as usize];
        let sd = D3D11_SUBRESOURCE_DATA {
            pSysMem: init_px.as_ptr().cast(),
            SysMemPitch: row_bytes as u32,
            SysMemSlicePitch: 0,
        };
        let mut tex = None;
        let mut staging = None;
        let mut dc = None;
        let sdesc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..desc
        };
        let need =
            crate::format::tight_footprint(DXGI_FORMAT_R8G8B8A8_UNORM.0 as u32, w, h, 1, 0, 0);
        assert_eq!(need, row_bytes * h as usize);
        let mut src = GuardedBuf::new(need);
        for y in 0..h as usize {
            src.as_mut_slice()[y * row_bytes..(y + 1) * row_bytes].fill((0x20 + y) as u8);
        }
        // SAFETY: valid descriptors, tight guarded source buffer, and live COM objects.
        unsafe {
            dev.CreateTexture2D(&desc, Some(&sd), Some(&mut tex))
                .expect("2d tex");
            dev.CreateTexture2D(&sdesc, None, Some(&mut staging))
                .expect("2d staging");
            dev.CreateDeferredContext(0, Some(&mut dc))
                .expect("deferred ctx");
            let tex = tex.expect("2d tex");
            let staging = staging.expect("2d staging");
            let dc = dc.expect("deferred ctx");

            // SrcRowPitch == 0, SrcDepthPitch == 0
            dc.UpdateSubresource(&tex, 0, None, src.as_ptr().cast(), 0, 0);
            let mut list = None;
            dc.FinishCommandList(false, Some(&mut list))
                .expect("finish list 2d");
            let list = list.expect("list 2d");
            ctx.ExecuteCommandList(&list, false);

            ctx.CopyResource(&staging, &tex);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m))
                .expect("map 2d staging");
            for y in 0..h as usize {
                let row = std::slice::from_raw_parts(
                    (m.pData as *const u8).add(y * m.RowPitch as usize),
                    row_bytes,
                );
                let want = (0x20 + y) as u8;
                assert!(
                    row.iter().all(|&b| b == want),
                    "2D SrcRowPitch==0 row {y}: got {:02x?}, want {want:#04x}",
                    &row[..4]
                );
            }
            ctx.Unmap(&staging, 0);
        }
    }

    // ---- (2) 3D texture with padded SrcRowPitch > tight row and SrcDepthPitch == 0
    {
        let (w, h, d) = (8u32, 4u32, 3u32);
        let row_bytes = (w * 4) as usize; // 32 B tight row
        let row_pitch = 64usize; // padded row pitch (> 32 B)
        let slice_stride = row_pitch * h as usize; // 256 B default slice stride
        let need = crate::format::tight_footprint(
            DXGI_FORMAT_R8G8B8A8_UNORM.0 as u32,
            w,
            h,
            d,
            row_pitch,
            0,
        );
        assert_eq!(need, 2 * slice_stride + 3 * row_pitch + row_bytes);
        let mut src = GuardedBuf::new(need);
        src.as_mut_slice().fill(0xee);
        for z in 0..d as usize {
            for y in 0..h as usize {
                let off = z * slice_stride + y * row_pitch;
                src.as_mut_slice()[off..off + row_bytes].fill((0x40 + z * 16 + y) as u8);
            }
        }
        let desc = D3D11_TEXTURE3D_DESC {
            Width: w,
            Height: h,
            Depth: d,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init_px = vec![0x11u8; row_bytes * h as usize * d as usize];
        let sd = D3D11_SUBRESOURCE_DATA {
            pSysMem: init_px.as_ptr().cast(),
            SysMemPitch: row_bytes as u32,
            SysMemSlicePitch: (row_bytes * h as usize) as u32,
        };
        let sdesc = D3D11_TEXTURE3D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..desc
        };
        let mut tex = None;
        let mut staging = None;
        let mut dc = None;
        // SAFETY: valid descriptors, tight guarded source buffer, and live COM objects.
        unsafe {
            dev.CreateTexture3D(&desc, Some(&sd), Some(&mut tex))
                .expect("3d tex");
            dev.CreateTexture3D(&sdesc, None, Some(&mut staging))
                .expect("3d staging");
            dev.CreateDeferredContext(0, Some(&mut dc))
                .expect("deferred ctx 3d");
            let tex = tex.expect("3d tex");
            let staging = staging.expect("3d staging");
            let dc = dc.expect("deferred ctx 3d");

            // SrcRowPitch == 64 (padded), SrcDepthPitch == 0
            dc.UpdateSubresource(&tex, 0, None, src.as_ptr().cast(), row_pitch as u32, 0);
            let mut list = None;
            dc.FinishCommandList(false, Some(&mut list))
                .expect("finish list 3d");
            let list = list.expect("list 3d");
            ctx.ExecuteCommandList(&list, false);

            ctx.CopyResource(&staging, &tex);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m))
                .expect("map 3d staging");
            for z in 0..d as usize {
                for y in 0..h as usize {
                    let off = z * m.DepthPitch as usize + y * m.RowPitch as usize;
                    let row =
                        std::slice::from_raw_parts((m.pData as *const u8).add(off), row_bytes);
                    let want = (0x40 + z * 16 + y) as u8;
                    assert!(
                        row.iter().all(|&b| b == want),
                        "3D SrcDepthPitch==0 slice {z} row {y}: got {:02x?}, want {want:#04x}",
                        &row[..4]
                    );
                }
            }
            ctx.Unmap(&staging, 0);
        }
    }

    // ---- (3) Deferred 2D BC7 non-multiple-of-4 (13x9) with padded SrcRowPitch = 128 (> 64 B)
    {
        let (w, h) = (13u32, 9u32);
        let row_pitch = 128usize; // tight row = 4 blocks * 16 B = 64 B, 3 block rows
        let need =
            crate::format::tight_footprint(DXGI_FORMAT_BC7_UNORM.0 as u32, w, h, 1, row_pitch, 0);
        assert_eq!(need, 2 * 128 + 64);
        let mut src = GuardedBuf::new(need);
        src.as_mut_slice().fill(0x5a);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_BC7_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        let mut dc = None;
        // SAFETY: valid descriptor, tight guarded BC7 buffer, and live COM objects.
        unsafe {
            dev.CreateTexture2D(&desc, None, Some(&mut tex))
                .expect("bc7 tex");
            dev.CreateDeferredContext(0, Some(&mut dc))
                .expect("deferred ctx bc7");
            let tex = tex.expect("bc7 tex");
            let dc = dc.expect("deferred ctx bc7");
            dc.UpdateSubresource(&tex, 0, None, src.as_ptr().cast(), row_pitch as u32, 0);
            let mut list = None;
            dc.FinishCommandList(false, Some(&mut list))
                .expect("finish list bc7");
            ctx.ExecuteCommandList(&list.expect("list bc7"), false);
        }
    }
}

/// Rank-2 regression: immediate `UpdateSubresource` with an empty box (`left == right`,
/// `top == bottom`, `front == back`) or non-3D `back > 1` must not read `pSrcData` and must leave
/// the destination unchanged.
///
/// Uses a `PAGE_NOACCESS` pointer as `pSrcData`: on `origin/main` `e24f5fee54`, `row_pitch(f, 0)`
/// returned `block_bytes` (> 0), `row_count(f, 0)` returned `1` (> 0), and non-3D hardcoded
/// `slices = 1`, so every one of these calls dereferenced `pSrcData` and faulted (AV).
#[test]
fn immediate_update_subresource_empty_and_non_3d_back_boxes_copy_nothing() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    let (w, h) = (8u32, 4u32);
    let row_bytes = (w * 4) as usize;
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init_px = vec![0x11u8; row_bytes * h as usize];
    let sd = D3D11_SUBRESOURCE_DATA {
        pSysMem: init_px.as_ptr().cast(),
        SysMemPitch: row_bytes as u32,
        SysMemSlicePitch: 0,
    };
    let sdesc = D3D11_TEXTURE2D_DESC {
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        ..desc
    };
    let bdesc = D3D11_BUFFER_DESC {
        ByteWidth: 64,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let noaccess = GuardedBuf::new(0);
    let empty_boxes = [
        // left == right (empty X)
        D3D11_BOX {
            left: 4,
            top: 0,
            front: 0,
            right: 4,
            bottom: h,
            back: 1,
        },
        // top == bottom (empty Y)
        D3D11_BOX {
            left: 0,
            top: 2,
            front: 0,
            right: w,
            bottom: 2,
            back: 1,
        },
        // front == back (empty Z on 2D)
        D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: w,
            bottom: h,
            back: 0,
        },
        // non-3D back > 1 (out of bounds for 2D texture)
        D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: w,
            bottom: h,
            back: 2,
        },
    ];
    let empty_buf_boxes = [
        D3D11_BOX {
            left: 16,
            top: 0,
            front: 0,
            right: 16,
            bottom: 1,
            back: 1,
        },
        D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: 64,
            bottom: 0,
            back: 1,
        },
        D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: 64,
            bottom: 1,
            back: 0,
        },
    ];
    let mut tex = None;
    let mut staging = None;
    let mut buf = None;
    // SAFETY: `noaccess.as_ptr()` points to PAGE_NOACCESS; every UpdateSubresource below must
    // drop the empty/invalid box without reading a single byte.
    unsafe {
        dev.CreateTexture2D(&desc, Some(&sd), Some(&mut tex))
            .expect("tex");
        dev.CreateTexture2D(&sdesc, None, Some(&mut staging))
            .expect("staging");
        dev.CreateBuffer(&bdesc, None, Some(&mut buf)).expect("buf");
        let tex = tex.expect("tex");
        let staging = staging.expect("staging");
        let buf = buf.expect("buf");

        for b in &empty_boxes {
            ctx.UpdateSubresource(
                &tex,
                0,
                Some(b),
                noaccess.as_ptr().cast(),
                row_bytes as u32,
                4096,
            );
        }
        for b in &empty_buf_boxes {
            ctx.UpdateSubresource(&buf, 0, Some(b), noaccess.as_ptr().cast(), 0, 0);
        }

        ctx.CopyResource(&staging, &tex);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m))
            .expect("map");
        for y in 0..h as usize {
            let row = std::slice::from_raw_parts(
                (m.pData as *const u8).add(y * m.RowPitch as usize),
                row_bytes,
            );
            assert!(
                row.iter().all(|&b| b == 0x11),
                "empty/non-3D-back UpdateSubresource modified row {y}: {:02x?}",
                &row[..4]
            );
        }
        ctx.Unmap(&staging, 0);
    }
}
