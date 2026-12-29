// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! MMCSS for Windows threads (docs/designs/pecores.md "MMCSS"). On by default: it follows pecores, which
//! `VMMATE_CPU_TOPO` turns on unless it is `0` (or `VMMATE_NT_ON=pecores`), and needs `peprio` on
//! (`VMMATE_NT_OFF=peprio` or `VMMATE_QOS=0` turn it off). Wine's `avrt` is a stub; with the switch
//! on its `AvSetMmThreadCharacteristics`,
//! `AvRevertMmThreadCharacteristics` and `AvSetMmThreadPriority` come here through
//! `NtSetInformationThread(current, ThreadVmmMmcss)` with a fixed-size [`MmcssReq`].
//!
//! - "Pro Audio" and "Audio" (and any High-category task from the registry): Mach time-constraint,
//!   preemptible, period 3 ms (Pro Audio) or 10 ms, computation half the period, constraint = period.
//! - Medium-category tasks (Games, Playback, Capture, Distribution, Window Manager): a boost to a
//!   virtual Windows priority 11..=14 (USER_INTERACTIVE 0..-3), Low ones to 10 (USER_INITIATED 0);
//!   the thread's class is the higher of its own priority's and the boost.
//! - A revert of a time-constraint thread ends the constraint (THREAD_STANDARD_POLICY). That thread
//!   left QoS for good (measured, macOS 27), so it applies Wine's precedence for its priority on
//!   itself from then on (`legacy`).
//!
//! The decision is pure and tested here; the state lives in the thread's pecores key word
//! (`cpus::Hints`): no allocation, no lock.

use crate::cpus::{self, Hints};
use core::sync::atomic::{AtomicU32, Ordering};

/// `Hints::mm`: no task.
pub const MM_NONE: u8 = 0;
/// `Hints::mm`: time-constraint policy.
pub const MM_TC: u8 = 15;

/// The boost a time-constraint task gets over the per-process cap ([`tc_cap`]): USER_INTERACTIVE.
pub const TC_OVER_CAP_BOOST: u8 = 14;

/// Threads of this process holding the time-constraint policy (mmcss2 review hardening: an app
/// that marks every worker "Pro Audio" must not starve the host's own real-time threads).
static TC_THREADS: AtomicU32 = AtomicU32::new(0);

/// The per-process time-constraint cap: half the logical CPUs of the fastest performance level,
/// at least 1 (M1: 4 P-cores -> 2), read from the topology at run time (no chip is assumed).
pub fn tc_cap() -> u32 {
    let t = cpus::topology();
    let fast = if t.nlevels > 0 {
        t.levels[0].logical
    } else {
        t.n as u32
    };
    (fast / 2).max(1)
}

/// Take one of `cap` slots in `count`; false when all are taken.
fn acquire_in(count: &AtomicU32, cap: u32) -> bool {
    // A CAS loop, not fetch_update/try_update: the workspace MSRV (1.89) predates try_update and the
    // current toolchain deprecates fetch_update (the source drop builds with -D warnings).
    let mut c = count.load(Ordering::Relaxed);
    while c < cap {
        match count.compare_exchange_weak(c, c + 1, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(now) => c = now,
        }
    }
    false
}

/// Give one slot back (never below 0).
fn release_in(count: &AtomicU32) {
    let mut c = count.load(Ordering::Relaxed);
    while c > 0 {
        match count.compare_exchange_weak(c, c - 1, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return,
            Err(now) => c = now,
        }
    }
}

/// A thread enters the time-constraint policy: false when the process is at [`tc_cap`].
pub fn tc_acquire() -> bool {
    acquire_in(&TC_THREADS, tc_cap())
}

/// A thread leaves the time-constraint policy (revert, a lower task, or its exit).
pub fn tc_release() {
    release_in(&TC_THREADS)
}

/// Name length kept per task name (WCHARs, NUL included).
pub const NAME_LEN: usize = 32;

