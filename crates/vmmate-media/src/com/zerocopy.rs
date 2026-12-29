//! M3 zero copy (docs/designs/mfplat-rust.md §5.3, docs/designs/d3d11-planar-video.md): a
//! decoded VideoToolbox picture reaches the app as an NV12 `ID3D11Texture2D` over the picture's
//! own IOSurface, through vmmate-d3d's private `vmm_d3d_texture_from_surface`, wrapped in an
//! `IMFDXGIBuffer` inside an `IMFTrackedSample`, as Windows' decoder hands out samples when it has
//! a D3D manager. The picture's pixel buffer stays alive (not reused by VideoToolbox's pool) for
//! as long as the texture lives: the texture holds a private-data reference to a small object
//! whose final release returns the frame handle.
//!
//! Nothing here touches the GPU itself: the texture is made by vmmate-d3d's executor.

use super::native;
use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use windows::Win32::Foundation::{E_NOINTERFACE, E_POINTER, HANDLE, HMODULE, S_OK};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleHandleExW, GetModuleHandleW, GetProcAddress,
};
use windows_core::{GUID, HRESULT, IUnknown, Interface, PCWSTR, s, w};

/// IID_ID3D11Device and IID_ID3D11Texture2D (d3d11.h), without the D3D11 bindings.
const IID_ID3D11_DEVICE: GUID = GUID::from_u128(0xdb6f6ddb_ac77_4e88_8253_819df9bbf140);
const IID_ID3D11_TEXTURE2D: GUID = GUID::from_u128(0x6f15aaf2_d208_4e89_9ab4_489535d34f9c);
/// The private-data key under which a texture keeps its frame alive (vmmate's own GUID).
const FRAME_KEY: GUID = GUID::from_u128(0x5f6b7f4e_2a1c_4d3e_9b8a_76e0c1d2a3b4);
const DXGI_FORMAT_NV12: u32 = 103;

type TextureFromSurface =
    unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32, *mut *mut c_void) -> HRESULT;

/// vmmate-d3d's import entry, when the process uses VMMate's D3D11 (else None: the decoder
/// then hands out system-memory samples).
fn entry() -> Option<TextureFromSurface> {
    // Kept once found; looked up again while not (the app may create its device later).
    static E: OnceLock<usize> = OnceLock::new();
    let p = match E.get() {
        Some(&p) => p,
        None => {
            // SAFETY: plain module/proc lookups; the module is only looked up, never loaded (an
            // app whose device is VMMate's has it loaded already).
            let p = unsafe {
                let m = GetModuleHandleW(w!("vmmate_d3d.dll")).ok()?;
                GetProcAddress(m, s!("vmm_d3d_texture_from_surface"))? as usize
            };
            *E.get_or_init(|| p)
        }
    };
    // SAFETY: the export's signature (crates/vmmate-d3d com/planar_tex.rs).
    Some(unsafe { std::mem::transmute::<usize, TextureFromSurface>(p) })
}

/// The decoder's D3D manager and its open device handle.
pub struct D3dManager {
    manager: IMFDXGIDeviceManager,
    handle: Option<HANDLE>,
}

// SAFETY: the manager is free-threaded (MF's DXGI device manager); the handle is an opaque
// token for it. Used under the MFT's lock.
unsafe impl Send for D3dManager {}

impl Drop for D3dManager {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            // SAFETY: a handle this manager opened.
            let _ = unsafe { self.manager.CloseDeviceHandle(h) };
        }
    }
}

impl D3dManager {
    /// From MFT_MESSAGE_SET_D3D_MANAGER's parameter (an IUnknown); E_NOINTERFACE when it is not a
    /// DXGI device manager (D3D9 managers are not taken).
    ///
    /// # Safety
    /// `param` is null or a live IUnknown pointer.
    pub unsafe fn from_param(param: usize) -> Result<D3dManager, HRESULT> {
        let raw = param as *mut c_void;
        // SAFETY: per the contract.
        let Some(unk) = (unsafe { IUnknown::from_raw_borrowed(&raw) }) else {
            return Err(E_POINTER);
        };
        let manager = unk
            .cast::<IMFDXGIDeviceManager>()
            .map_err(|_| E_NOINTERFACE)?;
        let mut m = D3dManager {
            manager,
            handle: None,
        };
        // Windows' decoder without hardware decoding for the manager's device refuses the
        // manager with E_NOINTERFACE (the caller then decodes to system memory). Ours decodes
        // into textures only on VMMate's Direct3D 11: any other device (Wine's wined3d) is
        // refused the same way, rather than accepted and then given system-memory samples a
        // D3D-aware caller does not expect (no IMFDXGIBuffer).
        if !m.is_vmmate_device() {
            return Err(E_NOINTERFACE);
        }
        Ok(m)
    }

