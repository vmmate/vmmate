// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-cputopo/LICENSE)
extern crate std;
use super::arm;
use super::x86::*;
use super::*;
use std::vec::Vec;

fn lv(logical: u32, l2: u32, per: u32) -> Level {
    Level {
        logical,
        l1i: 1,
        l1d: 2,
        l2,
        cpus_per_l2: per,
    }
}

fn dt_run(kinds: &[(u8, u32, u32)]) -> Vec<DtCpu> {
    // (letter, count, cluster) runs in numbering order
    let mut v = Vec::new();
    for &(k, count, cl) in kinds {
        for _ in 0..count {
            let id = v.len() as u32;
            v.push(DtCpu {
                id,
                kind: k,
                cluster: cl,
            });
        }
    }
    v
}

#[test]
fn m2_from_device_tree() {
    let levels = [lv(4, 16 << 20, 4), lv(4, 4 << 20, 4)];
    let dt = dt_run(&[(b'E', 4, 0), (b'P', 4, 1)]);
    let t = build(8, &levels, &dt);
    assert_eq!(t.source, 1);
    // Windows numbering: the P cores (host 4-7) are CPUs 0-3
    assert_eq!(t.level_mask[0], 0x0f);
    assert_eq!(t.level_mask[1], 0xf0);
    assert_eq!(t.cpus[0].efficiency_class, 1);
    assert_eq!(t.cpus[0].l2, 16 << 20);
    assert_eq!(t.cpus[7].efficiency_class, 0);
    assert_eq!(t.cpus[7].l2, 4 << 20);
    assert_eq!(t.cpus[0].cluster, 0);
    assert_eq!(t.cpus[4].cluster, 1);
    assert_eq!(t.win_of_host[..8], [4, 5, 6, 7, 0, 1, 2, 3]);
    assert_eq!((t.win_index(4), t.win_index(0), t.win_index(9)), (0, 4, 9));
}

/// An app that pins to CPU0 (affinity mask 1) gets a P core, as on Windows.
#[test]
fn cpu0_is_a_performance_core() {
    let levels = [lv(4, 16 << 20, 4), lv(4, 4 << 20, 4)];
    for dt in [dt_run(&[(b'E', 4, 0), (b'P', 4, 1)]), Vec::new()] {
        let t = build(8, &levels, &dt);
        assert_eq!(want_of_mask(&t, 1), Want::Fast, "source {}", t.source);
        assert_eq!(want_of_mask(&t, 0x80), Want::Slow, "source {}", t.source);
    }
}

#[test]
fn m1_pro_two_p_clusters_fallback_numbering() {
    // 2E + 8P, no device tree: E first, P clusters of 4 by cpusperl2
    let levels = [lv(8, 12 << 20, 4), lv(2, 4 << 20, 2)];
    let t = build(10, &levels, &[]);
    assert_eq!(t.source, 2);
    // host numbering E 0-1, P 2-9; Windows numbering P 0-7, E 8-9
    assert_eq!(t.level_mask[0], 0xff);
    assert_eq!(t.level_mask[1], 0b11_0000_0000);
    let cl: Vec<u8> = t.cpus[..10].iter().map(|c| c.cluster).collect();
    assert_eq!(cl, [0, 0, 0, 0, 1, 1, 1, 1, 2, 2]);
    assert_eq!(t.win_of_host[..10], [8, 9, 0, 1, 2, 3, 4, 5, 6, 7]);
}

#[test]
fn m5_pro_unknown_letters_by_count() {
    // 6 "super" (level 0) + 12 "performance" (level 1), letters not P/E
    let levels = [lv(6, 16 << 20, 6), lv(12, 16 << 20, 6)];
    let dt = dt_run(&[(b'M', 12, 0), (b'S', 6, 2)]);
    let t = build(18, &levels, &dt);
    assert_eq!(t.source, 1);
    assert_eq!(t.level_mask[0], 0x3f);
    assert_eq!(t.cpus[0].efficiency_class, 1);
    assert_eq!(t.cpus[17].efficiency_class, 0);
    assert_eq!(t.win_index(12), 0);
}