/// The request avrt sends (`include/wine/vmm_mmcss.h`, the same layout on every PE side: no pointers,
/// so wow64 passes it through).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MmcssReq {
    /// [`OP_QUERY`], [`OP_SET`], [`OP_REVERT`], [`OP_PRIORITY`].
    pub op: u32,
    /// `AVRT_PRIORITY` for [`OP_PRIORITY`] (-2..=2).
    pub avrt_priority: i32,
    /// Per name: 0 = not in the registry (built-in table), 1 High, 2 Medium, 3 Low.
    pub cat: [u32; 2],
    /// Per name: the registry `Priority` (1..=8, clamped).
    pub prio: [u32; 2],
    /// Up to two task names (the second for `AvSetMmMaxThreadCharacteristics`; empty = none).
    pub name: [[u16; NAME_LEN]; 2],
}

pub const OP_QUERY: u32 = 0;
pub const OP_SET: u32 = 1;
pub const OP_REVERT: u32 = 2;
pub const OP_PRIORITY: u32 = 3;

const STATUS_SUCCESS: u32 = 0;
const STATUS_NOT_IMPLEMENTED: u32 = 0xC000_0002;
const STATUS_INVALID_PARAMETER: u32 = 0xC000_000D;
const STATUS_OBJECT_NAME_NOT_FOUND: u32 = 0xC000_0034;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cat {
    High,
    Medium,
    Low,
}

/// What a task asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    /// Mach time-constraint; `short` = the 3 ms period (Pro Audio), else 10 ms.
    Tc { short: bool },
    /// A boost to this virtual Windows priority (10..=14, before `AvSetMmThreadPriority`).
    Boost(u8),
}

impl Policy {
    fn rank(self) -> u8 {
        match self {
            Policy::Tc { short: true } => 100,
            Policy::Tc { short: false } => 90,
            Policy::Boost(b) => b,
        }
    }
}

/// Windows 10/11's default task table (Scheduling Category, Priority).
const TABLE: [(&str, Cat, u8); 7] = [
    ("Audio", Cat::Medium, 6),
    ("Capture", Cat::Medium, 5),
    ("Distribution", Cat::Medium, 4),
    ("Games", Cat::Medium, 2),
    ("Playback", Cat::Medium, 3),
    ("Pro Audio", Cat::High, 1),
    ("Window Manager", Cat::Medium, 5),
];

/// The name up to its NUL, or `None` when it has none within [`NAME_LEN`] or is empty.
fn name_of(n: &[u16; NAME_LEN]) -> Option<&[u16]> {
    let len = n.iter().position(|&c| c == 0)?;
    (len > 0).then(|| &n[..len])
}

/// ASCII case-insensitive comparison of a UTF-16 name with a table name (Windows registry key
/// names compare case-insensitively; every built-in name is ASCII).
fn eq_name(w: &[u16], s: &str) -> bool {
    w.len() == s.len()
        && w.iter()
            .zip(s.bytes())
            .all(|(&c, b)| c < 0x80 && (c as u8).eq_ignore_ascii_case(&b))
}

fn table(w: &[u16]) -> Option<(Cat, u8)> {
    TABLE.iter().find(|t| eq_name(w, t.0)).map(|t| (t.1, t.2))
}

/// The policy of a task: the registry's category and priority when `reg_cat` is 1..=3, else the
/// built-in table; `None` for an unknown task (ERROR_INVALID_TASK_NAME).
pub fn policy_of(name: &[u16], reg_cat: u32, reg_prio: u32) -> Option<Policy> {
    let (cat, prio) = match reg_cat {
        1 => (Cat::High, reg_prio.clamp(1, 8) as u8),
        2 => (Cat::Medium, reg_prio.clamp(1, 8) as u8),
        3 => (Cat::Low, reg_prio.clamp(1, 8) as u8),
        _ => table(name)?,
    };
    // audio deadlines: the two audio tasks get the time constraint whatever their category says
    if eq_name(name, "Pro Audio") {
        return Some(Policy::Tc { short: true });
    }
    if eq_name(name, "Audio") {
        return Some(Policy::Tc { short: false });
    }
    Some(match cat {
        Cat::High => Policy::Tc { short: false },
        Cat::Medium => Policy::Boost(14 - (prio - 1) / 2),
        Cat::Low => Policy::Boost(10),
    })
}

