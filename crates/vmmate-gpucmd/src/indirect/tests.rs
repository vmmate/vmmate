use super::*;
use std::vec::Vec;

fn le(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn limits(vertices: u32) -> Limits {
    Limits {
        vertices,
        ..Default::default()
    }
}

#[test]
fn elements_a_binding_can_fetch() {
    // 100 bytes, offset 4, stride 16, 12 bytes read: elements at 4, 20, .. 84 (84 + 12 = 96)
    assert_eq!(elements(100, 4, 16, 12), 6);
    assert_eq!(
        elements(96, 4, 16, 12),
        6,
        "the last element ends at the buffer's end"
    );
    assert_eq!(elements(95, 4, 16, 12), 5);
    assert_eq!(elements(15, 4, 16, 12), 0, "not even one");
    assert_eq!(
        elements(16, 4, 0, 12),
        NO_LIMIT,
        "stride 0: one element, any index"
    );
    assert_eq!(elements(15, 4, 0, 12), 0);
    assert_eq!(elements(u64::MAX, 0, 1, 1), NO_LIMIT, "clamped");
    assert_eq!(elements(10, u32::MAX, 4, u32::MAX), 0, "no wrap");
}

#[test]
fn limits_block_layout() {
    let mut l = Limits {
        vertices: 7,
        index_elems: 9,
        index_base: 3,
        index_size: 2,
        strip: 1,
        ..Default::default()
    };
    assert!(l.push_instance_slot(2, 5));
    assert!(l.push_instance_slot(1, 8));
    let w = l.to_words();
    assert_eq!(w[..10], [7, 9, 3, 2, 1, 2, 2, 5, 1, 8]);
    assert_eq!(w.len(), LIMIT_WORDS);
    assert_eq!(w[6 + 2 * SLOTS..], [0, 0, 0, 0, 0, 0, 0, 0]);
    l.index_bounds = [1, 4, 6];
    assert_eq!(l.to_words()[6 + 2 * SLOTS..COUNT_GATE_WORD], [1, 4, 6]);
    // the kernel reads the count gate at lim[41], lim[42]
    assert_eq!(COUNT_GATE_WORD, 41);
    l.count_gate = [1, 9];
    l.work = 7;
    assert_eq!(l.to_words()[41..44], [1, 9, 7]);
    // a per-call pass's strides (D3D12 ExecuteIndirect) at lim[44], lim[45]
    assert_eq!(RECORDS_WORD, 44);
    l.records = [6, 8];
    assert_eq!(l.to_words()[44..], [6, 8]);
    for _ in 2..SLOTS {
        assert!(l.push_instance_slot(1, 1));
    }
    assert!(!l.push_instance_slot(1, 1), "16 slots at most");
    assert_eq!(l.instance_slots as usize, SLOTS);
}

/// A per-call pass's threadgroup `g` applies one command's rules at gate position
/// `count_gate[1] + g`: with a count of 5, groups 0-4 of a pass from position 0 run.
#[test]
fn per_call_groups_gate_by_their_position() {
    let mut l = limits(100);
    l.count_gate = [1, 0];
    l.work = 1000;
    l.records = [6, 8];
    for g in 0..8u32 {
        let r = l.for_record(g);
        assert_eq!((r.count_gate, r.records, r.work), ([1, g], [0, 0], 1000));
        assert_eq!(gated_in(&r, 5, 3, 1), g < 5, "group {g}");
    }
    let mut far = l;
    far.count_gate = [1, u32::MAX];
    assert_eq!(
        far.for_record(1).count_gate,
        [1, 0],
        "wraps as the kernel adds"
    );
}

#[test]
fn count_gate_runs_the_first_count_commands() {
    // D3D12: min(count, MaxCommandCount) commands run; the producer sends MaxCommandCount
    // (cut to the buffer), each with its position
    for count in 0..6u32 {
        let ran: Vec<u32> = (0..4).filter(|&i| counted_in(count, i)).collect();
        let want: Vec<u32> = (0..count.min(4)).collect();
        assert_eq!(ran, want, "count {count}");
    }
    assert!(!counted_in(0, 0), "a zero count runs nothing");
    assert!(counted_in(u32::MAX, u32::MAX - 1));
    assert!(!counted_in(u32::MAX, u32::MAX));
    let mut l = limits(NO_LIMIT);
    assert!(gated_in(&l, 0, 3, 1), "no gate: always");
    l.count_gate = [1, 2];
    assert!(!gated_in(&l, 2, 3, 1));
    assert!(gated_in(&l, 3, 3, 1));
    // the work cap: vertices x instances
    l.work = 12;
    assert!(gated_in(&l, 3, 3, 4));
    assert!(!gated_in(&l, 3, 13, 1));
    assert!(!gated_in(&l, 3, u32::MAX, u32::MAX));
}

#[test]
fn work_caps_bound_products_without_overflow() {
    assert!(within_work(0, &[u32::MAX, u32::MAX, u32::MAX]), "0: no cap");
    assert!(within_work(64, &[4, 4, 4]));
    assert!(!within_work(63, &[4, 4, 4]));
    assert!(within_work(u32::MAX, &[65535, 65535, 1]));
    assert!(!within_work(u32::MAX, &[65535, 65535, 65535]));
    assert!(
        within_work(5, &[0, u32::MAX]),
        "an empty command does no work"
    );
}

#[test]
fn arguments_parse_in_d3d11_order() {
    let d = Draw::parse(&le(&[36, 2, 6, 5])).unwrap();
    assert_eq!(
        d,
        Draw {
            vertices: 36,
            instances: 2,
            start_vertex: 6,
            start_instance: 5
        }
    );
    assert_eq!(Draw::parse(&le(&[1, 2, 3])), None);
    let d = DrawIndexed::parse(&le(&[12, 3, 100, (-4i32) as u32, 7])).unwrap();
    assert_eq!(d.base_vertex, -4);
    assert_eq!(d.start_instance, 7);
    assert_eq!(DrawIndexed::parse(&le(&[1, 2, 3, 4])), None);
}

#[test]
fn non_indexed_ranges() {
    let l = limits(10);
    let d = |vertices, start_vertex| Draw {
        vertices,
        instances: 1,
        start_vertex,
        start_instance: 0,
    };
    assert!(admit_draw(&d(10, 0), &l));
    assert!(admit_draw(&d(1, 9), &l));
    assert!(!admit_draw(&d(1, 10), &l));
    assert!(!admit_draw(&d(11, 0), &l));
    assert!(!admit_draw(&d(2, u32::MAX), &l), "no wrap");
    assert!(admit_draw(&d(0, u32::MAX), &l), "empty: reads nothing");
    assert!(admit_draw(&d(u32::MAX, u32::MAX), &limits(NO_LIMIT)));
    assert!(!admit_draw(&d(1, 0), &limits(0)));
}

#[test]
fn instance_slots_with_step_rates() {
    let mut l = limits(NO_LIMIT);
    l.push_instance_slot(1, 4);
    l.push_instance_slot(3, 2);
    let d = |instances, start_instance| Draw {
        vertices: 3,
        instances,
        start_vertex: 0,
        start_instance,
    };
    assert!(admit_draw(&d(4, 0), &l), "slot 1 reads (4 - 1) / 3 = 1 < 2");
    assert!(!admit_draw(&d(5, 0), &l), "slot 0 reads 4");
    assert!(!admit_draw(&d(1, 2), &l), "slot 1 reads 2 + 0");
    assert!(admit_draw(&d(0, u32::MAX), &l));
    assert!(!admit_draw(&d(u32::MAX, u32::MAX), &l));
    let mut zero = limits(NO_LIMIT);
    zero.push_instance_slot(0, 1);
    assert!(
        !admit_draw(&d(9, 0), &zero),
        "rate 0 counts as 1 (no division by zero)"
    );
}

fn indexed(l: &Limits, ib: &[u8], indices: u32, start_index: u32, base_vertex: i32) -> bool {
    let a = DrawIndexed {
        indices,
        instances: 1,
        start_index,
        base_vertex,
        start_instance: 0,
    };
    admit_indexed(&a, l, ib)
}

#[test]
fn indexed_index_range_and_values() {
    // 32-bit indices, binding offset 1 index: buffer [99, 0, 1, 2, 9]
    let ib = le(&[99, 0, 1, 2, 9]);
    let l = Limits {
        vertices: 10,
        index_elems: 4,
        index_base: 1,
        index_size: 4,
        ..Default::default()
    };
    assert!(indexed(&l, &ib, 4, 0, 0), "0, 1, 2, 9");
    assert!(!indexed(&l, &ib, 5, 0, 0), "past the index buffer");
    assert!(!indexed(&l, &ib, 1, 4, 0));
    assert!(!indexed(&l, &ib, 2, u32::MAX, 0), "no wrap");
    assert!(
        !indexed(&l, &ib, 4, 0, 1),
        "9 + 1 = 10 is past the vertices"
    );
    assert!(indexed(&l, &ib, 3, 0, 7), "2 + 7 = 9");
    assert!(!indexed(&l, &ib, 3, 0, -1), "0 - 1 < 0");
    assert!(indexed(&l, &ib, 3, 1, -1), "1, 2, 9 minus 1");
    assert!(indexed(&l, &ib, 0, 77, -9), "empty");
    let none = Limits { index_size: 0, ..l };
    assert!(!indexed(&none, &ib, 1, 0, 0), "no index size: refused");
    let short = Limits {
        index_elems: 9,
        ..l
    };
    assert!(
        !indexed(&short, &ib, 5, 0, 0),
        "limits past the bytes: refused"
    );
}

#[test]
fn strips_skip_the_cut_value_lists_do_not() {
    let mut ib = Vec::new();
    for v in [0u16, 1, 0xffff, 2] {
        ib.extend(v.to_le_bytes());
    }
    let list = Limits {
        vertices: 3,
        index_elems: 4,
        index_size: 2,
        ..Default::default()
    };
    let strip = Limits { strip: 1, ..list };
    assert!(
        !indexed(&list, &ib, 4, 0, 0),
        "0xffff is a vertex in a list"
    );
    assert!(indexed(&strip, &ib, 4, 0, 0));
    assert!(
        indexed(&strip, &ib, 1, 2, -5),
        "only a cut: no vertex fetched"
    );
    // 32-bit cut
    let ib32 = le(&[u32::MAX, 1]);
    let strip32 = Limits {
        vertices: 2,
        index_elems: 2,
        index_size: 4,
        strip: 1,
        ..Default::default()
    };
    assert!(indexed(&strip32, &ib32, 2, 0, 0));
    assert!(!indexed(
        &Limits {
            strip: 0,
            ..strip32
        },
        &ib32,
        2,
        0,
        0
    ));
}

#[test]
fn sixteen_bit_draws_skip_the_scan_when_every_index_fits() {
    // the buffer holds no indices at all: an admit without reading them
    let l = Limits {
        vertices: 0x1_0000,
        index_elems: 3,
        index_size: 2,
        ..Default::default()
    };
    let ib = [0xffu8; 6];
    assert!(indexed(&l, &ib, 3, 0, 0));
    assert!(
        !indexed(&l, &ib, 3, 0, 1),
        "0xffff + 1 is past: scanned, refused"
    );
    assert_eq!(max_index(2, true), 0xfffe);
    assert_eq!(max_index(4, false), 0xffff_ffff);
}

/// xorshift64* (deterministic).
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    fn word(&mut self) -> u32 {
        // mostly small numbers, some huge (hostile arguments)
        match self.below(8) {
            0 => u32::MAX - self.below(4) as u32,
            1 => self.next() as u32,
            _ => self.below(24) as u32,
        }
    }
}

