// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-cputopo/LICENSE)
//! CPUID's view of the hybrid topology (Intel SDM vol. 2A, CPUID; written from the SDM).
//!
//! Intel hybrid parts (Alder Lake and later) say "hybrid" in CPUID.07H.0:EDX[15] and answer
//! leaf 0x1A on each logical processor with the core type of the core that executes it
//! (EAX[31:24]: 0x20 Atom, the efficient cores; 0x40 Core, the performance cores). Leaf 4 then
//! describes the caches of the executing core, so a P core and an E core give different L2
//! sizes and sharing counts. Software that reads CPUID instead of
//! `GetLogicalProcessorInformationEx` (some engines' own job systems, middleware) sees the
//! same split Windows reports through `EfficiencyClass`.
//!
//! Everything here comes from one [`VmmCpu`] table, the one ntdll reports (vmmate-nt's
//! `vmm_cpu_topology`), so CPUID cannot disagree with GLPI or the CPU sets: a CPU whose
//! `EfficiencyClass` is the highest is a Core, every other one an Atom (Windows: higher class =
//! faster); leaf 4's L1 and L2 sizes are its level's; the L2 is shared by the CPUs of its cluster.
//! Lines are the host's (128 bytes on Apple silicon, `hw.cachelinesize`), as GLPI's `LineSize`.
//! FEX-Emu does the same (big/little from per-CPU MIDRs, leaf 0x1A per executing CPU).

use crate::{MAX_CPUS, VmmCpu};

/// CPUID.07H.0:EDX bit 15: the processor is a hybrid part.
pub const LEAF7_EDX_HYBRID: u32 = 1 << 15;
/// Leaf 0x1A core types (EAX[31:24]).
pub const CORE_TYPE_ATOM: u32 = 0x20;
pub const CORE_TYPE_CORE: u32 = 0x40;
/// The max basic leaf a profile reports once leaf 0x1A exists.
pub const MAX_BASIC_HYBRID: u32 = 0x1a;
/// Nominal associativities (Apple does not publish them; the sizes and the line are the host's).
pub const L1_WAYS: u32 = 8;
pub const L2_WAYS: u32 = 16;

/// The topology CPUID reports, built from ntdll's table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hybrid {
    n: usize,
    cpus: [VmmCpu; MAX_CPUS],
    line: u32,
    top_class: u8,
    /// CPUs per L2 cluster, by dense cluster index.
    cluster_size: [u8; MAX_CPUS],
}

impl Hybrid {
    /// `None` unless the table is hybrid: 2..=[`MAX_CPUS`] CPUs with more than one
    /// `EfficiencyClass` (ntdll reports nothing when its switch is off or the host is not hybrid,
    /// and CPUID then stays as it was). A `line` outside 16..=4096 or not a power of two reads
    /// as 64.
    pub fn new(cpus: &[VmmCpu], line: u32) -> Option<Hybrid> {
        let n = cpus.len();
        if !(2..=MAX_CPUS).contains(&n) {
            return None;
        }
        let top_class = cpus.iter().map(|c| c.efficiency_class).max()?;
        let low_class = cpus.iter().map(|c| c.efficiency_class).min()?;
        if top_class == low_class {
            return None;
        }
        let mut t = Hybrid {
            n,
            cpus: [VmmCpu::default(); MAX_CPUS],
            line: if (16..=4096).contains(&line) && line.is_power_of_two() {
                line
            } else {
                64
            },
            top_class,
            cluster_size: [0; MAX_CPUS],
        };
        t.cpus[..n].copy_from_slice(cpus);
        for c in cpus {
            let k = c.cluster as usize;
            if k >= MAX_CPUS {
                return None;
            }
            t.cluster_size[k] += 1;
        }
        Some(t)
    }

    /// Logical processors described.
    pub fn len(&self) -> usize {
        self.n
    }

    /// Never true for a built table (kept for clippy's len_without_is_empty).
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    fn cpu(&self, cpu: u32) -> &VmmCpu {
        &self.cpus[cpu as usize % self.n]
    }

    /// Leaf 0x1A's core type for host CPU `cpu`.
    pub fn core_type(&self, cpu: u32) -> u32 {
        if self.cpu(cpu).efficiency_class == self.top_class {
            CORE_TYPE_CORE
        } else {
            CORE_TYPE_ATOM
        }
    }

    /// Leaf 0x1A on host CPU `cpu`: EAX = core type << 24 (native model ID 0), EBX..EDX 0.
    pub fn leaf_1a(&self, cpu: u32) -> [u32; 4] {
        [self.core_type(cpu) << 24, 0, 0, 0]
    }

    /// CPUs sharing `cpu`'s L2 (its cluster).
    pub fn l2_sharing(&self, cpu: u32) -> u32 {
        (self.cluster_size[self.cpu(cpu).cluster as usize] as u32).max(1)
    }

    /// Leaf 4 (deterministic cache parameters) subleaf `sub` on host CPU `cpu`: 0 L1d, 1 L1i,
    /// 2 the unified L2, then the null descriptor. `cores_field` is EAX[31:26] (addressable core
    /// IDs - 1 in the package, the same in every subleaf).
    pub fn leaf_4(&self, cpu: u32, sub: u32, cores_field: u32) -> [u32; 4] {
        let c = self.cpu(cpu);
        let (kind, level, size, ways, shared) = match sub {
            0 => (1, 1, c.l1d, L1_WAYS, 1),
            1 => (2, 1, c.l1i, L1_WAYS, 1),
            2 => (3, 2, c.l2, L2_WAYS, self.l2_sharing(cpu)),
            _ => return [0; 4],
        };
        if size == 0 {
            return [0; 4];
        }
        let sets = (size / (ways * self.line)).max(1);
        let eax =
            (cores_field & 0x3f) << 26 | ((shared - 1) & 0xfff) << 14 | 1 << 8 | level << 5 | kind;
        let ebx = (ways - 1) << 22 | (self.line - 1);
        [eax, ebx, sets - 1, 1]
    }

    /// Leaf 0x80000006 ECX on host CPU `cpu`: the L2 size in KiB (bits 31:16, saturated), the
    /// 16-way associativity encoding (0x8, bits 15:12) and the line size (bits 7:0, at most 255).
    pub fn ext_l2_ecx(&self, cpu: u32) -> u32 {
        let kib = (self.cpu(cpu).l2 / 1024).min(0xffff);
        kib << 16 | 0x8 << 12 | self.line.min(0xff)
    }
}