/// The virtual priority of a boost base after `AvSetMmThreadPriority` (-2..=2): Medium bases
/// (11..=14) stay in 9..=14, the Low base (10) in 6..=10.
pub fn boosted(base: u8, adj: i8) -> u8 {
    let (lo, hi) = if base >= 11 { (9, 14) } else { (6, 10) };
    (base as i8 + adj).clamp(lo, hi) as u8
}

/// The priority the thread's class follows: its own, or the boost when higher (a priority of 15
/// and up stays the server's).
pub fn effective_prio(h: &Hints) -> u8 {
    if h.mm == MM_NONE || h.mm == MM_TC || h.prio >= 15 || h.prio == 0 {
        return h.prio;
    }
    h.prio.max(boosted(h.mm, h.adj))
}

/// The higher-ranked of the request's tasks; `Err` when a named task is unknown.
pub fn resolve(req: &MmcssReq) -> Result<Policy, u32> {
    let mut best: Option<Policy> = None;
    for i in 0..2 {
        let Some(n) = name_of(&req.name[i]) else {
            if i == 0 {
                return Err(STATUS_OBJECT_NAME_NOT_FOUND);
            }
            continue;
        };
        let p = policy_of(n, req.cat[i], req.prio[i]).ok_or(STATUS_OBJECT_NAME_NOT_FOUND)?;
        if best.is_none_or(|b| p.rank() > b.rank()) {
            best = Some(p);
        }
    }
    best.ok_or(STATUS_OBJECT_NAME_NOT_FOUND)
}

/// ntdll, `NtSetInformationThread(current thread, ThreadVmmMmcss)`, with the thread's effective
/// priority (`ThreadBasicInformation`) and the priority epoch read before it. Returns an NTSTATUS:
/// STATUS_NOT_IMPLEMENTED when off (avrt keeps Wine's stub), STATUS_OBJECT_NAME_NOT_FOUND for an
/// unknown task, STATUS_INVALID_PARAMETER for a bad op or AVRT priority.
///
/// # Safety
/// `req` points to a readable [`MmcssReq`] (ntdll checked the length).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_pe_mmcss(req: *const MmcssReq, priority: i32, epoch: u32) -> u32 {
    if cpus::vmm_pe_prio_on() == 0 {
        return STATUS_NOT_IMPLEMENTED;
    }
    if req.is_null() {
        return STATUS_INVALID_PARAMETER;
    }
    // SAFETY: the caller's buffer of the right length; copied out at once (app memory may change).
    let req = unsafe { core::ptr::read_unaligned(req) };
    let prio = if (1..=31).contains(&priority) {
        priority as u8
    } else {
        0
    };
    match req.op {
        OP_QUERY => STATUS_SUCCESS,
        OP_SET => match resolve(&req) {
            Ok(p) => {
                cpus::host_update(|h| {
                    note_prio(h, prio, epoch);
                    h.adj = 0;
                    match p {
                        Policy::Tc { short } if h.mm == MM_TC || tc_acquire() => {
                            h.mm = MM_TC;
                            h.tc_short = short;
                        }
                        // over the cap: the highest boost instead (the thread stays in QoS)
                        Policy::Tc { .. } => h.mm = TC_OVER_CAP_BOOST,
                        Policy::Boost(b) => {
                            // a boost after a time constraint: the TC is replaced (as Windows
                            // replaces the task); the thread is out of QoS, so it goes legacy
                            if h.mm == MM_TC {
                                h.revert_tc = true;
                                tc_release();
                            }
                            h.mm = b;
                        }
                    }
                });
                STATUS_SUCCESS
            }
            Err(s) => s,
        },
        OP_REVERT => {
            cpus::host_update(|h| {
                note_prio(h, prio, epoch);
                if h.mm == MM_TC {
                    h.revert_tc = true;
                    tc_release();
                }
                h.mm = MM_NONE;
                h.adj = 0;
            });
            STATUS_SUCCESS
        }
        OP_PRIORITY => {
            let v = req.avrt_priority;
            if !(-2..=2).contains(&v) {
                return STATUS_INVALID_PARAMETER;
            }
            cpus::host_update(|h| {
                note_prio(h, prio, epoch);
                h.adj = v as i8;
            });
            STATUS_SUCCESS
        }
        _ => STATUS_INVALID_PARAMETER,
    }
}

