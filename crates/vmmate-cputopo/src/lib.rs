// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-cputopo/LICENSE)
//! The host's P/E core topology as Windows reports it, and the thread-priority mapping tables
//! (docs/designs/pecores.md "MC1: one topology for GLPI, CPU sets and
//! CPUID"). Pure, `no_std`, no dependencies, so it builds and is tested on every host.
//!
//! Two users, one source of truth:
//! - vmmate-nt (LGPL, in ntdll.so): `SystemLogicalProcessorInformation(Ex)`,
//!   `SystemCpuSetInformation` and the thread hints (`cpus.rs` reads the host and calls
//!   [`build`]).
//! - vmmate-x86 (GPL-3.0-or-later, the x86 emulator): CPUID's hybrid bit, leaf 0x1A and the cache
//!   leaves ([`x86`]), computed from the very [`VmmCpu`] table ntdll reports (its
//!   `vmm_cpu_topology` export), so CPUID and GLPI cannot disagree.
//!
//! [`arm`] maps Apple's `hw.optional.arm.FEAT_*` sysctls to the Windows ARM64 processor features
//! (`IsProcessorFeaturePresent`) for vmmate-nt.
//!
//! LGPL-2.1-or-later like vmmate-dsmix: our own code, written from the Windows and Intel SDM
//! documentation and Apple's `hw.perflevel` sysctls; no Wine code.
#![no_std]

pub mod arm;
pub mod x86;

/// Logical processors handled (one Windows processor group).
pub const MAX_CPUS: usize = 64;
/// Performance levels kept.
pub const MAX_LEVELS: usize = 4;

/// One host performance level (`hw.perflevel<N>`).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Level {
    pub logical: u32,
    pub l1i: u32,
    pub l1d: u32,
    pub l2: u32,
    pub cpus_per_l2: u32,
}

/// What ntdll needs per logical processor (`struct vmm_cpu` in vmmate_nt.h).
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct VmmCpu {
    /// Windows `EfficiencyClass`: `nlevels - 1 - level` (0 = slowest).
    pub efficiency_class: u8,
    /// The host performance level (0 = fastest).
    pub level: u8,
    /// L2 cluster index (dense, 0..clusters).
    pub cluster: u8,
    pub reserved: u8,
    pub l1i: u32,
    pub l1d: u32,
    pub l2: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Topology {
    pub n: usize,
    pub nlevels: usize,
    pub levels: [Level; MAX_LEVELS],
    pub cpus: [VmmCpu; MAX_CPUS],
    /// Logical processors per level, as bit masks.
    pub level_mask: [u64; MAX_LEVELS],
    /// Where the CPU-to-level map came from: 1 IODeviceTree, 2 the numbering fallback.
    pub source: u8,
    /// The Windows logical processor of each host CPU (`pthread_cpu_number_np`). Windows numbers
    /// the fastest level first, because apps that pin to CPU0 or fill masks from bit 0 expect a full
    /// core there; Apple numbers its E cluster first (mask 1 ran 6.8x slower).
    /// Identity when nothing is hybrid.
    pub win_of_host: [u8; MAX_CPUS],
}

const fn identity() -> [u8; MAX_CPUS] {
    let mut a = [0u8; MAX_CPUS];
    let mut i = 0;
    while i < MAX_CPUS {
        a[i] = i as u8;
        i += 1;
    }
    a
}

impl Topology {
    pub const fn empty() -> Topology {
        Topology {
            n: 0,
            nlevels: 0,
            levels: [Level {
                logical: 0,
                l1i: 0,
                l1d: 0,
                l2: 0,
                cpus_per_l2: 0,
            }; MAX_LEVELS],
            cpus: [VmmCpu {
                efficiency_class: 0,
                level: 0,
                cluster: 0,
                reserved: 0,
                l1i: 0,
                l1d: 0,
                l2: 0,
            }; MAX_CPUS],
            level_mask: [0; MAX_LEVELS],
            source: 0,
            win_of_host: identity(),
        }
    }

    /// The Windows logical processor that host CPU `host` is reported as (fastest level first).
    pub fn win_index(&self, host: usize) -> u32 {
        if host < self.n {
            self.win_of_host[host] as u32
        } else {
            host as u32
        }
    }

    /// Whether there is anything hybrid to report (two levels or more).
    pub fn hybrid(&self) -> bool {
        self.nlevels >= 2 && self.n > 0
    }

    pub fn all_mask(&self) -> u64 {
        if self.n >= 64 {
            u64::MAX
        } else {
            (1u64 << self.n) - 1
        }
    }
}

/// One `cpus` child of the IODeviceTree: (logical CPU id, cluster type letter, logical cluster id).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct DtCpu {
    pub id: u32,
    pub kind: u8,
    pub cluster: u32,
}