#[test]
fn ambiguous_or_broken_device_tree_falls_back() {
    // equal counts with unknown letters: ambiguous -> numbering fallback
    let levels = [lv(4, 1, 4), lv(4, 1, 4)];
    let dt = dt_run(&[(b'X', 4, 0), (b'Y', 4, 1)]);
    assert_eq!(build(8, &levels, &dt).source, 2);
    // duplicate id
    let mut dt = dt_run(&[(b'E', 4, 0), (b'P', 4, 1)]);
    dt[5].id = 4;
    assert_eq!(build(8, &levels, &dt).source, 2);
    // counts disagree with the letters
    let dt = dt_run(&[(b'E', 2, 0), (b'P', 6, 1)]);
    assert_eq!(build(8, &levels, &dt).source, 2);
}

#[test]
fn not_hybrid() {
    let t = build(8, &[], &[]);
    assert!(!t.hybrid());
    assert!((0..8).all(|h| t.win_index(h) == h as u32), "identity");
    assert!(t.cpus[..8].iter().all(|c| c.efficiency_class == 0));
    // levels that do not add up to the CPU count (WINENCPU-like or a VM)
    let t = build(6, &[lv(4, 1, 4), lv(4, 1, 4)], &[]);
    assert!(!t.hybrid());
    assert_eq!(want_of_mask(&t, 0x30), Want::Any);
    // nothing hybrid: CPUID stays as it was
    assert_eq!(Hybrid::new(&t.cpus[..6], 128), None);
    assert_eq!(Hybrid::new(&[], 128), None);
}

#[test]
fn priorities_map_in_order() {
    // every Windows priority below 15 has a class; the resulting base priority (class base +
    // relative) never goes down as the Windows priority goes up
    let base = |c: u32| match c {
        QOS_USER_INTERACTIVE => 47,
        QOS_USER_INITIATED => 37,
        QOS_DEFAULT => 31,
        QOS_UTILITY => 20,
        QOS_BACKGROUND => 4,
        _ => unreachable!(),
    };
    let mut last = 0;
    for p in 1..15u8 {
        let (c, r) = prio_qos(p).unwrap();
        assert!((-15..=0).contains(&r), "p {p} rel {r}");
        let b = base(c) + r as i32;
        assert!(b >= last, "p {p}: {b} < {last}");
        last = b;
    }
    assert_eq!(prio_qos(8), Some((QOS_DEFAULT, 0))); // a normal thread stays where pthreads start
    assert_eq!(prio_qos(9), Some((QOS_USER_INITIATED, -1))); // a NORMAL-class main thread
    for p in [0u8, 15, 16, 24, 31, 32] {
        assert_eq!(prio_qos(p), None, "p {p}");
    }
}

/// The Windows priority table (process class base + thread offset, docs "Scheduling
/// Priorities") through [`prio_qos`]: what a game's threads become. TIME_CRITICAL and the
/// REALTIME class stay with the server's Mach policies (fixed priority / time constraint).
#[test]
fn windows_priority_table_to_qos() {
    // (class base, thread offsets -2..=2) -> effective priority, as Windows computes it
    let eff = |base: i8, off: i8| (base + off).clamp(1, 15) as u8;
    // a game in the NORMAL class: LOWEST..HIGHEST = 6..10
    assert_eq!(prio_qos(eff(8, -2)), Some((QOS_DEFAULT, -8)));
    assert_eq!(prio_qos(eff(8, 0)), Some((QOS_DEFAULT, 0)));
    assert_eq!(prio_qos(eff(8, 2)), Some((QOS_USER_INITIATED, 0)));
    // HIGH class (13): ABOVE_NORMAL/HIGHEST are USER_INTERACTIVE, TIME_CRITICAL (15) is the server's
    assert_eq!(prio_qos(eff(13, 1)), Some((QOS_USER_INTERACTIVE, 0)));
    assert_eq!(prio_qos(eff(13, 0)), Some((QOS_USER_INTERACTIVE, -1)));
    assert_eq!(prio_qos(15), None);
    // IDLE class (4): workers drop to UTILITY; THREAD_PRIORITY_IDLE (1) to BACKGROUND
    assert_eq!(prio_qos(eff(4, 0)), Some((QOS_UTILITY, -3)));
    assert_eq!(prio_qos(1), Some((QOS_BACKGROUND, 0)));
    // BELOW_NORMAL (6) still above UTILITY
    assert_eq!(prio_qos(6).map(|q| q.0), Some(QOS_DEFAULT));
    // hints on top: a P-core affinity lifts a NORMAL worker above every normal-band thread, an
    // E-core one lowers a HIGHEST thread to UTILITY (Windows: the CPU set wins over priority)
    assert_eq!(
        combine(8, Some(QOS_USER_INTERACTIVE)),
        Some((QOS_USER_INITIATED, -2))
    );
    assert_eq!(combine(10, Some(QOS_UTILITY)), Some((QOS_UTILITY, 0)));
}