    /// The manager's device is vmmate-d3d's (its import entry exists and the device's vtable
    /// lives in vmmate_d3d.dll). A manager with no device yet is taken (frames fall back to
    /// copies until it has one).
    fn is_vmmate_device(&mut self) -> bool {
        if entry().is_none() {
            return false;
        }
        // SAFETY: plain module lookup (never loads).
        let Ok(d3d) = (unsafe { GetModuleHandleW(w!("vmmate_d3d.dll")) }) else {
            return false;
        };
        self.with_device(|dev| {
            // SAFETY: dev is a live COM object: its first word is the vtable pointer, whose first
            // slot (QueryInterface) is code in the module that made the object.
            let qi = unsafe { **(dev as *const *const *const c_void) };
            let mut module = HMODULE::default();
            // SAFETY: an address lookup; the flag keeps the module's reference count unchanged.
            let found = unsafe {
                GetModuleHandleExW(
                    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                        | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                    PCWSTR(qi as *const u16),
                    &mut module,
                )
            };
            found.is_ok() && module == d3d
        })
        .unwrap_or(true)
    }

    /// Runs `f` with the manager's device locked (reopening the handle once if the app reset
    /// the device).
    fn with_device<R>(&mut self, f: impl FnOnce(*mut c_void) -> R) -> Option<R> {
        for _ in 0..2 {
            let h = match self.handle {
                Some(h) => h,
                // SAFETY: COM call on the live manager.
                None => match unsafe { self.manager.OpenDeviceHandle() } {
                    Ok(h) => {
                        self.handle = Some(h);
                        h
                    }
                    Err(_) => return None,
                },
            };
            let mut dev = std::ptr::null_mut();
            // SAFETY: the device comes back AddRef'd; released below.
            match unsafe {
                self.manager
                    // not blocking: with the MFT's lock held, waiting on a device lock an app
                    // thread holds could deadlock; a locked device means this frame is copied
                    .LockDevice(h, &IID_ID3D11_DEVICE, &mut dev, false)
            } {
                Ok(()) if !dev.is_null() => {
                    let r = f(dev);
                    // SAFETY: the reference LockDevice returned; then unlock our handle.
                    unsafe {
                        drop(IUnknown::from_raw(dev));
                        let _ = self.manager.UnlockDevice(h, false);
                    }
                    return Some(r);
                }
                Err(e) if e.code() == MF_E_DXGI_NEW_VIDEO_DEVICE => {
                    // SAFETY: the stale handle we opened.
                    let _ = unsafe { self.manager.CloseDeviceHandle(h) };
                    self.handle = None;
                }
                _ => return None,
            }
        }
        None
    }

    /// The decoder's next picture as an NV12 texture sample (`width` x `height`: the output
    /// type's frame size), or None when zero copy is not available here (no vmmate-d3d entry,
    /// its executor cannot import, no surface): the caller then copies the picture.
    pub fn sample(
        &mut self,
        dec: &mut native::NativeDecoder,
        width: u32,
        height: u32,
    ) -> Option<IMFSample> {
        let import = entry()?;
        let pic = dec.peek_surface()?;
        let mut guard = FrameGuard {
            frame: pic.frame,
            use_held: true,
        };
        // The texture is exactly the output frame (MF_MT_FRAME_SIZE: the macroblock-aligned size,
        // the visible area in its aperture): when the surface's memory cannot hold that, the
        // picture is copied instead (a smaller texture would break the type's promise).
        let (w, h) = (width, height);
        if w == 0
            || h == 0
            || w % 2 != 0
            || h % 2 != 0
            || pic.width < w
            || pic.height < h
            || pic.crop_x != 0
            || pic.crop_y != 0
        {
            return None;
        }
        let tex = self.with_device(|dev| {
            let mut out = std::ptr::null_mut();
            // SAFETY: dev is the locked ID3D11Device; out receives a new reference.
            let hr = unsafe { import(dev, pic.surface, DXGI_FORMAT_NV12, w, h, &mut out) };
            // SAFETY: on success `out` is an owned ID3D11Texture2D reference.
            (hr == S_OK && !out.is_null()).then(|| unsafe { IUnknown::from_raw(out) })
        })??;
        guard.adopted();
        native::frame_adopted(guard.frame);
        // From here the texture owns the frame (the pixel buffer lives until the texture is
        // released: its IOSurfaceID must not be reused before the executor looks it up).
        let keeper = FrameRefOwned::new(guard.take());
        // SAFETY: ID3D11DeviceChild::SetPrivateDataInterface (vtable slot 6) on the texture; it
        // takes its own reference to `keeper`.
        let hr = unsafe { set_private_data_interface(&tex, &FRAME_KEY, keeper.as_raw()) };
        if hr != S_OK {
            // the texture first, then the frame (the pixel buffer outlives the texture)
            drop(tex);
            drop(keeper);
            return None;
        }
        drop(keeper);
        // SAFETY: plain MF calls on new objects.
        unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&IID_ID3D11_TEXTURE2D, &tex, 0, false).ok()?;
            let _ = buffer.SetCurrentLength(w * h * 3 / 2);
            let sample = MFCreateTrackedSample().ok()?.cast::<IMFSample>().ok()?;
            sample.AddBuffer(&buffer).ok()?;
            Some(sample)
        }
    }
}

