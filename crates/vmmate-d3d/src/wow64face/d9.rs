//! D9N §6f S3 (docs/designs/d3d9-wow64-native.md): the portable half of the i686 Direct3D 9 side,
//! tested on x86_64 and i686 alike.
//! - [FsCells]: the FsBlock seqlock in a device's d9 block. The companion is its one writer (under
//!   its own mutex) and bumps [d9::FS_SEQ] with a locked instruction before and after the stores
//!   (rev 2 M3); [FsCells::read] is the provider's reader rule (acquire load of the sequence,
//!   relaxed reads, acquire fence, reload; at most [FS_TRIES] tries, then None).
//! - [Blocks]: the live d9 blocks and who is inside one. A guest waiter on a block's lock word
//!   (d9::LOCK, d9::RESETTING) and a wake stub draining its teardown queue enter the block first;
//!   the final teardown dooms it, and the block is VirtualFreed only once nobody is inside (S1's
//!   open gap: a LOCK tail's waiter left the provider's quiesce count before
//!   it waits). A word in no live block is never waited on.
//! - [Shim] and [shim_of]: the i686-led rows (Class::Shim and Class::I686Only) the generated
//!   exports hand to the i686 shims instead of the private call.
use super::abi;
use abi::methods::METHODS;
use abi::{Class, Method, d9};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering, fence};

/// The provider's FsBlock reader gives up after this many odd or torn reads (R1: a scribbled odd
/// sequence never spins).
pub const FS_TRIES: u32 = 4;

/// What the FsBlock publishes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fs {
    /// fs9::STATE_*.
    pub state: u32,
    /// [d9::fs_flags].
    pub flags: u32,
    /// The fullscreen device window, 0 when windowed.
    pub window: u32,
}

/// The four FsBlock words of one d9 block.
pub struct FsCells<'a> {
    pub seq: &'a AtomicU32,
    pub state: &'a AtomicU32,
    pub flags: &'a AtomicU32,
    pub window: &'a AtomicU32,
}

impl<'a> FsCells<'a> {
    /// The cells of a block given as its first words ([d9::FS_SEQ] .. [d9::FS_WINDOW]).
    pub fn of(words: &'a [AtomicU32; 4]) -> Self {
        const _: () = assert!(
            d9::FS_SEQ == 0 && d9::FS_STATE == 4 && d9::FS_FLAGS == 8 && d9::FS_WINDOW == 12
        );
        FsCells {
            seq: &words[0],
            state: &words[1],
            flags: &words[2],
            window: &words[3],
        }
    }

    /// One writer at a time (the caller holds the companion's mutex). The sequence is odd while the
    /// stores run and even after; a sequence the app scribbled odd gets a second bump first, so
    /// the record is never published under a sequence the reader takes as stable.
    pub fn publish(&self, fs: Fs) {
        if self.seq.fetch_add(1, Ordering::Relaxed) & 1 == 1 {
            self.seq.fetch_add(1, Ordering::Relaxed);
        }
        fence(Ordering::Release);
        self.state.store(fs.state, Ordering::Relaxed);
        self.flags.store(fs.flags, Ordering::Relaxed);
        self.window.store(fs.window, Ordering::Relaxed);
        self.seq.fetch_add(1, Ordering::Release);
    }

    /// The provider's rule (rev 2 M3): None after [FS_TRIES] odd or changed sequences (the caller
    /// answers lost).
    pub fn read(&self) -> Option<Fs> {
        for _ in 0..FS_TRIES {
            let s0 = self.seq.load(Ordering::Acquire);
            if s0 & 1 == 1 {
                continue;
            }
            let fs = Fs {
                state: self.state.load(Ordering::Relaxed),
                flags: self.flags.load(Ordering::Relaxed),
                window: self.window.load(Ordering::Relaxed),
            };
            fence(Ordering::Acquire);
            if self.seq.load(Ordering::Relaxed) == s0 {
                return Some(fs);
            }
        }
        None
    }
}

struct Rec {
    base: u32,
    users: u32,
    doomed: bool,
}

/// The live d9 blocks (one per native device) and the threads inside each.
pub struct Blocks {
    recs: Mutex<Vec<Rec>>,
}

