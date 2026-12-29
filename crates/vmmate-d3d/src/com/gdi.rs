//! IDXGISurface1::GetDC / ReleaseDC of GDI-compatible 2D textures
//! (D3D11_RESOURCE_MISC_GDI_COMPATIBLE, B8G8R8A8 formats): GetDC hands out a DC over
//! memory of our own holding subresource 0 (read back through a staging copy, skipped when
//! the caller discards the contents), made with D3DKMTCreateDCFromMemory as Wine's
//! wined3d does (a DIB without a section, as Windows' DXGI hands out); ReleaseDC writes
//! the memory (or its dirty rectangle) back with UpdateSubresource and frees the DC. One
//! DC per texture at a time, as in DXGI.

use super::*;
use windows::Win32::Foundation::NTSTATUS;
use windows::Win32::Graphics::Gdi::{CreateCompatibleDC, DeleteDC, GdiFlush, HDC};

/// D3DKMT_CREATEDCFROMMEMORY.
#[repr(C)]
struct CreateDcFromMemory {
    memory: *mut c_void,
    format: u32,
    width: u32,
    height: u32,
    pitch: u32,
    device_dc: HDC,
    color_table: *mut c_void,
    dc: HDC,
    bitmap: HANDLE,
}

/// D3DKMT_DESTROYDCFROMMEMORY.
#[repr(C)]
struct DestroyDcFromMemory {
    dc: HDC,
    bitmap: HANDLE,
}

windows_core::link!("gdi32.dll" "system" fn D3DKMTCreateDCFromMemory(desc: *mut CreateDcFromMemory) -> NTSTATUS);
windows_core::link!("gdi32.dll" "system" fn D3DKMTDestroyDCFromMemory(desc: *const DestroyDcFromMemory) -> NTSTATUS);

/// D3DDDIFMT_A8R8G8B8: B8G8R8A8 in memory.
const DDIFMT_A8R8G8B8: u32 = 21;

/// A DC handed out by GetDC (handles as integers: the state is shared across threads),
/// and the memory it draws into (`width * 4` bytes per row).
pub(super) struct GdiDc {
    hdc: usize,
    bitmap: usize,
    mem: Vec<u8>,
}

impl Drop for GdiDc {
    /// The DC and its bitmap go before the memory they draw into: at ReleaseDC, and when
    /// the texture goes with a DC still out (an app that never called ReleaseDC, or a swap
    /// chain's buffer dropped by ResizeBuffers).
    fn drop(&mut self) {
        // SAFETY: the DC and bitmap GetDC made, destroyed once; `mem` is freed after.
        unsafe {
            let _ = D3DKMTDestroyDCFromMemory(&DestroyDcFromMemory {
                dc: HDC(self.hdc as *mut c_void),
                bitmap: HANDLE(self.bitmap as *mut c_void),
            });
        }
    }
}

pub(super) const MISC_GDI_COMPATIBLE: u32 = 0x200;

/// The formats GDI interop allows (B8G8R8A8: UNORM, TYPELESS, SRGB; not the X8 ones).
pub(super) fn gdi_format(f: DXGI_FORMAT) -> bool {
    matches!(f.0, 87 | 90 | 91)
}