/// A frame handle from `peek_surface` with its surface use (the D3D lane's contract: one use per
/// import call, adopted by the texture on S_OK, ours to give back on any failure). Until handed
/// on, dropping it gives the use back and releases the frame.
struct FrameGuard {
    frame: u64,
    use_held: bool,
}

impl FrameGuard {
    /// The import succeeded: the texture owns the use now.
    fn adopted(&mut self) {
        self.use_held = false;
    }

    fn take(mut self) -> u64 {
        std::mem::take(&mut self.frame)
    }
}

impl Drop for FrameGuard {
    fn drop(&mut self) {
        if self.frame != 0 {
            if self.use_held {
                native::return_use(self.frame);
            }
            native::release_frame(self.frame);
        }
    }
}

/// # Safety
/// `tex` is a live D3D11 device child; `unk` a live IUnknown.
unsafe fn set_private_data_interface(tex: &IUnknown, key: &GUID, unk: *mut c_void) -> HRESULT {
    type SetPdi = unsafe extern "system" fn(*mut c_void, *const GUID, *mut c_void) -> HRESULT;
    // SAFETY: ID3D11DeviceChild's vtable: IUnknown (3), GetDevice, GetPrivateData,
    // SetPrivateData, SetPrivateDataInterface (slot 6).
    unsafe {
        let this = tex.as_raw();
        let vtbl = *(this as *const *const usize);
        let f: SetPdi = std::mem::transmute(*vtbl.add(6));
        f(this, key, unk)
    }
}

/// A plain COM object whose final release returns one frame handle.
#[repr(C)]
struct FrameRef {
    vtbl: &'static FrameRefVtbl,
    refs: AtomicU32,
    frame: u64,
}

#[repr(C)]
struct FrameRefVtbl {
    query_interface:
        unsafe extern "system" fn(*mut FrameRef, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut FrameRef) -> u32,
    release: unsafe extern "system" fn(*mut FrameRef) -> u32,
}

static FRAME_REF_VTBL: FrameRefVtbl = FrameRefVtbl {
    query_interface: fr_query_interface,
    add_ref: fr_add_ref,
    release: fr_release,
};

/// An owned reference to a FrameRef.
struct FrameRefOwned(*mut FrameRef);

impl FrameRefOwned {
    fn new(frame: u64) -> FrameRefOwned {
        FrameRefOwned(Box::into_raw(Box::new(FrameRef {
            vtbl: &FRAME_REF_VTBL,
            refs: AtomicU32::new(1),
            frame,
        })))
    }
}

impl FrameRefOwned {
    fn as_raw(&self) -> *mut c_void {
        self.0 as *mut c_void
    }
}

impl Drop for FrameRefOwned {
    fn drop(&mut self) {
        // SAFETY: our one reference.
        unsafe { fr_release(self.0) };
    }
}

unsafe extern "system" fn fr_query_interface(
    this: *mut FrameRef,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked pointers; this is live.
    unsafe {
        if *iid == IUnknown::IID {
            fr_add_ref(this);
            *out = this as *mut c_void;
            S_OK
        } else {
            *out = std::ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

unsafe extern "system" fn fr_add_ref(this: *mut FrameRef) -> u32 {
    // SAFETY: live object.
    unsafe { &*this }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn fr_release(this: *mut FrameRef) -> u32 {
    // SAFETY: live object until the last reference goes.
    let n = unsafe { &*this }.refs.fetch_sub(1, Ordering::Release) - 1;
    if n == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: the last reference.
        let b = unsafe { Box::from_raw(this) };
        native::release_frame(b.frame);
    }
    n
}
