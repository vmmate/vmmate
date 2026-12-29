//! Metal shared-event listeners and command-buffer completion handlers.
//!
//! Metal objects come in as plain pointers, so callers can use any Objective-C binding.

use std::ffi::{c_char, c_void};
use std::ptr::NonNull;
use std::sync::Mutex;
use std::time::Duration;

use block2::RcBlock;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};

use crate::MAX_LIMIT;
use crate::timeline::{Signaller, lock};

#[link(name = "Metal", kind = "framework")]
unsafe extern "C" {}

unsafe extern "C" {
    fn dispatch_queue_attr_make_with_qos_class(
        attr: *mut AnyObject,
        qos: libc::c_uint,
        relative_priority: libc::c_int,
    ) -> *mut AnyObject;
    fn dispatch_queue_create(label: *const c_char, attr: *mut AnyObject) -> *mut AnyObject;
    fn dispatch_release(q: *mut AnyObject);
}

/// Registers `f` to run once from `addCompletedHandler:` when `command_buffer` finishes on the GPU
/// (completed or error).
///
/// # Safety
/// `command_buffer` is a valid, not yet committed `id<MTLCommandBuffer>`.
pub unsafe fn on_completed(command_buffer: NonNull<c_void>, f: impl FnOnce() + Send + 'static) {
    let f = Mutex::new(Some(f));
    let block = RcBlock::new(move |_cb: *mut AnyObject| {
        let taken = lock(&f).take();
        if let Some(f) = taken {
            f();
        }
    });
    // SAFETY: `command_buffer` is a valid, uncommitted MTLCommandBuffer per the caller's contract;
    // the block's type matches MTLCommandBufferHandler, Metal copies it, and what it owns is Send.
    unsafe {
        let cb = command_buffer.cast::<AnyObject>();
        let _: () = msg_send![cb.as_ref(), addCompletedHandler: &*block];
    }
}

/// A Metal shared event observed from the CPU through an `MTLSharedEventListener`.
///
/// Wait on the CPU, register a callback with [`when_reached`](Self::when_reached), or let it
/// signal a step of [`HeldCommits`](crate::HeldCommits), which has a time limit. Callbacks run on
/// a serial dispatch queue of our own (one per `ForeignEvent`, so a bounded wait on one does not
/// hold up others) whose priority fits a game's frame.
pub struct ForeignEvent {
    event: Retained<AnyObject>,
    listener: Retained<AnyObject>,
}

// SAFETY: MTLSharedEvent and MTLSharedEventListener are both declared NS_SWIFT_SENDABLE.
unsafe impl Send for ForeignEvent {}
// SAFETY: as above.
unsafe impl Sync for ForeignEvent {}

impl ForeignEvent {
    /// # Safety
    /// `event` is a valid `id<MTLSharedEvent>`, for example from `newSharedEventWithHandle:`. It is
    /// retained here.
    pub unsafe fn new(event: NonNull<c_void>) -> Option<Self> {
        // SAFETY: `event` is a live object per caller contract; the dispatch queue is serial at
        // QOS_CLASS_USER_INTERACTIVE, retained by the listener and released here right after init.
        unsafe {
            let event = Retained::retain(event.as_ptr().cast::<AnyObject>())?;
            let attr = dispatch_queue_attr_make_with_qos_class(
                std::ptr::null_mut(),
                libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE as libc::c_uint,
                0,
            );
            let queue = dispatch_queue_create(c"vmmate.gpu-wait".as_ptr(), attr);
            if queue.is_null() {
                return None;
            }
            let alloc: Allocated<AnyObject> = msg_send![class!(MTLSharedEventListener), alloc];
            let listener: Option<Retained<AnyObject>> =
                msg_send![alloc, initWithDispatchQueue: queue];
            dispatch_release(queue);
            Some(Self {
                event,
                listener: listener?,
            })
        }
    }

    /// Blocks this thread until the event reaches `value`; false when `limit` (at most
    /// [`MAX_LIMIT`]) passed first.
    pub fn wait(&self, value: u64, limit: Duration) -> bool {
        let ms = limit.min(MAX_LIMIT).as_millis() as u64;
        // SAFETY: a method of MTLSharedEvent (macOS 12).
        unsafe { msg_send![&*self.event, waitUntilSignaledValue: value, timeoutMS: ms] }
    }

    /// Runs `f` once on the listener's dispatch queue when the event reaches `value`.
    pub fn when_reached(&self, value: u64, f: impl FnOnce() + Send + 'static) {
        let f = Mutex::new(Some(f));
        let block = RcBlock::new(move |_event: *mut AnyObject, _value: u64| {
            let taken = lock(&f).take();
            if let Some(f) = taken {
                f();
            }
        });
        // SAFETY: the block's type is MTLSharedEventNotificationBlock's; Metal copies it, and what
        // it owns may move to the listener's thread (a Mutex around an `FnOnce() + Send`).
        unsafe {
            let _: () = msg_send![&*self.event, notifyListener: &*self.listener, atValue: value, block: &*block];
        }
    }

    /// Signals `step` when the event reaches `value`. If that never happens, the step's own limit
    /// ends it.
    pub fn signal_at(&self, value: u64, step: Signaller) {
        self.when_reached(value, move || {
            let _ = step.signal();
        });
    }
}