/// What the wineserver computes for a thread that is not the first (server/thread.c
/// set_thread_base_priority and set_thread_priority, observed results transcribed as a table):
/// every class's base with IDLE, -2..=2 and TIME_CRITICAL, and the realtime band's -7..=6.
#[test]
fn effective_priority_matches_wine_server_table() {
    #[rustfmt::skip]
    let normal: [(u8, [u8; 7]); 5] = [
        // class: IDLE, -2, -1, 0, 1, 2, TIME_CRITICAL
        (1, [1, 2, 3, 4, 5, 6, 15]),
        (5, [1, 4, 5, 6, 7, 8, 15]),
        (2, [1, 6, 7, 8, 9, 10, 15]),
        (6, [1, 8, 9, 10, 11, 12, 15]),
        (3, [1, 11, 12, 13, 14, 15, 15]),
    ];
    let deltas = [-15, -2, -1, 0, 1, 2, 15];
    for (class, row) in normal {
        let base = class_base(class).unwrap();
        for (d, want) in deltas.iter().zip(row) {
            assert_eq!(
                effective_priority(false, base, *d),
                Some(want),
                "class {class} delta {d}"
            );
        }
    }
    let rt = class_base(PRIOCLASS_REALTIME).unwrap();
    assert_eq!(rt, 24);
    assert_eq!(effective_priority(true, rt, -15), Some(16));
    assert_eq!(effective_priority(true, rt, 15), Some(31));
    for d in -7..=6 {
        assert_eq!(
            effective_priority(true, rt, d),
            Some((24 + d) as u8),
            "delta {d}"
        );
    }
    for class in [0u8, 7, 255] {
        assert_eq!(class_base(class), None);
    }
}

/// Every set the server refuses (or that leaves the band) is `None`: the caller asks the server.
#[test]
fn effective_priority_rejects_what_the_server_rejects() {
    for d in [-14, -8, -7, -3, 3, 6, 7, 14, 16, i32::MIN, i32::MAX] {
        assert_eq!(effective_priority(false, 8, d), None, "delta {d}");
    }
    for d in [-14, -8, 7, 14, 16, i32::MIN, i32::MAX] {
        assert_eq!(effective_priority(true, 24, d), None, "realtime delta {d}");
    }
    // the sum leaves the band: 16 outside the realtime class, 0 or 32 anywhere
    assert_eq!(effective_priority(false, 14, 2), None);
    assert_eq!(effective_priority(false, 15, 1), None);
    assert_eq!(effective_priority(false, 1, -1), None);
    assert_eq!(effective_priority(true, 31, 1), None);
    assert_eq!(effective_priority(true, 4, -7), None);
    // a base the server never publishes (ProcessBasePriority takes 1..=31)
    assert_eq!(effective_priority(false, 0, 0), None);
    assert_eq!(effective_priority(true, 32, -15), None);
    // a NORMAL-class process raised to base 20 by ProcessBasePriority: its threads' sets fail
    assert_eq!(effective_priority(false, 20, 0), None);
    assert_eq!(effective_priority(false, 20, 15), Some(15));
    assert_eq!(effective_priority(false, 20, -15), Some(1));
    // a realtime-class process with a low base: the band is 1..=31 there
    assert_eq!(effective_priority(true, 10, -2), Some(8));
}

#[test]
fn absolute_priority_bands() {
    for p in [i32::MIN, -1, 0, 32, 33, i32::MAX] {
        assert_eq!(absolute_priority(false, p), None, "p {p}");
        assert_eq!(absolute_priority(true, p), None, "realtime p {p}");
    }
    for p in 1..=15 {
        assert_eq!(absolute_priority(false, p), Some(p as u8));
        assert_eq!(absolute_priority(true, p), Some(p as u8));
    }
    for p in 16..=31 {
        assert_eq!(absolute_priority(false, p), None, "p {p}");
        assert_eq!(absolute_priority(true, p), Some(p as u8));
    }
}