/// Build the topology for `n` logical CPUs from the perflevels and, when the device tree was read,
/// its CPU nodes. Pure. `levels` is fastest first. Returns a topology with `nlevels <= 1` (nothing
/// hybrid) when the facts disagree. `cpus` and `level_mask` are in Windows numbering: the fastest
/// level's CPUs first, each level in host order ([`Topology::win_of_host`]).
pub fn build(n: usize, levels: &[Level], dt: &[DtCpu]) -> Topology {
    let mut t = Topology::empty();
    let n = n.min(MAX_CPUS);
    t.n = n;
    let nlevels = levels.len().min(MAX_LEVELS);
    t.levels[..nlevels].copy_from_slice(&levels[..nlevels]);
    t.nlevels = nlevels;
    let total: u64 = levels[..nlevels].iter().map(|l| l.logical as u64).sum();
    if nlevels < 2 || total != n as u64 {
        // one level, a VM, or a CPU count the levels do not add up to: all class 0, one level
        t.nlevels = nlevels.min(1);
        let first = levels.first().copied().unwrap_or_default();
        for c in t.cpus[..n].iter_mut() {
            *c = cpu_of(&first, 0, 0, 1);
        }
        t.level_mask[0] = t.all_mask();
        return t;
    }
    let mut level_of = [u8::MAX; MAX_CPUS];
    let mut cluster_of = [u32::MAX; MAX_CPUS];
    if let Some(map) = levels_from_dt(n, &levels[..nlevels], dt) {
        level_of = map;
        for d in dt {
            if (d.id as usize) < n {
                cluster_of[d.id as usize] = d.cluster;
            }
        }
        t.source = 1;
    } else {
        // the slowest level takes the lowest numbers (the boot cluster is an E cluster)
        let mut next = 0usize;
        for lv in (0..nlevels).rev() {
            for _ in 0..levels[lv].logical {
                level_of[next] = lv as u8;
                next += 1;
            }
        }
        t.source = 2;
    }
    // Windows numbering: fastest level first, host order within a level
    let mut host_of_win = [0usize; MAX_CPUS];
    let mut w = 0usize;
    for lv in 0..nlevels {
        for (h, &l) in level_of[..n].iter().enumerate() {
            if l as usize == lv {
                host_of_win[w] = h;
                t.win_of_host[h] = w as u8;
                w += 1;
            }
        }
    }
    // clusters: device-tree ids when complete, else runs of cpus_per_l2 within each level
    let dt_clusters = cluster_of[..n].iter().all(|&c| c != u32::MAX);
    let mut seen = [u32::MAX; MAX_CPUS];
    let mut nclusters = 0u8;
    let mut in_level = [0u32; MAX_LEVELS];
    for (i, &h) in host_of_win[..n].iter().enumerate() {
        let lv = level_of[h] as usize;
        let key = if dt_clusters {
            cluster_of[h]
        } else {
            let per = levels[lv].cpus_per_l2.max(1);
            let k = (lv as u32) << 16 | (in_level[lv] / per);
            in_level[lv] += 1;
            k
        };
        let idx = match seen[..nclusters as usize].iter().position(|&s| s == key) {
            Some(p) => p as u8,
            None => {
                seen[nclusters as usize] = key;
                nclusters += 1;
                nclusters - 1
            }
        };
        t.cpus[i] = cpu_of(&levels[lv], lv, idx, nlevels);
        t.level_mask[lv] |= 1u64 << i;
    }
    t
}

fn cpu_of(l: &Level, level: usize, cluster: u8, nlevels: usize) -> VmmCpu {
    VmmCpu {
        efficiency_class: (nlevels - 1 - level) as u8,
        level: level as u8,
        cluster,
        reserved: 0,
        l1i: l.l1i,
        l1d: l.l1d,
        l2: l.l2,
    }
}