struct Slot {
    len: u64,
    offset: u32,
    stride: u32,
    need: u32,
    /// 0: per vertex, else the step rate
    rate: u32,
}

/// The direct draw's rule, written independently: every vertex and instance the draw fetches
/// ends inside its buffer.
fn brute(slots: &[Slot], ib: Option<(&[u8], u32, u32, bool)>, a: &DrawIndexed) -> bool {
    if a.indices == 0 || a.instances == 0 {
        return true;
    }
    let fits = |s: &Slot, e: u64| {
        u64::from(s.offset) + e * u64::from(s.stride) + u64::from(s.need) <= s.len
    };
    for s in slots.iter().filter(|s| s.rate != 0) {
        for j in 0..u64::from(a.instances) {
            if !fits(s, u64::from(a.start_instance) + j / u64::from(s.rate)) {
                return false;
            }
        }
    }
    for i in 0..u64::from(a.indices) {
        let vid: i64 = match ib {
            None => (u64::from(a.start_index) + i) as i64,
            Some((bytes, base, size, strip)) => {
                // (an offset past usize, i686, is outside the buffer: no truncating cast)
                let Ok(at) = usize::try_from(
                    (u64::from(base) + u64::from(a.start_index) + i) * u64::from(size),
                ) else {
                    return false;
                };
                let Some(b) = bytes.get(at..at + size as usize) else {
                    return false;
                };
                let v = if size == 2 {
                    u32::from(u16::from_le_bytes([b[0], b[1]]))
                } else {
                    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
                };
                if strip && v == if size == 2 { 0xffff } else { u32::MAX } {
                    continue;
                }
                i64::from(v) + i64::from(a.base_vertex)
            }
        };
        for s in slots.iter().filter(|s| s.rate == 0) {
            if vid < 0 || !fits(s, vid as u64) {
                return false;
            }
        }
    }
    true
}