impl Default for Blocks {
    fn default() -> Self {
        Self::new()
    }
}

impl Blocks {
    pub const fn new() -> Self {
        Blocks {
            recs: Mutex::new(Vec::new()),
        }
    }

    fn recs(&self) -> std::sync::MutexGuard<'_, Vec<Rec>> {
        self.recs.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A block just VirtualAlloc'd for a device.
    pub fn add(&self, base: u32) {
        let mut r = self.recs();
        r.retain(|x| x.base != base);
        r.push(Rec {
            base,
            users: 0,
            doomed: false,
        });
    }

    /// Counts the caller inside the live block holding addr and returns its base; None when no
    /// live block holds it (never registered, doomed or freed: the caller must not touch it).
    pub fn enter(&self, addr: u32) -> Option<u32> {
        let mut r = self.recs();
        let rec = r
            .iter_mut()
            .find(|x| !x.doomed && addr >= x.base && addr - x.base < d9::BLOCK_LEN)?;
        rec.users += 1;
        Some(rec.base)
    }

    /// The caller leaves base. True when it was the last one inside a doomed block: the caller
    /// frees the block now (its record is gone).
    #[must_use]
    pub fn leave(&self, base: u32) -> bool {
        let mut r = self.recs();
        let Some(i) = r.iter().position(|x| x.base == base) else {
            return false;
        };
        r[i].users = r[i].users.saturating_sub(1);
        let free = r[i].doomed && r[i].users == 0;
        if free {
            r.swap_remove(i);
        }
        free
    }

    /// The device's final teardown: no one enters base from now on. True when nobody is inside, so
    /// the caller frees it now; otherwise the last [Blocks::leave] does. A block never added: true
    /// (nobody can be inside).
    #[must_use]
    pub fn doom(&self, base: u32) -> bool {
        let mut r = self.recs();
        let Some(i) = r.iter().position(|x| x.base == base) else {
            return true;
        };
        r[i].doomed = true;
        let free = r[i].users == 0;
        if free {
            r.swap_remove(i);
        }
        free
    }

    /// Drops a block that was never handed to a device (a refused or failed probe); false when
    /// someone is inside (then it is doomed and the last leave frees it).
    #[must_use]
    pub fn remove(&self, base: u32) -> bool {
        self.doom(base)
    }

    /// Whether base is registered (live, or doomed with someone inside).
    pub fn holds(&self, base: u32) -> bool {
        self.recs().iter().any(|x| x.base == base)
    }

    /// Who is inside base (tests and the stats line).
    pub fn users(&self, base: u32) -> u32 {
        self.recs()
            .iter()
            .find(|x| x.base == base)
            .map_or(0, |x| x.users)
    }
}

/// The i686-led rows: what the generated export of a Class::Shim or Class::I686Only row runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shim {
    Present,
    PresentEx,
    SwapChainPresent,
    Reset,
    ResetEx,
    SetMaximumFrameLatency,
    GetMaximumFrameLatency,
    WaitForVBlank,
    GetRasterStatus,
    SwapChainGetRasterStatus,
    SetCursorProperties,
    SetCursorPosition,
    ShowCursor,
    SetGammaRamp,
    GetDC,
    ReleaseDC,
    CreateAdditionalSwapChain,
    TestCooperativeLevel,
    CheckDeviceState,
    GetDirect3D,
}

