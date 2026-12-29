//! Encodes a clear into a Metal command buffer.
//!
//! Metal objects come in as plain pointers, so callers can use any Objective-C binding.

use std::ffi::{CStr, c_char, c_void};
use std::ptr::NonNull;

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2::{Encode, Encoding, class, msg_send};

use crate::{ClearParams, ClearPlan};

#[link(name = "Metal", kind = "framework")]
unsafe extern "C" {}
#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {}

/// The shader, for a caller that builds its Metal libraries ahead of time.
pub const SOURCE: &CStr =
    match CStr::from_bytes_with_nul(concat!(include_str!("clear.metal"), "\0").as_bytes()) {
        Ok(s) => s,
        Err(_) => panic!("clear.metal contains a NUL"),
    };
/// The name of the shader's kernel.
pub const KERNEL: &CStr = c"vmmate_clear_buffer";

#[repr(C)]
#[derive(Clone, Copy)]
struct NSRange {
    location: usize,
    length: usize,
}

// SAFETY: two NSUIntegers, as Foundation declares it.
unsafe impl Encode for NSRange {
    const ENCODING: Encoding = Encoding::Struct("_NSRange", &[usize::ENCODING, usize::ENCODING]);
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MTLSize {
    width: usize,
    height: usize,
    depth: usize,
}

// SAFETY: three NSUIntegers in an unnamed struct, as Metal declares it.
unsafe impl Encode for MTLSize {
    const ENCODING: Encoding =
        Encoding::Struct("?", &[usize::ENCODING, usize::ENCODING, usize::ENCODING]);
}

/// The compiled shader. Make one per device and keep it.
pub struct ClearPipeline {
    state: Retained<AnyObject>,
    width: usize,
}

// SAFETY: MTLComputePipelineState is immutable and may be used from any thread.
unsafe impl Send for ClearPipeline {}
// SAFETY: as above.
unsafe impl Sync for ClearPipeline {}

/// The text of an NSError, which may be nil.
///
/// # Safety
/// `error` is nil or a live NSError.
unsafe fn message(error: *mut AnyObject) -> String {
    // SAFETY: NSError and NSString methods; nil is checked at each step.
    unsafe {
        let Some(error) = error.as_ref() else {
            return "Metal gave no reason".into();
        };
        let text: *mut AnyObject = msg_send![error, localizedDescription];
        let Some(text) = text.as_ref() else {
            return "Metal gave no reason".into();
        };
        let chars: *const c_char = msg_send![text, UTF8String];
        if chars.is_null() {
            return "Metal gave no reason".into();
        }
        CStr::from_ptr(chars).to_string_lossy().into_owned()
    }
}

impl ClearPipeline {
    /// Compiles the shader, which takes a while: do it when the device is made.
    ///
    /// # Safety
    /// `device` is a valid `id<MTLDevice>`.
    pub unsafe fn new(device: NonNull<c_void>) -> Result<Self, String> {
        autoreleasepool(|_| {
            // SAFETY: documented Metal and Foundation methods with arguments of their types; an
            // error pointer is read only after the call that sets it has failed.
            unsafe {
                let device = device.cast::<AnyObject>().as_ref();
                let string = class!(NSString);
                let source: Retained<AnyObject> =
                    msg_send![string, stringWithUTF8String: SOURCE.as_ptr()];
                let name: Retained<AnyObject> =
                    msg_send![string, stringWithUTF8String: KERNEL.as_ptr()];
                let mut error: *mut AnyObject = std::ptr::null_mut();
                let library: Option<Retained<AnyObject>> = msg_send![
                    device,
                    newLibraryWithSource: &*source,
                    options: std::ptr::null_mut::<AnyObject>(),
                    error: &mut error
                ];
                let library = library.ok_or_else(|| message(error))?;
                let function: Option<Retained<AnyObject>> =
                    msg_send![&*library, newFunctionWithName: &*name];
                let function = function.ok_or("the clear kernel is missing")?;
                Self::from_function(device, &function)
            }
        })
    }