/// TIME_CRITICAL keeps the server's band: the local answer is 15, which has no QoS class.
#[test]
fn time_critical_keeps_server_band() {
    assert_eq!(prio_qos(effective_priority(false, 8, 15).unwrap()), None);
    assert_eq!(prio_qos(effective_priority(true, 24, 0).unwrap()), None);
    assert_eq!(
        prio_qos(effective_priority(false, 8, 2).unwrap()),
        Some((QOS_USER_INITIATED, 0))
    );
}

/// One Apple chip: hw.perflevel0 (P), hw.perflevel1 (E), and its IODeviceTree runs (E cluster
/// first on every chip so far).
struct Chip {
    name: &'static str,
    p: Level,
    e: Level,
    dt: &'static [(u8, u32, u32)],
}

const KIB: u32 = 1024;
const MIB: u32 = 1024 * 1024;

fn level(logical: u32, l1i: u32, l1d: u32, l2: u32, per: u32) -> Level {
    Level {
        logical,
        l1i,
        l1d,
        l2,
        cpus_per_l2: per,
    }
}

/// M1 to M4 layouts as their sysctls report them (M1: 12 MB P L2; M2-M4: 16 MB; E L2 4 MB;
/// M1 Pro/Max and M3 Max have two P clusters; M4's E cluster has 6 cores).
fn chips() -> Vec<Chip> {
    let p = |n, l2, per| level(n, 192 * KIB, 128 * KIB, l2, per);
    let e = |n, per| level(n, 128 * KIB, 64 * KIB, 4 * MIB, per);
    std::vec![
        Chip {
            name: "M1",
            p: p(4, 12 * MIB, 4),
            e: e(4, 4),
            dt: &[(b'E', 4, 0), (b'P', 4, 1)],
        },
        Chip {
            name: "M1 Pro",
            p: p(8, 12 * MIB, 4),
            e: e(2, 2),
            dt: &[(b'E', 2, 0), (b'P', 4, 1), (b'P', 4, 2)],
        },
        Chip {
            name: "M2",
            p: p(4, 16 * MIB, 4),
            e: e(4, 4),
            dt: &[(b'E', 4, 0), (b'P', 4, 1)],
        },
        Chip {
            name: "M3 Max",
            p: p(12, 16 * MIB, 6),
            e: e(4, 4),
            dt: &[(b'E', 4, 0), (b'P', 6, 1), (b'P', 6, 2)],
        },
        Chip {
            name: "M4",
            p: p(4, 16 * MIB, 4),
            e: e(6, 6),
            dt: &[(b'E', 6, 0), (b'P', 4, 1)],
        },
    ]
}

