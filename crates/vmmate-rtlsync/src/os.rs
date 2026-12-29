// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-rtlsync/LICENSE)
//! What the core needs from its face: the thread id, the per-thread alert (Windows'
//! `NtWaitForAlertByThreadId` / `NtAlertThreadByThreadId`), a yield, the legacy semaphore-handle path of
//! critical sections, and Wine's diagnostics. The PE faces get it from the ntdll glue as a C table
//! ([`crate::capi::OsTable`]); the host tests implement it on std threads.

/// What [`Os::log`] reports (Wine prints each as an ERR or WARN line).
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Log {
    /// a critical-section wait timed out (obj = the section, a = the waiter's tid, b = the owner's);
    /// the wait goes on for another 60 s
    CsTimeout = 1,
    /// `RtlLeaveCriticalSection` of a section that is not held (obj = the section)
    CsNotAcquired = 2,
    /// `RtlReleaseSRWLockExclusive` of a lock not held exclusive (obj = the lock)
    SrwNotExclusive = 3,
    /// `RtlReleaseSRWLockShared` of a lock held exclusive (obj = the lock)
    SrwIsExclusive = 4,
    /// `RtlReleaseSRWLockShared` of a lock not held shared (obj = the lock)
    SrwNotShared = 5,
    /// a critical-section wait during process shutdown returned at once (obj = the section)
    CsShutdown = 6,
}

pub trait Os {
    /// The calling thread's id (nonzero, unique among live threads): the TEB's `ClientId.UniqueThread`.
    fn thread_id(&self) -> u32;
    /// `NtWaitForAlertByThreadId(NULL, timeout)`: `timeout` is the caller's `LARGE_INTEGER` (null:
    /// forever; negative: relative, 100 ns units; otherwise absolute system time). Returns
    /// `STATUS_ALERTED`, `STATUS_TIMEOUT` or another status.
    ///
    /// # Safety
    /// `timeout` is null or readable.
    unsafe fn wait_alert(&self, timeout: *const i64) -> u32;
    /// `NtAlertThreadByThreadId(tid)`.
    fn alert(&self, tid: u32);
    /// `NtAlertMultipleThreadByThreadId`, or one alert each.
    fn alert_many(&self, tids: &[u32]) {
        for &t in tids {
            self.alert(t);
        }
    }
    /// `NtYieldExecution`.
    fn yield_now(&self);
    /// `NtWaitForSingleObject(sem, FALSE, -timeout_s seconds)` (a critical section's semaphore handle).
    fn sem_wait(&self, sem: usize, timeout_s: u32) -> u32;
    /// `NtReleaseSemaphore(sem, 1, NULL)`.
    fn sem_release(&self, sem: usize) -> u32;
    /// `RtlDllShutdownInProgress()`.
    fn shutdown_in_progress(&self) -> bool;
    /// `RtlRaiseStatus(status)`: raises a non-continuable exception; never returns.
    fn raise_status(&self, status: u32) -> !;
    /// A diagnostic Wine would print.
    fn log(&self, what: Log, obj: usize, a: u32, b: u32);
}