    /// Makes the pipeline from an `id<MTLFunction>` of [`KERNEL`].
    ///
    /// # Safety
    /// `device` is an MTLDevice and `function` an MTLFunction of it.
    unsafe fn from_function(device: &AnyObject, function: &AnyObject) -> Result<Self, String> {
        // SAFETY: as in `new`.
        unsafe {
            let mut error: *mut AnyObject = std::ptr::null_mut();
            let state: Option<Retained<AnyObject>> = msg_send![
                device,
                newComputePipelineStateWithFunction: function,
                error: &mut error
            ];
            let state = state.ok_or_else(|| message(error))?;
            let width: usize = msg_send![&*state, maxTotalThreadsPerThreadgroup];
            Ok(Self {
                state,
                width: width.clamp(1, 256),
            })
        }
    }

    /// Encodes `plan` at the current end of `command_buffer`, in an encoder of its own, and returns the
    /// bytes it clears, for the statistics. An `Err` has encoded nothing.
    ///
    /// Its place among the other passes gives the order, provided that Metal tracks the buffer's
    /// hazards. For an untracked buffer (or one in an untracked heap) the caller adds the fences or
    /// barriers it uses between its own passes.
    ///
    /// # Safety
    /// `command_buffer` is a valid `id<MTLCommandBuffer>`, not committed and without an open encoder.
    /// `buffer` is a valid `id<MTLBuffer>` of the same device, at least as long as the `buffer_len` the
    /// plan was made with.
    pub unsafe fn encode(
        &self,
        command_buffer: NonNull<c_void>,
        buffer: NonNull<c_void>,
        plan: &ClearPlan,
    ) -> Result<u64, String> {
        autoreleasepool(|_| {
            // SAFETY: documented Metal methods with arguments of their types; the plan stays inside
            // the buffer, and each encoder is ended before this returns.
            unsafe {
                let command_buffer = command_buffer.cast::<AnyObject>().as_ref();
                let buffer = buffer.cast::<AnyObject>().as_ref();
                match *plan {
                    ClearPlan::Nothing => {}
                    ClearPlan::Fill { offset, len, byte } => {
                        let blit: Option<Retained<AnyObject>> =
                            msg_send![command_buffer, blitCommandEncoder];
                        let blit = blit.ok_or("no blit encoder")?;
                        let range = NSRange {
                            location: offset as usize,
                            length: len as usize,
                        };
                        let _: () =
                            msg_send![&*blit, fillBuffer: buffer, range: range, value: byte];
                        let _: () = msg_send![&*blit, endEncoding];
                    }
                    ClearPlan::Compute { .. } => {
                        let compute: Option<Retained<AnyObject>> =
                            msg_send![command_buffer, computeCommandEncoder];
                        let compute = compute.ok_or("no compute encoder")?;
                        let _: () = msg_send![&*compute, setComputePipelineState: &*self.state];
                        let _: () = msg_send![&*compute, setBuffer: buffer, offset: 0usize, atIndex: 0usize];
                        for d in plan.dispatches() {
                            let params: *const c_void = (&raw const d.params).cast();
                            let _: () = msg_send![&*compute, setBufferOffset: d.bind_offset as usize, atIndex: 0usize];
                            let _: () = msg_send![
                                &*compute,
                                setBytes: params,
                                length: size_of::<ClearParams>(),
                                atIndex: 1usize
                            ];
                            let line = |width| MTLSize {
                                width,
                                height: 1,
                                depth: 1,
                            };
                            let _: () = msg_send![
                                &*compute,
                                dispatchThreads: line(d.threads as usize),
                                threadsPerThreadgroup: line(self.width)
                            ];
                        }
                        let _: () = msg_send![&*compute, endEncoding];
                    }
                }
            }
            Ok(plan.cleared_bytes())
        })
    }
}