/// The device tree's CPU-to-level map, when it covers every CPU once and its cluster types sort
/// into the levels: each letter's CPU count must match exactly one level's count, or the letters
/// are the known `P` (faster) and `E` (slower) with matching counts.
fn levels_from_dt(n: usize, levels: &[Level], dt: &[DtCpu]) -> Option<[u8; MAX_CPUS]> {
    if dt.len() != n {
        return None;
    }
    let mut seen = 0u64;
    for d in dt {
        let id = d.id as usize;
        if id >= n || seen & (1u64 << id) != 0 {
            return None;
        }
        seen |= 1u64 << id;
    }
    // distinct letters and their counts
    let mut kinds = [(0u8, 0u32); MAX_LEVELS];
    let mut nk = 0;
    for d in dt {
        match kinds[..nk].iter_mut().find(|k| k.0 == d.kind) {
            Some(k) => k.1 += 1,
            None => {
                if nk == MAX_LEVELS {
                    return None;
                }
                kinds[nk] = (d.kind, 1);
                nk += 1;
            }
        }
    }
    if nk != levels.len() {
        return None;
    }
    let mut level_of_kind = [u8::MAX; MAX_LEVELS];
    // known letters first: with two levels, P is level 0 and E level 1
    if nk == 2 {
        for (k, slot) in kinds[..2].iter().zip(level_of_kind.iter_mut()) {
            *slot = match k.0 {
                b'P' => 0,
                b'E' => 1,
                _ => u8::MAX,
            };
        }
        let ok = level_of_kind[..2].iter().all(|&l| l != u8::MAX)
            && level_of_kind[0] != level_of_kind[1]
            && kinds[..2]
                .iter()
                .zip(level_of_kind.iter())
                .all(|(k, &l)| levels[l as usize].logical == k.1);
        if !ok {
            level_of_kind = [u8::MAX; MAX_LEVELS];
        }
    }
    if level_of_kind[0] == u8::MAX {
        // unknown letters (M5 "super"/"performance"): by count, which must be unambiguous
        for (ki, k) in kinds[..nk].iter().enumerate() {
            let mut matches = levels.iter().enumerate().filter(|(_, l)| l.logical == k.1);
            let (lv, _) = matches.next()?;
            if matches.next().is_some() {
                return None;
            }
            level_of_kind[ki] = lv as u8;
        }
        // two letters must not land on one level
        for a in 0..nk {
            for b in a + 1..nk {
                if level_of_kind[a] == level_of_kind[b] {
                    return None;
                }
            }
        }
    }
    let mut out = [u8::MAX; MAX_CPUS];
    for d in dt {
        let ki = kinds[..nk].iter().position(|k| k.0 == d.kind)?;
        out[d.id as usize] = level_of_kind[ki];
    }
    Some(out)
}

// ------------------------------------------------------------------ thread hints

/// Which levels a mask (affinity or selected CPU sets) asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Want {
    /// No preference (all CPUs, a mix, an empty mask, or a non-hybrid host).
    Any = 0,
    /// Only the fastest level.
    Fast = 1,
    /// Only slower levels.
    Slow = 2,
}

pub fn want_of_mask(t: &Topology, mask: u64) -> Want {
    let mask = mask & t.all_mask();
    if !t.hybrid() || mask == 0 || mask == t.all_mask() {
        return Want::Any;
    }
    if mask & !t.level_mask[0] == 0 {
        Want::Fast
    } else if mask & t.level_mask[0] == 0 {
        Want::Slow
    } else {
        Want::Any
    }
}

/// `SYSTEM_CPU_SET_INFORMATION.CpuSet.Id` of logical processor 0 (Wine's numbering).
pub const CPU_SET_ID_BASE: u32 = 0x100;

/// The mask of the CPU set ids (`None` when an id is out of range: the call fails).
pub fn mask_of_cpu_sets(t: &Topology, ids: &[u32]) -> Option<u64> {
    let mut m = 0u64;
    for &id in ids {
        let i = id.checked_sub(CPU_SET_ID_BASE)? as usize;
        if i >= t.n {
            return None;
        }
        m |= 1u64 << i;
    }
    Some(m)
}