/// Every fixture chip: Windows sees P cores as EfficiencyClass 1 and E cores as 0, one L2 per
/// cluster with the cluster's CPUs, CPU sets that name only P cores ask for P cores, and CPUID
/// says the same thing on every CPU (core type, L2 size and sharing, line).
#[test]
fn chips_m1_to_m4() {
    for c in chips() {
        let n = (c.p.logical + c.e.logical) as usize;
        let levels = [c.p, c.e];
        let dt = dt_run(c.dt);
        let t = build(n, &levels, &dt);
        let name = c.name;
        assert!(t.hybrid(), "{name}");
        assert_eq!(t.source, 1, "{name}: device tree used");
        // the numbering fallback (no IOKit) gives the same map on every chip so far
        let f = build(n, &levels, &[]);
        assert_eq!(f.source, 2);
        assert_eq!(f.level_mask, t.level_mask, "{name}: fallback numbering");
        let fc: Vec<_> = f.cpus[..n].iter().map(|x| (x.level, x.cluster)).collect();
        let tc: Vec<_> = t.cpus[..n].iter().map(|x| (x.level, x.cluster)).collect();
        assert_eq!(fc, tc, "{name}: fallback clusters");

        let p_cpus: Vec<usize> = (0..n)
            .filter(|&i| t.cpus[i].efficiency_class == 1)
            .collect();
        let e_cpus: Vec<usize> = (0..n)
            .filter(|&i| t.cpus[i].efficiency_class == 0)
            .collect();
        assert_eq!(
            p_cpus.len() as u32,
            c.p.logical,
            "{name}: P cores are class 1"
        );
        assert_eq!(
            e_cpus.len() as u32,
            c.e.logical,
            "{name}: E cores are class 0"
        );
        // one L2 per cluster: clusters x cpus_per_l2 covers each level exactly
        for (lv, cpus) in [(0u8, &p_cpus), (1, &e_cpus)] {
            let l = levels[lv as usize];
            let mut clusters: Vec<u8> = cpus.iter().map(|&i| t.cpus[i].cluster).collect();
            clusters.dedup();
            assert_eq!(
                clusters.len() as u32,
                l.logical / l.cpus_per_l2,
                "{name}: level {lv} clusters"
            );
            for &i in cpus.iter() {
                assert_eq!(t.cpus[i].l2, l.l2);
                assert_eq!((t.cpus[i].l1i, t.cpus[i].l1d), (l.l1i, l.l1d));
            }
        }
        // CPU sets / affinity: only P cores = fast, only E = slow, a mix = no preference
        let pm: u64 = p_cpus.iter().map(|&i| 1u64 << i).sum();
        assert_eq!(want_of_mask(&t, pm), Want::Fast, "{name}");
        assert_eq!(
            want_of_mask(&t, pm & pm.wrapping_neg()),
            Want::Fast,
            "{name}: one P core"
        );
        assert_eq!(want_of_mask(&t, t.all_mask() & !pm), Want::Slow, "{name}");
        assert_eq!(want_of_mask(&t, t.all_mask()), Want::Any, "{name}");
        let ids: Vec<u32> = p_cpus.iter().map(|&i| CPU_SET_ID_BASE + i as u32).collect();
        assert_eq!(mask_of_cpu_sets(&t, &ids), Some(pm), "{name}");

        // CPUID, from the same table
        let h = Hybrid::new(&t.cpus[..n], 128).unwrap();
        assert_eq!(h.len(), n);
        for i in 0..n as u32 {
            let cpu = &t.cpus[i as usize];
            let l = levels[cpu.level as usize];
            let want = if cpu.efficiency_class == 1 {
                CORE_TYPE_CORE
            } else {
                CORE_TYPE_ATOM
            };
            assert_eq!(h.leaf_1a(i), [want << 24, 0, 0, 0], "{name} cpu {i}");
            let l2 = h.leaf_4(i, 2, 0x3f);
            assert_eq!(l2[0] & 0x1f, 3, "unified");
            assert_eq!(l2[0] >> 5 & 7, 2, "level 2");
            assert_eq!(
                (l2[0] >> 14 & 0xfff) + 1,
                l.cpus_per_l2,
                "{name} cpu {i}: sharing"
            );
            assert_eq!(l2[0] >> 26, 0x3f);
            let size = |r: [u32; 4]| ((r[1] >> 22) + 1) * ((r[1] & 0xfff) + 1) * (r[2] + 1);
            assert_eq!(size(l2), l.l2, "{name} cpu {i}: L2 size");
            assert_eq!((l2[1] & 0xfff) + 1, 128, "line");
            assert_eq!(size(h.leaf_4(i, 0, 0)), l.l1d);
            assert_eq!(size(h.leaf_4(i, 1, 0)), l.l1i);
            assert_eq!(h.leaf_4(i, 0, 0)[0] & 0x1f, 1, "data");
            assert_eq!(h.leaf_4(i, 1, 0)[0] & 0x1f, 2, "instruction");
            assert_eq!(h.leaf_4(i, 3, 0), [0; 4], "null descriptor ends the list");
            assert_eq!(h.ext_l2_ecx(i) >> 16, l.l2 / 1024);
            assert_eq!(h.ext_l2_ecx(i) & 0xff, 128);
        }
    }
}

#[test]
fn hybrid_cpuid_edges() {
    let t = build(
        8,
        &[lv(4, 16 << 20, 4), lv(4, 4 << 20, 4)],
        &dt_run(&[(b'E', 4, 0), (b'P', 4, 1)]),
    );
    // an odd line reads as 64; a CPU number past the table wraps (never out of bounds)
    let h = Hybrid::new(&t.cpus[..8], 100).unwrap();
    assert_eq!(h.leaf_4(4, 2, 0)[1] & 0xfff, 63);
    assert_eq!(h.leaf_1a(12), h.leaf_1a(4));
    assert_eq!(h.leaf_1a(u32::MAX), h.leaf_1a(u32::MAX % 8));
    // the L1 entries here are 1 and 2 bytes: still one set, never a zero divisor
    assert_eq!(h.leaf_4(0, 0, 0)[2], 0);
    // a cluster index out of range is refused (a corrupt table)
    let mut bad = t.cpus;
    bad[3].cluster = 200;
    assert_eq!(Hybrid::new(&bad[..8], 128), None);
    // 256-byte lines: leaf 4 says 256, 0x80000006's byte field saturates
    let h = Hybrid::new(&t.cpus[..8], 256).unwrap();
    assert_eq!((h.leaf_4(4, 2, 0)[1] & 0xfff) + 1, 256);
    assert_eq!(h.ext_l2_ecx(4) & 0xff, 0xff);
    assert_eq!(h.l2_sharing(0), 4);
}