/// Limits as the executor computes them from the same bindings (`known`: with the whole
/// buffer's index bounds, as for a CPU-current index buffer).
fn limits_of(slots: &[Slot], ib: Option<(&[u8], u32, u32, bool)>, known: bool) -> Limits {
    let mut l = limits(NO_LIMIT);
    for s in slots {
        let n = elements(s.len, s.offset, s.stride, s.need);
        if s.rate == 0 {
            l.vertices = l.vertices.min(n);
        } else {
            assert!(l.push_instance_slot(s.rate, n));
        }
    }
    if let Some((bytes, base, size, strip)) = ib {
        l.index_size = size;
        l.index_base = base;
        l.index_elems = (bytes.len() as u32 / size).saturating_sub(base);
        l.strip = u32::from(strip);
        if let (true, Some((lo, hi))) = (known, super::scan(bytes, &l, 0, l.index_elems)) {
            l.index_bounds = [1, lo, hi];
        }
    }
    l
}

/// The model agrees with the direct draw's rule on random (often hostile) bindings and
/// arguments: never admits a draw that reads outside a buffer, never refuses one that does
/// not.
#[test]
fn model_matches_the_direct_draw_rule() {
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut admitted, mut refused, mut scanned) = (0, 0, 0);
    for _ in 0..40_000 {
        let n = r.below(4) as usize;
        let slots: Vec<Slot> = (0..n)
            .map(|_| Slot {
                len: r.below(200),
                offset: r.below(40) as u32,
                stride: 4 * (1 + r.below(8) as u32),
                need: 4 * (1 + r.below(4) as u32),
                rate: if r.below(3) == 0 {
                    1 + r.below(3) as u32
                } else {
                    0
                },
            })
            .collect();
        let size = if r.below(2) == 0 { 2 } else { 4 };
        let strip = r.below(2) == 0;
        let count = r.below(24) as usize;
        let mut bytes = Vec::new();
        for _ in 0..count {
            let v = match r.below(10) {
                0 => u32::MAX,
                1 => r.next() as u32,
                _ => r.below(16) as u32,
            };
            if size == 2 {
                bytes.extend((v as u16).to_le_bytes());
            } else {
                bytes.extend(v.to_le_bytes());
            }
        }
        let base = r.below(count as u64 + 2) as u32;
        let use_ib = r.below(2) == 0;
        let ib = use_ib.then_some((&bytes[..], base, size, strip));
        let a = DrawIndexed {
            indices: r.word(),
            instances: r.word(),
            start_index: r.word(),
            base_vertex: match r.below(4) {
                0 => -(r.below(20) as i32),
                1 => i32::MIN,
                _ => r.below(20) as i32,
            },
            start_instance: r.word(),
        };
        // huge counts are refused by the range checks before any loop runs; keep the
        // brute force to the draws it can enumerate
        if u64::from(a.indices) * u64::from(a.instances.min(64)) > 4096 && a.instances < 64 {
            continue;
        }
        let a = DrawIndexed {
            instances: a.instances.min(64),
            indices: a.indices.min(64),
            ..a
        };
        let l = limits_of(&slots, ib, r.below(2) == 0);
        let model = if use_ib {
            if l.vertices != NO_LIMIT && a.base_vertex < 0 {
                scanned += 1;
            }
            admit_indexed(&a, &l, &bytes)
        } else {
            let d = Draw {
                vertices: a.indices,
                instances: a.instances,
                start_vertex: a.start_index,
                start_instance: a.start_instance,
            };
            admit_draw(&d, &l)
        };
        let truth = brute(&slots, ib, &a);
        assert_eq!(
            model,
            truth,
            "slots {:?} ib {:?} args {a:?} limits {l:?}",
            slots
                .iter()
                .map(|s| (s.len, s.offset, s.stride, s.need, s.rate))
                .collect::<Vec<_>>(),
            ib.map(|(b, base, size, strip)| (b.len(), base, size, strip)),
        );
        if model {
            admitted += 1;
        } else {
            refused += 1;
        }
    }
    assert!(
        admitted > 5000 && refused > 5000,
        "{admitted} admitted, {refused} refused"
    );
    assert!(scanned > 1000, "{scanned} scans");
}

/// GI1: the readback route (vmmate-d3d) skips an empty indirect draw and the executor compiles
/// no pipeline for one; both use these two functions, pinned here case by case.
#[test]
fn empty_draws_are_no_vertices_or_no_instances() {
    let cases: [([u32; 2], bool); 6] = [
        ([0, 0], true),
        ([0, 1], true),
        ([3, 0], true),
        ([1, 1], false),
        ([u32::MAX, 1], false),
        ([1, u32::MAX], false),
    ];
    for ([count, instances], empty) in cases {
        let d = Draw::parse(&le(&[count, instances, 7, 9])).unwrap();
        assert_eq!(d.is_empty(), empty, "draw {count} x {instances}");
        let x = DrawIndexed::parse(&le(&[count, instances, 7, (-2i32) as u32, 9])).unwrap();
        assert_eq!(x.is_empty(), empty, "indexed {count} x {instances}");
    }
}