fn note_prio(h: &mut Hints, prio: u8, epoch: u32) {
    if prio != 0 {
        h.prio = prio;
        h.epoch = epoch & cpus::EPOCH_MASK;
    }
}

/// Time-constraint parameters in nanoseconds: (period, computation, constraint).
pub fn tc_ns(short: bool) -> (u64, u64, u64) {
    let period: u64 = if short { 3_000_000 } else { 10_000_000 };
    (period, period / 2, period)
}

/// Wine's precedence for a priority (server/thread.c `get_mach_importance`), for a thread that left
/// QoS through a time constraint.
pub fn wine_importance(p: u8) -> i32 {
    -31 + (p as i32 - 1) * 63 / 14
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &str) -> [u16; NAME_LEN] {
        let mut a = [0u16; NAME_LEN];
        for (i, c) in s.encode_utf16().take(NAME_LEN).enumerate() {
            a[i] = c;
        }
        a
    }

    fn req(n1: &str, n2: &str) -> MmcssReq {
        MmcssReq {
            op: OP_SET,
            avrt_priority: 0,
            cat: [0; 2],
            prio: [0; 2],
            name: [w(n1), w(n2)],
        }
    }

    #[test]
    fn built_in_table() {
        let p = |s: &str| policy_of(name_of(&w(s)).unwrap(), 0, 0);
        assert_eq!(p("Pro Audio"), Some(Policy::Tc { short: true }));
        assert_eq!(p("pro audio"), Some(Policy::Tc { short: true }));
        assert_eq!(p("AUDIO"), Some(Policy::Tc { short: false }));
        assert_eq!(p("Games"), Some(Policy::Boost(14)));
        assert_eq!(p("Playback"), Some(Policy::Boost(13)));
        assert_eq!(p("Distribution"), Some(Policy::Boost(13)));
        assert_eq!(p("Capture"), Some(Policy::Boost(12)));
        assert_eq!(p("Window Manager"), Some(Policy::Boost(12)));
        assert_eq!(p("Gamesx"), None);
        assert_eq!(p("Game"), None);
        // a non-ASCII character never folds onto an ASCII one
        let mut g = w("Games");
        g[0] = 0x0147;
        assert_eq!(policy_of(name_of(&g).unwrap(), 0, 0), None);
    }

    #[test]
    fn registry_overrides_and_custom_tasks() {
        let n = w("Low Latency");
        let n = name_of(&n).unwrap();
        assert_eq!(policy_of(n, 0, 0), None);
        assert_eq!(policy_of(n, 1, 1), Some(Policy::Tc { short: false }));
        assert_eq!(policy_of(n, 2, 1), Some(Policy::Boost(14)));
        assert_eq!(policy_of(n, 2, 8), Some(Policy::Boost(11)));
        assert_eq!(policy_of(n, 2, 99), Some(Policy::Boost(11))); // clamped
        assert_eq!(policy_of(n, 2, 0), Some(Policy::Boost(14)));
        assert_eq!(policy_of(n, 3, 1), Some(Policy::Boost(10)));
        // an edited Games entry is honoured; Audio stays a time constraint
        let g = w("Games");
        assert_eq!(
            policy_of(name_of(&g).unwrap(), 2, 6),
            Some(Policy::Boost(12))
        );
        let a = w("Audio");
        assert_eq!(
            policy_of(name_of(&a).unwrap(), 3, 8),
            Some(Policy::Tc { short: false })
        );
    }

    #[test]
    fn names_are_bounded() {
        // no NUL within NAME_LEN: unknown, never read past the array
        let full = [b'A' as u16; NAME_LEN];
        assert!(name_of(&full).is_none());
        assert!(name_of(&[0u16; NAME_LEN]).is_none());
        assert_eq!(resolve(&req("", "")), Err(STATUS_OBJECT_NAME_NOT_FOUND));
    }

    #[test]
    fn max_picks_the_higher_task() {
        assert_eq!(
            resolve(&req("Games", "Pro Audio")),
            Ok(Policy::Tc { short: true })
        );
        assert_eq!(
            resolve(&req("Audio", "Pro Audio")),
            Ok(Policy::Tc { short: true })
        );
        assert_eq!(resolve(&req("Capture", "Games")), Ok(Policy::Boost(14)));
        assert_eq!(resolve(&req("Games", "")), Ok(Policy::Boost(14)));
        assert_eq!(
            resolve(&req("Games", "Nope")),
            Err(STATUS_OBJECT_NAME_NOT_FOUND)
        );
    }

    #[test]
    fn boost_and_avrt_priority() {
        assert_eq!(boosted(14, 0), 14);
        assert_eq!(boosted(14, 2), 14);
        assert_eq!(boosted(14, -2), 12);
        assert_eq!(boosted(11, -2), 9);
        assert_eq!(boosted(10, 2), 10);
        assert_eq!(boosted(10, -2), 8);
        let mut h = Hints {
            prio: 8,
            mm: 14,
            ..Hints::default()
        };
        assert_eq!(effective_prio(&h), 14);
        h.prio = 15; // TIME_CRITICAL: the server's
        assert_eq!(effective_prio(&h), 15);
        h.prio = 13;
        h.mm = 10; // Low below the thread's own priority: its own
        assert_eq!(effective_prio(&h), 13);
        h.mm = MM_TC;
        assert_eq!(effective_prio(&h), 13);
    }

    #[test]
    fn time_constraint_cap() {
        let c = AtomicU32::new(0);
        assert!(acquire_in(&c, 2));
        assert!(acquire_in(&c, 2));
        assert!(!acquire_in(&c, 2), "at the cap");
        release_in(&c);
        assert!(acquire_in(&c, 2));
        release_in(&c);
        release_in(&c);
        release_in(&c); // an extra release stays at 0
        assert_eq!(c.load(Ordering::Relaxed), 0);
        assert!(tc_cap() >= 1);
        // concurrent: never more than the cap at once
        let c = std::sync::Arc::new(AtomicU32::new(0));
        let held = std::sync::Arc::new(AtomicU32::new(0));
        let hs: Vec<_> = (0..8)
            .map(|_| {
                let (c, held) = (c.clone(), held.clone());
                std::thread::spawn(move || {
                    for _ in 0..20_000 {
                        if acquire_in(&c, 3) {
                            assert!(held.fetch_add(1, Ordering::AcqRel) < 3);
                            held.fetch_sub(1, Ordering::AcqRel);
                            release_in(&c);
                        }
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(c.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn time_constraint_and_importance() {
        assert_eq!(tc_ns(true), (3_000_000, 1_500_000, 3_000_000));
        assert_eq!(tc_ns(false), (10_000_000, 5_000_000, 10_000_000));
        assert_eq!(wine_importance(1), -31);
        assert_eq!(wine_importance(8), 0);
        assert_eq!(wine_importance(15), 32);
    }
}
