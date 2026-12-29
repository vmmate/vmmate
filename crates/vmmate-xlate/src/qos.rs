//! QoS of our own worker threads (never a guest thread).
//!
//! macOS: workers run at `QOS_CLASS_UTILITY` (the scheduler keeps them on E cores while P cores
//! are needed elsewhere); a thread waiting for a worker's result raises that worker to the waiter's
//! own class for the wait (`pthread_override_qos_class_start_np`, as prewarm.rs does for pipeline
//! builds). Elsewhere these are no-ops.

/// The calling thread, as a token [`Override::start`] accepts (0: none).
pub(crate) fn current_thread() -> usize {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: pthread_self has no preconditions.
        (unsafe { libc::pthread_self() }) as usize
    }
    #[cfg(not(target_os = "macos"))]
    {
        0
    }
}

/// Puts the calling thread (one of our workers) at utility QoS.
pub(crate) fn set_utility() {
    #[cfg(target_os = "macos")]
    // SAFETY: changes only the calling thread's own QoS class.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    // <pthread/qos.h>, macOS 10.10+; not in the libc crate.
    fn pthread_override_qos_class_start_np(
        thread: libc::pthread_t,
        class: libc::qos_class_t,
        relpri: libc::c_int,
    ) -> *mut libc::c_void;
    fn pthread_override_qos_class_end_np(o: *mut libc::c_void) -> libc::c_int;
    fn qos_class_self() -> libc::qos_class_t;
}

/// A QoS override on another thread, ended on drop.
pub(crate) struct Override(#[cfg(target_os = "macos")] *mut libc::c_void);

impl Override {
    /// Raises `thread` (a [`current_thread`] token of a live thread; 0 = none) to the calling
    /// thread's class. The caller holds the lock the target needs to finish its task, so the
    /// target is alive here.
    pub(crate) fn start(thread: usize) -> Option<Override> {
        if thread == 0 {
            return None;
        }
        #[cfg(target_os = "macos")]
        {
            // SAFETY: `thread` is a pthread_t of a live thread (see above); qos_class_self has no
            // preconditions.
            let o = unsafe {
                pthread_override_qos_class_start_np(thread as libc::pthread_t, qos_class_self(), 0)
            };
            (!o.is_null()).then_some(Override(o))
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }
}

impl Drop for Override {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        // SAFETY: an override start returned, ended once (any thread may end one).
        unsafe {
            pthread_override_qos_class_end_np(self.0);
        }
    }
}