/// The shim of row m (None for every row the provider serves).
pub fn shim_of(m: &Method) -> Option<Shim> {
    use Shim::*;
    let s = match (m.iface, m.name) {
        ("IDirect3DDevice9", "Present") => Present,
        ("IDirect3DDevice9Ex", "PresentEx") => PresentEx,
        ("IDirect3DSwapChain9", "Present") => SwapChainPresent,
        ("IDirect3DDevice9", "Reset") => Reset,
        ("IDirect3DDevice9Ex", "ResetEx") => ResetEx,
        ("IDirect3DDevice9Ex", "SetMaximumFrameLatency") => SetMaximumFrameLatency,
        ("IDirect3DDevice9Ex", "GetMaximumFrameLatency") => GetMaximumFrameLatency,
        ("IDirect3DDevice9Ex", "WaitForVBlank") => WaitForVBlank,
        ("IDirect3DDevice9", "GetRasterStatus") => GetRasterStatus,
        ("IDirect3DSwapChain9", "GetRasterStatus") => SwapChainGetRasterStatus,
        ("IDirect3DDevice9", "SetCursorProperties") => SetCursorProperties,
        ("IDirect3DDevice9", "SetCursorPosition") => SetCursorPosition,
        ("IDirect3DDevice9", "ShowCursor") => ShowCursor,
        ("IDirect3DDevice9", "SetGammaRamp") => SetGammaRamp,
        ("IDirect3DSurface9", "GetDC") => GetDC,
        ("IDirect3DSurface9", "ReleaseDC") => ReleaseDC,
        ("IDirect3DDevice9", "CreateAdditionalSwapChain") => CreateAdditionalSwapChain,
        ("IDirect3DDevice9", "TestCooperativeLevel") => TestCooperativeLevel,
        ("IDirect3DDevice9Ex", "CheckDeviceState") => CheckDeviceState,
        ("IDirect3DDevice9", "GetDirect3D") => GetDirect3D,
        _ => return None,
    };
    Some(s)
}

/// Whether row m's export is an i686 shim ([shim_of]) rather than the private call.
pub fn is_shim_row(m: &Method) -> bool {
    matches!(m.class(), Some(Class::Shim | Class::I686Only))
}

/// A D3D9 private step ([d9::private]): it reaches the provider only through the private call,
/// so its tail records always carry VIA_PRIVATE.
pub fn is_private9(method: u16) -> bool {
    (d9::private::FIRST..=d9::private::LAST).contains(&method)
}

/// The id of (iface, name) in the method table.
pub fn id_of(iface: &str, name: &str) -> Option<u16> {
    METHODS
        .iter()
        .find(|m| m.iface == iface && m.name == name)
        .map(|m| m.id)
}