pub const QOS_USER_INTERACTIVE: u32 = 0x21;
pub const QOS_USER_INITIATED: u32 = 0x19;
pub const QOS_DEFAULT: u32 = 0x15;
pub const QOS_UTILITY: u32 = 0x11;
pub const QOS_BACKGROUND: u32 = 0x09;
pub const QOS_UNSPECIFIED: u32 = 0;

/// The QoS class and relative priority (0..=-15) for an effective Windows priority, or `None` for
/// 15 and up (TIME_CRITICAL's fixed priority and the realtime band keep Wine's Mach policies in the
/// server: measured equal or better wake latency, docs/designs/pecores.md "Priorities as QoS").
/// Base priorities: 1 -> 4, 2..5 -> 11..20, 6..8 -> 23..31, 9..10 -> 36..37, 11..14 -> 43..46
/// (UI 46 in a TASK_DEFAULT_APPLICATION task), within a few levels of Wine's precedence values and
/// in the same order.
pub fn prio_qos(p: u8) -> Option<(u32, i8)> {
    let p = p as i8;
    match p {
        1 => Some((QOS_BACKGROUND, 0)),
        2..=5 => Some((QOS_UTILITY, (p - 5) * 3)),
        6..=8 => Some((QOS_DEFAULT, (p - 8) * 4)),
        9..=10 => Some((QOS_USER_INITIATED, p - 10)),
        11..=14 => Some((QOS_USER_INTERACTIVE, p - 14)),
        _ => None,
    }
}

/// `PROCESS_PRIOCLASS_REALTIME`: the one class whose threads use the 16..=31 band.
pub const PRIOCLASS_REALTIME: u8 = 4;

/// The base priority of a `PROCESS_PRIOCLASS_*` class (1 IDLE, 2 NORMAL, 3 HIGH, 4 REALTIME,
/// 5 BELOW_NORMAL, 6 ABOVE_NORMAL; docs "Scheduling Priorities"), `None` for any other value.
pub fn class_base(class: u8) -> Option<u8> {
    match class {
        1 => Some(4),
        2 => Some(8),
        3 => Some(13),
        4 => Some(24),
        5 => Some(6),
        6 => Some(10),
        _ => None,
    }
}

/// A thread's effective priority after `ThreadBasePriority` = `delta` (`SetThreadPriority`) in a
/// process of base priority `proc_base`, for a thread that is not its process's first (that one
/// gets +1 unless its boost is off). IDLE (-15) gives 1, or 16 in the realtime class;
/// TIME_CRITICAL (15) gives 15, or 31; any other delta must be in -2..=2 (-7..=6 realtime) and
/// adds to the base. `None` whenever the set fails or the result is out of the band (above 15
/// outside the realtime class, outside 1..=31): the caller then asks the server, so where its
/// answer differs from NT's saturation, the server's wins.
pub fn effective_priority(realtime: bool, proc_base: u8, delta: i32) -> Option<u8> {
    if !(1..=31).contains(&proc_base) {
        return None;
    }
    let p = match delta {
        -15 if realtime => 16,
        -15 => 1,
        15 if realtime => 31,
        15 => 15,
        -7..=6 if realtime => proc_base as i32 + delta,
        -2..=2 => proc_base as i32 + delta,
        _ => return None,
    };
    absolute_priority(realtime, p)
}

/// A thread's effective priority after `ThreadPriority` = `p` (not its process's first thread):
/// 1..=15, or 1..=31 in the realtime class; `None` otherwise (the set fails).
pub fn absolute_priority(realtime: bool, p: i32) -> Option<u8> {
    let max = if realtime { 31 } else { 15 };
    (1..=max).contains(&p).then_some(p as u8)
}

/// The priority's class with the hints on top: a fast hint lifts a class below USER_INITIATED to
/// USER_INITIATED -2 (above every normal-band thread, below raised priorities); a slow hint or
/// EcoQoS lowers a class above UTILITY to UTILITY 0. `None` when the priority is outside QoS.
pub fn combine(prio: u8, hint: Option<u32>) -> Option<(u32, i8)> {
    let base = prio_qos(prio)?;
    Some(match hint {
        Some(QOS_USER_INTERACTIVE) if base.0 < QOS_USER_INITIATED => (QOS_USER_INITIATED, -2),
        Some(QOS_UTILITY) if base.0 > QOS_UTILITY => (QOS_UTILITY, 0),
        _ => base,
    })
}

#[cfg(test)]
mod tests;
