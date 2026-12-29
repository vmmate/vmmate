// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Every signal blocked for a scope. A spin lock shared by the process's threads (or by several
//! processes) is held only inside one: a thread that Wine suspends with SIGUSR1, or an APC or
//! exit that interrupts it, while it holds the lock would otherwise leave every other thread
//! (its suspender included) spinning on it.

/// ntdll restores a mask kept with [`Blocked::keep`] from a 32-bit word.
#[cfg(target_os = "macos")]
const _: () = assert!(core::mem::size_of::<libc::sigset_t>() == 4);

/// Blocks every signal until dropped (then restores the thread's mask).
pub struct Blocked(libc::sigset_t);

impl Blocked {
    pub fn new() -> Blocked {
        // SAFETY: plain signal-mask calls on locals.
        unsafe {
            let mut all: libc::sigset_t = core::mem::zeroed();
            let mut old: libc::sigset_t = core::mem::zeroed();
            libc::sigfillset(&mut all);
            libc::pthread_sigmask(libc::SIG_BLOCK, &all, &mut old);
            Blocked(old)
        }
    }
}

impl Blocked {
    /// Leaves every signal blocked and gives back the mask to restore (the caller restores it).
    #[cfg(target_os = "macos")]
    pub fn keep(self) -> u32 {
        let old = self.0;
        core::mem::forget(self);
        old
    }

    /// The Linux test host (crate::host): signals 1-32 in Darwin's layout (bit `n - 1` for
    /// signal `n`); the real-time signals above have no place in ntdll's word.
    #[cfg(target_os = "linux")]
    pub fn keep(self) -> u32 {
        let old = self.0;
        core::mem::forget(self);
        (1..=32).fold(0, |m, s| {
            // SAFETY: sigismember reads the live local set.
            let on = unsafe { libc::sigismember(&old, s) } == 1;
            m | (on as u32) << (s - 1)
        })
    }
}

impl Default for Blocked {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Blocked {
    fn drop(&mut self) {
        // SAFETY: restores the mask taken in new().
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &self.0, core::ptr::null_mut()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocked(sig: i32) -> bool {
        // SAFETY: `cur` is a live sigset_t (plain C data, zeroed is valid); a null new set only
        // reads the current mask.
        unsafe {
            let mut cur: libc::sigset_t = core::mem::zeroed();
            libc::pthread_sigmask(libc::SIG_BLOCK, core::ptr::null(), &mut cur);
            libc::sigismember(&cur, sig) == 1
        }
    }

    #[test]
    fn signals_are_blocked_inside_and_restored_after() {
        assert!(!blocked(libc::SIGUSR1));
        {
            let _g = Blocked::new();
            assert!(blocked(libc::SIGUSR1) && blocked(libc::SIGQUIT));
        }
        assert!(!blocked(libc::SIGUSR1));
    }
}