// ------------------------------------------------------------------ ARM processor features

fn sysctls<'a>(table: &'a [(&'a str, bool)]) -> impl FnMut(&str) -> Option<bool> + 'a {
    move |name| table.iter().find(|(n, _)| *n == name).map(|&(_, v)| v)
}

fn present(f: &arm::Features) -> Vec<u32> {
    (0..192).filter(|&pf| f.has(pf)).collect()
}

const M1_SYSCTLS: &[(&str, bool)] = &[
    ("FEAT_LSE", true),
    ("FEAT_LSE2", true),
    ("FEAT_LRCPC", true),
    ("FEAT_CRC32", true),
    ("FEAT_AES", true),
    ("FEAT_PMULL", true),
    ("FEAT_SHA1", true),
    ("FEAT_SHA256", true),
    ("FEAT_SHA512", true),
    ("FEAT_SHA3", true),
    ("FEAT_DotProd", true),
    ("FEAT_FP16", true),
    ("FEAT_JSCVT", true),
    ("FEAT_BF16", false),
    ("FEAT_EBF16", false),
    ("FEAT_I8MM", false),
    ("FEAT_SME", false),
    ("FEAT_SME2", false),
    ("FEAT_SME_F64F64", false),
    ("FEAT_SME_I16I64", false),
];

const M1_PF: &[u32] = &[
    18, 19, 24, 25, 27, 29, 30, 31, 34, 43, 44, 45, 62, 64, 65, 67,
];

#[test]
fn arm_m1() {
    let f = arm::windows_features(sysctls(M1_SYSCTLS));
    assert_eq!(present(&f), M1_PF);
    assert_eq!(f.count(), M1_PF.len() as u32);
    // 64.. live in the bitmap: SHA3 (64) is bit 0, FP16 (67) bit 3
    assert_eq!(f.ext, [0b1011, 0]);
    assert_eq!(f.bytes[30], 1);
    assert_eq!(f.bytes[63], 0);
}

#[test]
fn arm_m4_like() {
    // M4: I8MM, BF16, EBF16, SME, SME2 and the two SME extensions; SME stays unreported (arm.rs MAP)
    let mut table: Vec<(&str, bool)> = M1_SYSCTLS
        .iter()
        .filter(|(n, _)| !n.contains("SME") && !n.contains("BF16") && *n != "FEAT_I8MM")
        .copied()
        .collect();
    table.extend([
        ("FEAT_I8MM", true),
        ("FEAT_BF16", true),
        ("FEAT_EBF16", true),
        ("FEAT_SME", true),
        ("FEAT_SME2", true),
        ("FEAT_SME2p1", false),
        ("FEAT_SME_F64F64", true),
        ("FEAT_SME_I16I64", true),
    ]);
    let f = arm::windows_features(sysctls(&table));
    let mut want = M1_PF.to_vec();
    want.extend([66, 68, 69]);
    want.sort();
    assert_eq!(present(&f), want);
    // no SVE (46..=59) and no SME (70..=88)
    assert!((46..=59).chain(70..=88).all(|pf| !f.has(pf)));
}

#[test]
fn arm_nothing_readable_is_the_m1_floor() {
    let f = arm::windows_features(|_| None);
    assert_eq!(present(&f), M1_PF);
}

#[test]
fn arm_explicit_zero_and_partial_crypto() {
    // a sysctl that says 0 wins over the floor; crypto needs all four names
    let f = arm::windows_features(sysctls(&[("FEAT_LSE", false), ("FEAT_PMULL", false)]));
    assert!(!f.has(34) && !f.has(30));
    assert!(f.has(31) && f.has(62) && f.has(19));
    // each name is read at most once
    let mut reads: Vec<std::string::String> = Vec::new();
    arm::windows_features(|n| {
        reads.push(n.into());
        None
    });
    let n = reads.len();
    reads.sort();
    reads.dedup();
    assert_eq!(reads.len(), n);
    // past the bitmap reads as absent
    assert!(!f.has(191) && !f.has(10_000));
}