/// Present's vblank count from D3DPRESENT_INTERVAL_* (com.rs SwapChain9::present).
pub fn sync_of(interval: u32) -> u32 {
    match interval {
        0x8000_0000 => 0,
        0 | 1 => 1,
        2 => 2,
        4 => 3,
        8 => 4,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_shim_and_i686_only_row_has_a_shim_and_no_other_row_does() {
        let mut n9 = 0;
        let mut dxgi = Vec::new();
        for m in METHODS {
            if m.id >= abi::methods::FIRST9 {
                assert_eq!(
                    is_shim_row(m),
                    shim_of(m).is_some(),
                    "{}::{} class and shim disagree",
                    m.iface,
                    m.name
                );
                n9 += usize::from(is_shim_row(m));
            } else {
                assert!(
                    shim_of(m).is_none(),
                    "D3D9 shim_of on {}::{}",
                    m.iface,
                    m.name
                );
                if is_shim_row(m) {
                    dxgi.push((m.iface, m.name));
                }
            }
        }
        assert_eq!(n9, 20, "17 D3D9 Shim and 3 D3D9 I686Only rows");
        assert_eq!(
            dxgi,
            [
                ("IDXGIFactory", "CreateSwapChain"),
                ("IDXGISwapChain", "SetFullscreenState"),
                ("IDXGISwapChain", "ResizeTarget"),
                ("ID3D11Device", "CreateClassLinkage"),
            ],
            "4 DXGI/D3D11 Shim rows"
        );
    }

    #[test]
    fn shim_rows_bind_t1_and_return_in_eax() {
        for m in METHODS.iter().filter(|m| is_shim_row(m)) {
            assert!(m.binds_t1(), "{}::{}", m.iface, m.name);
        }
    }

    #[test]
    fn private_ids_are_outside_the_method_table() {
        assert!(usize::from(d9::private::FIRST) >= METHODS.len());
        assert!(is_private9(d9::private::RESET_PREPARE));
        assert!(!is_private9(0));
        assert!(!is_private9(d9::private::LAST + 1));
    }

    #[test]
    fn fs_seqlock_round_trips_and_refuses_odd() {
        let w: [AtomicU32; 4] = Default::default();
        let c = FsCells::of(&w);
        assert_eq!(c.read(), Some(Fs::default()));
        let fs = Fs {
            state: 1,
            flags: d9::fs_flags::OCCLUDED,
            window: 0x1234,
        };
        c.publish(fs);
        assert_eq!(w[0].load(Ordering::Relaxed) & 1, 0);
        assert_eq!(c.read(), Some(fs));
        w[0].store(7, Ordering::Relaxed);
        assert_eq!(
            c.read(),
            None,
            "an odd sequence answers lost after FS_TRIES"
        );
        c.publish(Fs::default());
        assert_eq!(
            w[0].load(Ordering::Relaxed) & 1,
            0,
            "a scribbled odd sequence heals"
        );
        assert_eq!(c.read(), Some(Fs::default()));
    }

    #[test]
    fn fs_seqlock_never_tears_under_a_writer() {
        let w: std::sync::Arc<[AtomicU32; 4]> = std::sync::Arc::new(Default::default());
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = {
            let (w, stop) = (w.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut i = 0u32;
                while !stop.load(Ordering::Relaxed) {
                    i = i.wrapping_add(1);
                    FsCells::of(&w).publish(Fs {
                        state: i,
                        flags: i,
                        window: i,
                    });
                }
            })
        };
        let mut seen = 0;
        for _ in 0..200_000 {
            if let Some(f) = FsCells::of(&w).read() {
                assert!(f.state == f.flags && f.flags == f.window, "torn: {f:?}");
                seen += 1;
            }
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
        assert!(seen > 0);
    }

    #[test]
    fn a_doomed_block_waits_for_its_last_user() {
        let b = Blocks::new();
        b.add(0x10_0000);
        assert_eq!(b.enter(0x10_0000 + d9::LOCK), Some(0x10_0000));
        assert_eq!(b.enter(0x10_0000 + d9::RESETTING), Some(0x10_0000));
        assert_eq!(b.enter(0x10_0000 + d9::BLOCK_LEN), None, "past the block");
        assert_eq!(b.enter(0x20_0000), None, "no block there");
        assert_eq!(b.users(0x10_0000), 2);
        assert!(!b.doom(0x10_0000), "two users inside");
        assert_eq!(b.enter(0x10_0000 + d9::LOCK), None, "doomed: nobody enters");
        assert!(!b.leave(0x10_0000));
        assert!(b.leave(0x10_0000), "the last user frees it");
        assert!(!b.holds(0x10_0000));
        assert!(!b.leave(0x10_0000), "gone: nothing to free twice");
    }

    #[test]
    fn a_block_nobody_is_in_is_freed_by_doom() {
        let b = Blocks::new();
        b.add(0x30_0000);
        assert!(b.doom(0x30_0000));
        assert!(!b.holds(0x30_0000));
        assert!(b.doom(0x40_0000), "never added");
    }

    #[test]
    fn block_users_race_the_doom() {
        let b = std::sync::Arc::new(Blocks::new());
        for round in 0..200u32 {
            let base = 0x100_0000 + round * 0x2_0000;
            b.add(base);
            let freed = std::sync::Arc::new(AtomicU32::new(0));
            let ts: Vec<_> = (0..4)
                .map(|_| {
                    let (b, freed) = (b.clone(), freed.clone());
                    std::thread::spawn(move || {
                        for _ in 0..50 {
                            if let Some(at) = b.enter(base + d9::LOCK) {
                                std::hint::spin_loop();
                                if b.leave(at) {
                                    freed.fetch_add(1, Ordering::SeqCst);
                                }
                            }
                        }
                    })
                })
                .collect();
            if b.doom(base) {
                freed.fetch_add(1, Ordering::SeqCst);
            }
            for t in ts {
                t.join().unwrap();
            }
            assert_eq!(freed.load(Ordering::SeqCst), 1, "freed exactly once");
            assert!(!b.holds(base));
        }
    }

    #[test]
    fn sync_matches_the_i686_swap_chain() {
        assert_eq!(sync_of(0x8000_0000), 0);
        assert_eq!(sync_of(0), 1);
        assert_eq!(sync_of(8), 4);
        assert_eq!(sync_of(3), 1);
    }
}
