//! ID3DBlob (ID3D10Blob): a reference-counted byte buffer. Every blob this crate returns is one
//! of these; blobs from Wine's d3dcompiler or an app are only read through their vtable.

use crate::com::{E_NOINTERFACE, E_POINTER, Guid, IID_ID3D10BLOB, IID_IUNKNOWN, S_OK, guid};
use core::ffi::c_void;
use core::sync::atomic::{AtomicU32, Ordering};

/// The ID3D10Blob vtable.
#[repr(C)]
pub struct BlobVtbl {
    pub query_interface: unsafe extern "system" fn(*mut Blob, *const Guid, *mut *mut c_void) -> i32,
    pub add_ref: unsafe extern "system" fn(*mut Blob) -> u32,
    pub release: unsafe extern "system" fn(*mut Blob) -> u32,
    pub get_buffer_pointer: unsafe extern "system" fn(*mut Blob) -> *mut c_void,
    pub get_buffer_size: unsafe extern "system" fn(*mut Blob) -> usize,
}

/// Our blob object (the vtable pointer first, as COM requires).
#[repr(C)]
pub struct Blob {
    vtbl: &'static BlobVtbl,
    refs: AtomicU32,
    /// 8-byte aligned storage (callers read shaders as DWORDs); `len` bytes are the blob.
    data: Box<[u64]>,
    len: usize,
}

static VTBL: BlobVtbl = BlobVtbl {
    query_interface,
    add_ref,
    release,
    get_buffer_pointer,
    get_buffer_size,
};

impl Blob {
    /// A new blob of `len` zero bytes, as a COM pointer with one reference; None when the
    /// allocation cannot be made.
    #[must_use]
    pub fn new(len: usize) -> Option<*mut Blob> {
        let words = len.div_ceil(8).max(1);
        let mut v: Vec<u64> = Vec::new();
        v.try_reserve_exact(words).ok()?;
        v.resize(words, 0);
        Some(Box::into_raw(Box::new(Blob {
            vtbl: &VTBL,
            refs: AtomicU32::new(1),
            data: v.into_boxed_slice(),
            len,
        })))
    }

    /// A new blob holding `bytes`.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<*mut Blob> {
        let b = Self::new(bytes.len())?;
        // SAFETY: a blob just made, of bytes.len() bytes, not shared yet.
        unsafe { (*b).bytes_mut().copy_from_slice(bytes) };
        Some(b)
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        let len = self.len;
        // SAFETY: `data` holds at least `len` bytes (len.div_ceil(8) words) and u8 has no
        // alignment or validity requirement.
        unsafe { core::slice::from_raw_parts_mut(self.data.as_mut_ptr().cast::<u8>(), len) }
    }
}

unsafe extern "system" fn query_interface(
    this: *mut Blob,
    riid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: COM contract: riid points to a GUID.
    let iid = unsafe { guid(riid) };
    if iid == Some(IID_IUNKNOWN) || iid == Some(IID_ID3D10BLOB) {
        // SAFETY: `this` is a live blob; out is writable (checked non-null).
        unsafe {
            add_ref(this);
            *out = this.cast();
        }
        return S_OK;
    }
    // SAFETY: as above.
    unsafe { *out = core::ptr::null_mut() };
    E_NOINTERFACE
}

unsafe extern "system" fn add_ref(this: *mut Blob) -> u32 {
    // SAFETY: COM contract: `this` is a live blob.
    unsafe { (*this).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut Blob) -> u32 {
    // SAFETY: COM contract: `this` is a live blob holding the caller's reference.
    let left = unsafe { (*this).refs.fetch_sub(1, Ordering::Release) } - 1;
    if left == 0 {
        core::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: the last reference: made by Box::into_raw in Blob::new.
        drop(unsafe { Box::from_raw(this) });
    }
    left
}

unsafe extern "system" fn get_buffer_pointer(this: *mut Blob) -> *mut c_void {
    // SAFETY: COM contract: `this` is a live blob.
    unsafe { (*this).data.as_mut_ptr().cast() }
}

unsafe extern "system" fn get_buffer_size(this: *mut Blob) -> usize {
    // SAFETY: COM contract: `this` is a live blob.
    unsafe { (*this).len }
}

/// Releases one reference of one of our blobs.
///
/// # Safety
/// `b` is a live blob made by this crate.
pub unsafe fn release_ours(b: *mut Blob) -> u32 {
    // SAFETY: by contract.
    unsafe { release(b) }
}

/// Any ID3D10Blob (ours, Wine's or an app's): the vtable prefix we call through.
#[repr(C)]
pub struct ForeignBlob {
    pub vtbl: *const BlobVtbl,
}

/// The bytes of any ID3D10Blob, or None for a null blob or null buffer with a nonzero size.
///
/// # Safety
/// `blob` is null or a live ID3D10Blob; the slice lives as long as the caller's reference.
pub unsafe fn foreign_bytes<'a>(blob: *mut ForeignBlob) -> Option<&'a [u8]> {
    if blob.is_null() {
        return None;
    }
    // SAFETY: a live ID3D10Blob by contract; its methods take the object pointer.
    unsafe {
        let v = &*(*blob).vtbl;
        let p = (v.get_buffer_pointer)(blob.cast());
        let n = (v.get_buffer_size)(blob.cast());
        if n == 0 {
            return Some(&[]);
        }
        (!p.is_null()).then(|| core::slice::from_raw_parts(p.cast::<u8>(), n))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The bytes of one of our blobs (tests).
    pub fn bytes<'a>(b: *mut Blob) -> &'a [u8] {
        // SAFETY: a live blob made by this crate.
        unsafe { foreign_bytes(b.cast()).unwrap() }
    }

    /// Release one of our blobs, returning the count left (tests).
    pub fn rel(b: *mut Blob) -> u32 {
        // SAFETY: a live blob made by this crate.
        unsafe { release(b) }
    }

    #[test]
    fn refcount_and_interfaces() {
        let b = Blob::from_bytes(b"abc").unwrap();
        assert_eq!(bytes(b), b"abc");
        let mut out = core::ptr::null_mut();
        // SAFETY: a live blob; valid GUID and out pointers.
        unsafe {
            assert_eq!(query_interface(b, &IID_ID3D10BLOB, &mut out), S_OK);
            assert_eq!(out, b.cast());
            assert_eq!(
                query_interface(b, &crate::com::IID_ID3D12SHADERREFLECTION, &mut out),
                E_NOINTERFACE
            );
            assert!(out.is_null());
        }
        assert_eq!(rel(b), 1);
        assert_eq!(rel(b), 0);
        let e = Blob::new(0).unwrap();
        // SAFETY: a live blob.
        unsafe {
            assert!(!get_buffer_pointer(e).is_null());
            assert_eq!(get_buffer_size(e), 0);
        }
        assert_eq!(rel(e), 0);
    }
}
