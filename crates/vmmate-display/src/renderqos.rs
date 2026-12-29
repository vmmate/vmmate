//! RENDER-QOS (on by default, `VMMATE_RENDER_QOS=0` off): every present entry marks its calling
//! thread, the app's presenting thread, through vmmate-nt's `vmm_pe_frame_thread` in the
//! engine's ntdll.so, which lifts the thread to USER_INITIATED 0 and keeps it there across
//! priority re-applies. The switch is read there; an engine without the export does nothing.

use std::ffi::c_void;
use std::sync::OnceLock;

/// Mark the calling thread as one that presents (cheap after the first call: one indirect call
/// and a thread-local read in ntdll.so).
pub(crate) fn frame_thread() {
    type F = unsafe extern "C" fn();
    static F: OnceLock<Option<F>> = OnceLock::new();
    let f = F.get_or_init(|| {
        let p = ntdll_sym(c"vmm_pe_frame_thread");
        // SAFETY: vmmate-nt's signature: extern "C" fn vmm_pe_frame_thread()
        (!p.is_null()).then(|| unsafe { std::mem::transmute::<*mut c_void, F>(p) })
    });
    if let Some(f) = *f {
        // SAFETY: an exported function of the loaded ntdll.so taking nothing.
        unsafe { f() };
    }
}

/// A symbol of the engine's ntdll.so: in the global namespace, else in the loaded image whose
/// path ends in `/ntdll.so` (as vmmate-x86's `jit::smc::ntdll_sym`). Null if absent.
fn ntdll_sym(name: &std::ffi::CStr) -> *mut c_void {
    // SAFETY: dyld queries and dlopen(RTLD_NOLOAD) of an image that is already loaded.
    unsafe {
        let f = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr());
        if !f.is_null() {
            return f;
        }
        #[cfg(target_os = "macos")]
        {
            unsafe extern "C" {
                fn _dyld_image_count() -> u32;
                fn _dyld_get_image_name(i: u32) -> *const libc::c_char;
            }
            for i in 0.._dyld_image_count() {
                let p = _dyld_get_image_name(i);
                if p.is_null()
                    || !std::ffi::CStr::from_ptr(p)
                        .to_bytes()
                        .ends_with(b"/ntdll.so")
                {
                    continue;
                }
                let h = libc::dlopen(p, libc::RTLD_NOW | libc::RTLD_NOLOAD);
                if h.is_null() {
                    continue;
                }
                let f = libc::dlsym(h, name.as_ptr());
                libc::dlclose(h);
                if !f.is_null() {
                    return f;
                }
            }
        }
        std::ptr::null_mut()
    }
}

#[cfg(test)]
mod tests {
    /// Outside an engine (no ntdll.so loaded) the mark does nothing, every time.
    #[test]
    fn without_the_engine_marking_is_a_no_op() {
        super::frame_thread();
        super::frame_thread();
        assert!(super::ntdll_sym(c"vmm_pe_frame_thread").is_null());
    }
}
