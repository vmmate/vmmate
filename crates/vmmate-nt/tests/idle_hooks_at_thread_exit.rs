//! vmmate idle tick, crash 2026-10-19 (SIGSEGV at 0x3d8 in ntdll's `vmm_idle_enter`): a thread's
//! K3 destructor (`sync::wait::thread_exit`) takes the dispatcher lock; while another thread holds
//! it, the exiting thread sleeps on it. Darwin clears every thread-specific key, in ascending key
//! order, before later destructors run, so ntdll's TEB key (created long before K3's) already reads
//! NULL there, and an idle hook called from that sleep dereferenced the missing TEB.
//!
//! This test runs in a process of its own so that a stand-in TEB key is created before K3's key,
//! as in Wine. Its idle hooks count every call: the workers only claim a K3 wait block and exit
//! (no wait of their own), the holder holds the lock without waiting and the main thread only
//! joins, so any hook call is one from an exiting thread's lock wait.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use vmmate_nt::sync::{K, os, wait};

static HOOK_CALLS: AtomicUsize = AtomicUsize::new(0);
static TEB_GONE: AtomicUsize = AtomicUsize::new(0);
static FAKE_TEB_KEY: AtomicUsize = AtomicUsize::new(0);

extern "C" fn hook() {
    HOOK_CALLS.fetch_add(1, Ordering::SeqCst);
    let k = FAKE_TEB_KEY.load(Ordering::SeqCst) as libc::pthread_key_t;
    // SAFETY: a valid key.
    if unsafe { libc::pthread_getspecific(k) }.is_null() {
        TEB_GONE.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn threads_exiting_while_the_dispatcher_lock_is_held_run_no_idle_hooks() {
    // the stand-in TEB key first: a lower key number than K3's, cleared before its destructor
    let mut key: libc::pthread_key_t = 0;
    // SAFETY: plain libc call, no destructor (as Wine's teb_key).
    assert_eq!(unsafe { libc::pthread_key_create(&mut key, None) }, 0);
    FAKE_TEB_KEY.store(key as usize, Ordering::SeqCst);
    os::vmm_nt_set_idle_hooks(Some(hook), Some(hook));

    for _round in 0..20 {
        let n = 8;
        // claimed (claiming takes the lock), then the lock is held, then they exit
        let claimed = Arc::new(Barrier::new(n + 1));
        let go = Arc::new(Barrier::new(n + 1));
        let workers: Vec<_> = (0..n)
            .map(|_| {
                let (claimed, go) = (claimed.clone(), go.clone());
                std::thread::spawn(move || {
                    // SAFETY: a valid key; the value only marks "has a TEB".
                    unsafe { libc::pthread_setspecific(key, std::ptr::dangling::<libc::c_void>()) };
                    let _ = wait::current(); // claims the K3 block: its destructor runs at exit
                    claimed.wait();
                    go.wait();
                    // exit now, while the lock is held: thread_exit waits for it
                })
            })
            .collect();
        claimed.wait();
        K.lock.lock();
        go.wait();
        std::thread::sleep(Duration::from_millis(30));
        K.lock.unlock();
        for w in workers {
            w.join().unwrap();
        }
    }
    os::vmm_nt_set_idle_hooks(None, None);
    assert_eq!(
        HOOK_CALLS.load(Ordering::SeqCst),
        0,
        "idle hooks ran in exiting threads ({} with the TEB key already cleared)",
        TEB_GONE.load(Ordering::SeqCst)
    );
}
