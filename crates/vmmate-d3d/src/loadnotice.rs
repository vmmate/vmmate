//! Showing a loader detour a DLL load it could not see: the platform-independent part.
//!
//! A program can detour the system's library-loading functions to act on a DLL before its first
//! use. Native code may load a library without passing through such a detour. So the first
//! creation call through a DLL's export asks [`give_chance`] to load that DLL once more through
//! each detoured loader function, which only adds a reference and lets the detour's owner act.
//!
//! The rules:
//! - Each detour (a loader function and the address its detour jumps to) is told once per DLL.
//! - A creation call made by the detour itself, on the same thread, does nothing here.
//! - One thread tells at a time; another waits for it, but only briefly: it may hold a lock the
//!   telling thread needs.
//! - After [`MAX_TRIES`] tellings a DLL is left alone for good.
//! - A creation function that is already detoured needs nothing.
//!
//! `com/hotpatch.rs` supplies the Windows side.
//!
//! Source: Wine's dlls/kernelbase/loader.c, how the LoadLibrary functions
//! reach LdrLoadDll:
//! <https://github.com/wine-mirror/wine/blob/master/dlls/kernelbase/loader.c>

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

/// Most loads shown per DLL in a process's lifetime.
pub const MAX_TRIES: u32 = 8;
/// How often a thread waits for another one's telling before it goes on without it.
pub const MAX_WAITS: u32 = 50;

/// Which thread is telling (its nonzero id), or 0.
#[derive(Debug, Default)]
pub struct Gate(AtomicU32);

struct Pass<'a>(&'a Gate);

enum Enter<'a> {
    Mine(Pass<'a>),
    /// This thread is already telling.
    Inside,
    Busy,
}

impl Gate {
    pub const fn new() -> Self {
        Self(AtomicU32::new(0))
    }

    fn enter(&self, thread: u32) -> Enter<'_> {
        match self
            .0
            .compare_exchange(0, thread, Ordering::Acquire, Ordering::Relaxed)
        {
            Ok(_) => Enter::Mine(Pass(self)),
            Err(t) if t == thread => Enter::Inside,
            Err(_) => Enter::Busy,
        }
    }
}

impl Drop for Pass<'_> {
    fn drop(&mut self) {
        self.0.0.store(0, Ordering::Release);
    }
}

/// What one DLL's loads were shown to: per loader function, the last detour's target.
#[derive(Debug)]
pub struct Ledger<const N: usize> {
    told: [AtomicUsize; N],
    tries: AtomicU32,
}

impl<const N: usize> Default for Ledger<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Ledger<N> {
    pub const fn new() -> Self {
        Self {
            told: [const { AtomicUsize::new(0) }; N],
            tries: AtomicU32::new(0),
        }
    }

    /// Whether to tell the detour of loader function `i` that jumps to `target`: once per target,
    /// at most [`MAX_TRIES`] times in all. Only the thread in the gate calls it.
    fn take(&self, i: usize, target: usize) -> bool {
        if self.told[i].load(Ordering::Relaxed) == target
            || self.tries.load(Ordering::Relaxed) >= MAX_TRIES
        {
            return false;
        }
        self.told[i].store(target, Ordering::Relaxed);
        self.tries.fetch_add(1, Ordering::Relaxed);
        true
    }
}

/// The Windows side of one creation call.
pub trait Host {
    /// Whether the creation function is detoured.
    fn creation_detoured(&self) -> bool;
    /// Where the detour on loader function `i` jumps, if there is one.
    fn loader_detour(&self, i: usize) -> Option<usize>;
    /// Loads the DLL through loader function `i`.
    fn load_through(&self, i: usize);
    /// One short wait for another thread.
    fn pause(&self);
}