impl Texture2D_Impl {
    pub(super) fn dxgi_surface1_get_dc(&self, discard: BOOL) -> Result<HDC> {
        if self.desc.MiscFlags & MISC_GDI_COMPATIBLE == 0 || !gdi_format(self.desc.Format) {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        // the device's multithread lock first (the readback's context calls take it when
        // the app turned protection on): lock order multithread, then this slot, as the
        // desktop present; it also keeps the copy and the Map together
        let mt = self
            .device
            .cast_object_ref::<Device>()
            .ok()
            .map(|d| d.mt.clone());
        let _mt = mt.as_deref().map(mt::MtLock::hold);
        let mut slot = self.gdi.lock().map_err(|_| Error::from(E_FAIL))?;
        if slot.is_some() {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        let (w, h) = (self.desc.Width, self.desc.Height);
        let mut mem = vec![0u8; w as usize * h as usize * 4];
        if !discard.as_bool() && !self.read_into(mem.as_mut_ptr(), w, h) {
            // no contents to hand out: not a DC of zeros
            return Err(E_FAIL.into());
        }
        // SAFETY: plain GDI calls; `mem` holds `h` rows of `w * 4` bytes and lives (in the
        // slot) until ReleaseDC destroys the DC.
        let (hdc, bitmap) = unsafe {
            let device_dc = CreateCompatibleDC(None);
            let mut desc = CreateDcFromMemory {
                memory: mem.as_mut_ptr().cast(),
                format: DDIFMT_A8R8G8B8,
                width: w,
                height: h,
                pitch: w * 4,
                device_dc,
                color_table: std::ptr::null_mut(),
                dc: HDC::default(),
                bitmap: HANDLE::default(),
            };
            let status = D3DKMTCreateDCFromMemory(&mut desc);
            let _ = DeleteDC(device_dc);
            if status.is_err() || desc.dc.is_invalid() {
                return Err(E_FAIL.into());
            }
            (desc.dc, desc.bitmap)
        };
        *slot = Some(GdiDc {
            hdc: hdc.0 as usize,
            bitmap: bitmap.0 as usize,
            mem,
        });
        Ok(hdc)
    }

    pub(super) fn dxgi_surface1_release_dc(&self, dirty: *const RECT) -> Result<()> {
        let dc = self
            .gdi
            .lock()
            .map_err(|_| Error::from(E_FAIL))?
            .take()
            .ok_or(Error::from(DXGI_ERROR_INVALID_CALL))?;
        // GDI's batched drawing into the memory lands first; the DC goes after the write
        // back (`dc`'s Drop)
        // SAFETY: plain call.
        let _ = unsafe { GdiFlush() };
        let (w, h) = (self.desc.Width as i32, self.desc.Height as i32);
        // SAFETY: the app passes a rectangle or null.
        let r = unsafe { dirty.as_ref() }.copied().unwrap_or(RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        });
        let (l, t) = (r.left.clamp(0, w), r.top.clamp(0, h));
        let (rr, b) = (r.right.clamp(l, w), r.bottom.clamp(t, h));
        if rr > l && b > t {
            let pitch = self.desc.Width * 4;
            let bx = D3D11_BOX {
                left: l as u32,
                top: t as u32,
                front: 0,
                right: rr as u32,
                bottom: b as u32,
                back: 1,
            };
            let at = (t as usize) * pitch as usize + (l as usize) * 4;
            // SAFETY: COM calls on this texture's device; the box lies inside the memory.
            unsafe {
                if let Ok(ctx) = self.device.GetImmediateContext() {
                    let me: ID3D11Texture2D = self.to_interface();
                    ctx.UpdateSubresource(
                        &me,
                        0,
                        Some(&bx),
                        dc.mem.as_ptr().add(at).cast(),
                        pitch,
                        0,
                    );
                }
            }
        }
        Ok(())
    }

    /// Subresource 0 into `dst` (`w * h` 32-bit pixels, rows `w * 4` apart) through a
    /// staging copy; false when it could not be read.
    fn read_into(&self, dst: *mut u8, w: u32, h: u32) -> bool {
        let desc = D3D11_TEXTURE2D_DESC {
            MipLevels: 1,
            ArraySize: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            ..self.desc
        };
        // SAFETY: COM calls on this texture's device; the mapping is read while mapped,
        // `RowPitch` apart for `h` rows; `dst` holds `w * h * 4` bytes.
        unsafe {
            let Ok(ctx) = self.device.GetImmediateContext() else {
                return false;
            };
            let mut staging = None;
            if self
                .device
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .is_err()
            {
                return false;
            }
            let Some(staging) = staging else { return false };
            let me: ID3D11Texture2D = self.to_interface();
            ctx.CopySubresourceRegion(&staging, 0, 0, 0, 0, &me, 0, None);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            if ctx
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m))
                .is_err()
            {
                return false;
            }
            let row = w as usize * 4;
            for y in 0..h as usize {
                std::ptr::copy_nonoverlapping(
                    (m.pData as *const u8).add(y * m.RowPitch as usize),
                    dst.add(y * row),
                    row,
                );
            }
            ctx.Unmap(&staging, 0);
        }
        true
    }
}