/// Shows the DLL's load to every loader detour not told yet. True when the creation function got
/// detoured meanwhile: the caller then sends this call through that detour.
pub fn give_chance<const N: usize>(
    gate: &Gate,
    ledger: &Ledger<N>,
    thread: u32,
    host: &impl Host,
) -> bool {
    if host.creation_detoured() {
        return false;
    }
    for _ in 0..MAX_WAITS {
        match gate.enter(thread) {
            Enter::Inside => return false,
            Enter::Busy => host.pause(),
            Enter::Mine(_pass) => {
                for i in 0..N {
                    // (the thread waited for, or the load just shown, may have led to it)
                    if host.creation_detoured() {
                        return true;
                    }
                    if let Some(to) = host.loader_detour(i)
                        && ledger.take(i, to)
                    {
                        host.load_through(i);
                    }
                }
                return host.creation_detoured();
            }
        }
    }
    host.creation_detoured()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    /// Two loader functions; a load through one runs `on_load`.
    struct Fake<F: Fn(usize)> {
        detours: [AtomicUsize; 2],
        creation: AtomicBool,
        loads: AtomicU32,
        pauses: AtomicU32,
        on_load: F,
    }

    impl<F: Fn(usize)> Fake<F> {
        fn new(detours: [usize; 2], on_load: F) -> Self {
            Self {
                detours: detours.map(AtomicUsize::new),
                creation: AtomicBool::new(false),
                loads: AtomicU32::new(0),
                pauses: AtomicU32::new(0),
                on_load,
            }
        }
        fn loads(&self) -> u32 {
            self.loads.load(Ordering::SeqCst)
        }
    }

    impl<F: Fn(usize)> Host for Fake<F> {
        fn creation_detoured(&self) -> bool {
            self.creation.load(Ordering::SeqCst)
        }
        fn loader_detour(&self, i: usize) -> Option<usize> {
            Some(self.detours[i].load(Ordering::SeqCst)).filter(|&t| t != 0)
        }
        fn load_through(&self, i: usize) {
            self.loads.fetch_add(1, Ordering::SeqCst);
            (self.on_load)(i);
        }
        fn pause(&self) {
            self.pauses.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn without_a_detour_nothing_is_loaded() {
        let h = Fake::new([0, 0], |_| {});
        assert!(!give_chance(&Gate::new(), &Ledger::<2>::new(), 1, &h));
        assert_eq!(h.loads(), 0);
    }

    #[test]
    fn each_detour_is_told_once_per_dll() {
        let (g, dxgi, d3d9) = (Gate::new(), Ledger::<2>::new(), Ledger::<2>::new());
        let h = Fake::new([0, 0x10], |_| {});
        for _ in 0..3 {
            assert!(!give_chance(&g, &dxgi, 1, &h));
        }
        assert_eq!(h.loads(), 1);
        assert!(!give_chance(&g, &d3d9, 1, &h));
        assert_eq!(h.loads(), 2, "another DLL is another load");
        // a new detour on either function
        h.detours[0].store(0x20, Ordering::SeqCst);
        h.detours[1].store(0x30, Ordering::SeqCst);
        for _ in 0..3 {
            assert!(!give_chance(&g, &dxgi, 1, &h));
        }
        assert_eq!(h.loads(), 4);
    }

    #[test]
    fn a_detoured_creation_function_needs_nothing() {
        let h = Fake::new([0x10, 0], |_| {});
        h.creation.store(true, Ordering::SeqCst);
        assert!(!give_chance(&Gate::new(), &Ledger::<2>::new(), 1, &h));
        assert_eq!(h.loads(), 0);
    }

    #[test]
    fn a_detour_made_during_the_load_takes_the_call() {
        let creation = AtomicBool::new(false);
        struct H<'a>(&'a AtomicBool, AtomicU32);
        impl Host for H<'_> {
            fn creation_detoured(&self) -> bool {
                self.0.load(Ordering::SeqCst)
            }
            fn loader_detour(&self, i: usize) -> Option<usize> {
                Some(0x10 + i)
            }
            fn load_through(&self, _: usize) {
                self.1.fetch_add(1, Ordering::SeqCst);
                self.0.store(true, Ordering::SeqCst);
            }
            fn pause(&self) {}
        }
        let h = H(&creation, AtomicU32::new(0));
        let (g, l) = (Gate::new(), Ledger::<2>::new());
        assert!(give_chance(&g, &l, 1, &h));
        assert_eq!(h.1.load(Ordering::SeqCst), 1, "no load after the detour");
        // the detour calls the original: nothing more
        assert!(!give_chance(&g, &l, 1, &h));
    }

    #[test]
    fn it_never_runs_inside_itself() {
        static G: Gate = Gate::new();
        static L: Ledger<2> = Ledger::new();
        static OTHER: Ledger<2> = Ledger::new();
        let h = Fake::new([0x10, 0], |_| {
            // the detour creates objects itself, through this DLL and another
            let inner = Fake::new([0x10, 0x20], |_| {});
            assert!(!give_chance(&G, &L, 7, &inner));
            assert!(!give_chance(&G, &OTHER, 7, &inner));
            assert_eq!(inner.loads(), 0);
        });
        assert!(!give_chance(&G, &L, 7, &h));
        assert_eq!(h.loads(), 1);
    }

    #[test]
    fn it_gives_up_after_a_fixed_number_of_tries() {
        let (g, l) = (Gate::new(), Ledger::<2>::new());
        let h = Fake::new([1, 0], |_| {});
        for t in 1..100 {
            h.detours[0].store(t, Ordering::SeqCst);
            assert!(!give_chance(&g, &l, 1, &h));
        }
        assert_eq!(h.loads(), MAX_TRIES);
    }

    #[test]
    fn a_wait_for_a_stuck_thread_ends() {
        let (g, l) = (Gate::new(), Ledger::<2>::new());
        let _stuck = g.enter(1);
        let h = Fake::new([0x10, 0], |_| {});
        assert!(!give_chance(&g, &l, 2, &h));
        assert_eq!(h.loads(), 0);
        assert_eq!(h.pauses.load(Ordering::SeqCst), MAX_WAITS);
    }

    #[test]
    fn threads_share_one_telling() {
        let (g, l) = (Gate::new(), Ledger::<2>::new());
        let inside = AtomicU32::new(0);
        let h = Fake::new([0x10, 0], |_| {
            assert_eq!(inside.fetch_add(1, Ordering::SeqCst), 0);
            std::thread::sleep(std::time::Duration::from_millis(5));
            inside.fetch_sub(1, Ordering::SeqCst);
        });
        std::thread::scope(|s| {
            for t in 1..=8 {
                let (g, l, h) = (&g, &l, &h);
                s.spawn(move || give_chance(g, l, t, h));
            }
        });
        assert_eq!(h.loads(), 1);
    }
}
