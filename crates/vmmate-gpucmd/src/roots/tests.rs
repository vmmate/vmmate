use super::*;
use alloc::vec;
use alloc::vec::Vec;

fn consts(at: u32, dest: u32, num: u32, base: Vec<u32>) -> Op {
    Op {
        kind: Kind::Constants { dest, num, base },
        at,
        slots: [0, 1, NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT],
    }
}

fn cbv(at: u32) -> Op {
    Op {
        kind: Kind::Cbv,
        at,
        slots: [2, NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT, 13],
    }
}

/// The D3D12ExecuteIndirect sample's record: a root CBV, then DrawInstanced (24 bytes).
#[test]
fn sample_signature_round_trips() {
    let ops = vec![cbv(0)];
    let w = encode(&ops);
    assert_eq!(w.len(), OP_WORDS);
    assert_eq!(w[0], KIND_CBV);
    assert_eq!(w[4], 2 | 0xff << 8 | 0xff << 16 | 0xff << 24);
    assert_eq!(w[5], 0xff | 13 << 8);
    assert_eq!(decode(&w).unwrap(), ops);
    assert_eq!(check(&ops, 0, 24, 1024, 24, 24 * 1024), Ok(()));
    assert!(
        check(&ops, 0, 24, 1024, 28, 1 << 20).is_err(),
        "the draw past the stride"
    );
    let mixed = vec![
        consts(8, 1, 2, vec![7, 8, 9, 10]),
        cbv(0),
        consts(16, 0, 1, vec![5]),
    ];
    assert_eq!(decode(&encode(&mixed)).unwrap(), mixed);
}

#[test]
fn malformed_op_lists_are_refused() {
    let good = encode(&[consts(0, 0, 2, vec![1, 2])]);
    assert_eq!(
        decode(&[]),
        Ok(Vec::new()),
        "a signature without root arguments"
    );
    assert!(decode(&good[..OP_WORDS - 1]).is_err(), "short header");
    assert!(decode(&good[..OP_WORDS + 1]).is_err(), "short base");
    let mut many = Vec::new();
    for _ in 0..=MAX_OPS {
        many.extend(encode(&[cbv(0)]));
    }
    assert!(decode(&many).is_err(), "17 ops");
    let edit = |f: &dyn Fn(&mut Vec<u32>)| {
        let mut w = good.clone();
        f(&mut w);
        decode(&w)
    };
    assert!(edit(&|w| w[0] = 7 | 2 << 8).is_err(), "kind");
    assert!(edit(&|w| w[1] = 2).is_err(), "unaligned record offset");
    assert!(edit(&|w| w[2] = 1).is_err(), "dest + num past the base");
    assert!(edit(&|w| w[2] = u32::MAX).is_err(), "dest wraps");
    assert!(edit(&|w| w[3] = 0).is_err(), "no constants");
    assert!(edit(&|w| w[4] = 14).is_err(), "slot 14");
    assert!(edit(&|w| w[5] |= 1 << 16).is_err(), "reserved slot bits");
    let mut big = vec![KIND_CONSTANTS | 65 << 8, 0, 0, 1, 0, 0];
    big.extend(core::iter::repeat_n(0, 65));
    assert!(decode(&big).is_err(), "65 base constants");
    let mut c = encode(&[cbv(0)]);
    c[0] |= 1 << 8;
    c.push(0);
    assert!(decode(&c).is_err(), "a CBV with base constants");
    let mut c = encode(&[cbv(0)]);
    c[3] = 1;
    assert!(decode(&c).is_err(), "a CBV with a count");
}

#[test]
fn calls_stay_inside_the_argument_buffer() {
    let ops = [cbv(0), consts(8, 0, 4, vec![0; 4])];
    // records of 24 bytes, the ops end at byte 24
    assert_eq!(check(&ops, 0, 24, 3, 0, 72), Ok(()));
    assert!(
        check(&ops, 0, 24, 3, 0, 71).is_err(),
        "the last record's tail"
    );
    assert_eq!(check(&ops, 4, 24, 3, 0, 76), Ok(()));
    assert!(
        check(&ops, 2, 24, 3, 0, 1 << 20).is_err(),
        "unaligned first"
    );
    assert!(
        check(&ops, 0, 22, 3, 0, 1 << 20).is_err(),
        "unaligned stride"
    );
    assert!(
        check(&ops, 0, 20, 3, 0, 1 << 20).is_err(),
        "an op past the stride"
    );
    assert!(check(&ops, 0, 0, 3, 0, 1 << 20).is_err(), "zero stride");
    assert!(check(&ops, 0, 24, MAX_RECORDS + 1, 0, u64::MAX).is_err());
    assert_eq!(
        check(&ops, 0, 24, 0, 0, 0),
        Ok(()),
        "no records read nothing"
    );
    // a draw after the ops extends what each record reads
    assert_eq!(check(&[], 0, 40, 2, 40, 80), Ok(()));
    assert!(check(&[], 0, 40, 2, 40, 79).is_err());
    // u64 arithmetic, no wrap: 65 536 records of the largest stride end past 4 GiB, which
    // the kernels' 32-bit record indexing refuses
    assert_eq!(
        check(&ops, u32::MAX - 3, 1 << 16, MAX_RECORDS, 0, u64::MAX),
        Err("root records past 4 GiB")
    );
    assert!(
        check(
            &ops,
            u32::MAX - 3,
            1 << 16,
            MAX_RECORDS,
            0,
            u64::from(u32::MAX)
        )
        .is_err()
    );
    // an op whose end wraps u32
    let wrap = Op {
        kind: Kind::Cbv,
        at: u32::MAX - 3,
        slots: [NO_SLOT; STAGES],
    };
    assert!(check(&[wrap], 0, u32::MAX - 3, 1, 0, u64::MAX).is_err());
}

#[test]
fn regions_are_aligned_and_cover_what_shaders_read() {
    let ops = [cbv(0), consts(8, 0, 2, vec![1, 2, 3])];
    let l = layout(&ops, &[112, 0], 1024).unwrap();
    assert_eq!(
        l.regions,
        [
            Region {
                offset: 0,
                words: 28
            },
            Region {
                offset: 256,
                words: 4
            }
        ]
    );
    assert_eq!((l.block, l.bytes), (512, 512 * 1024));
    assert_eq!(l.at(3, 1), 3 * 512 + 256);
    // a CBV nothing reads still gets a vector; a constant buffer read past its parameter
    let l = layout(&ops, &[0, 4000], 1).unwrap();
    assert_eq!(l.regions[0].words, 4);
    assert_eq!(
        l.regions[1],
        Region {
            offset: 256,
            words: 1000
        }
    );
    assert_eq!(l.block, 256 + 4096);
    // needs past 64 KiB are clamped; the scratch cap holds
    let l = layout(&ops[..1], &[u32::MAX], 1).unwrap();
    assert_eq!(l.regions[0].words, MAX_NEED / 4);
    assert!(layout(&ops[..1], &[MAX_NEED], 256).is_some());
    assert!(layout(&ops[..1], &[MAX_NEED], 257).is_none());
    assert_eq!(layout(&ops, &[16, 16], 0).unwrap().bytes, 0);
    for (k, r) in l.regions.iter().enumerate() {
        assert!(
            r.offset.is_multiple_of(REGION_ALIGN) && r.words * 4 <= l.block,
            "{k}"
        );
    }
}

fn table() -> Vec<VaEntry> {
    vec![
        VaEntry {
            va: 1 << 32,
            len: 1024,
            addr: 0x10_0000,
        },
        VaEntry {
            va: (1 << 32) + (64 << 10),
            len: 256,
            addr: 0x20_0000,
        },
        VaEntry {
            va: (1 << 32) + (128 << 10),
            len: 1 << 20,
            addr: 0x30_0000,
        },
    ]
}

#[test]
fn addresses_resolve_inside_their_range_only() {
    let t = table();
    assert_eq!(find(&t, 1 << 32), Some(0));
    assert_eq!(find(&t, (1 << 32) + 1023), Some(0));
    assert_eq!(find(&t, (1 << 32) + 1024), None, "the gap after a range");
    assert_eq!(find(&t, (1 << 32) - 1), None, "below the first");
    assert_eq!(find(&t, (1 << 32) + (64 << 10) + 255), Some(1));
    assert_eq!(
        find(&t, (1 << 32) + (128 << 10) + (1 << 20)),
        None,
        "past the last"
    );
    assert_eq!(find(&t, u64::MAX), None);
    assert_eq!(find(&[], 1 << 32), None);
    assert_eq!(cbv_source(&t, (1 << 32) + 256), Some((0x10_0100, 768)));
    assert_eq!(cbv_source(&t, (1 << 32) + 8), None, "not 16-aligned");
    assert_eq!(cbv_source(&t, (1 << 32) + 2048), None);
    for k in 0..=t.len() {
        assert_eq!(find(&t[..k], (1 << 32) + 16), (k > 0).then_some(0));
    }
}

#[test]
fn registry_keeps_ranges_disjoint() {
    let mut r = Registry::default();
    assert!(r.insert(5, 1 << 32, 256));
    assert!(!r.insert(6, (1 << 32) + 255, 16), "overlaps the end");
    assert!(!r.insert(6, (1 << 32) - 1, 2), "overlaps the start");
    assert!(!r.insert(6, (1 << 32) - 16, 1024), "covers it");
    assert!(!r.insert(6, u64::MAX, 2), "wraps");
    assert!(!r.insert(6, 1 << 33, 0), "empty");
    assert!(!r.insert(0, 1 << 33, 16), "object 0");
    assert!(r.insert(6, (1 << 32) + 256, 16), "adjacent");
    let v = r.version;
    assert!(r.insert(5, 1 << 34, 64), "a buffer moves");
    assert!(r.version > v);
    assert_eq!(
        r.iter().collect::<Vec<_>>(),
        [((1 << 32) + 256, 16, 6), (1 << 34, 64, 5)]
    );
    assert!(r.insert(7, 1 << 32, 256), "the old range is free again");
    // a move whose own old range sits between it and another buffer's range still sees it
    assert!(
        !r.insert(6, (1 << 32) + 100, 200),
        "overlaps 7 behind 6's old range"
    );
    assert!(r.remove(5) && !r.remove(5));
    assert_eq!(r.len(), 2);
}

#[test]
fn kernel_block_layout() {
    let ops = [consts(4, 1, 2, vec![10, 11, 12]), cbv(12)];
    let l = layout(&ops, &[0, 256], 8).unwrap();
    let w = kernel_words(&ops, &l, 8, 24, 3);
    assert_eq!(&w[..HEADER_WORDS], &[8, 6, l.block / 4, 2, 3, 0, 0, 0]);
    let o0 = &w[HEADER_WORDS..HEADER_WORDS + KERNEL_OP_WORDS];
    let base_at = (HEADER_WORDS + 2 * KERNEL_OP_WORDS) as u32;
    assert_eq!(o0, &[KIND_CONSTANTS, 1, 1, 2, 0, 4, base_at, 3]);
    let o1 = &w[HEADER_WORDS + KERNEL_OP_WORDS..HEADER_WORDS + 2 * KERNEL_OP_WORDS];
    assert_eq!(o1, &[KIND_CBV, 3, 0, 0, 64, 64, base_at + 3, 0]);
    assert_eq!(&w[base_at as usize..], &[10, 11, 12]);
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// A buffer of the replay's model: its D3D12 range and bytes.
struct Res {
    va: u64,
    data: Vec<u8>,
    addr: u64,
}

/// What the replay's CPU route makes a shader read for one op of one record, independent of
/// the reference model: `Cmd::Consts` merges the record's constants into the parameter's,
/// `put_consts` uploads them, and the executor pads a constant buffer shorter than the shader's
/// read with zeros; `put_root_cbv` binds the buffer holding the address at its offset (none
/// when no buffer holds it or the offset is not 16-aligned), read up to the buffer's end.
fn replay_view(op: &Op, words: u32, rec: &[u8], res: &[Res]) -> Vec<u32> {
    match &op.kind {
        Kind::Constants { dest, num, base } => {
            let mut v = base.clone();
            for k in 0..*num {
                v[(dest + k) as usize] = record_word(rec, op.at + 4 * k);
            }
            (0..words as usize)
                .map(|w| v.get(w).copied().unwrap_or(0))
                .collect()
        }
        Kind::Cbv => {
            let va =
                u64::from(record_word(rec, op.at)) | u64::from(record_word(rec, op.at + 4)) << 32;
            let held = res
                .iter()
                .find(|r| va >= r.va && va - r.va < r.data.len() as u64)
                .filter(|r| (va - r.va).is_multiple_of(16));
            // (the replay binds whole vectors inside the buffer: past them a shader reads 0)
            (0..words as u64)
                .map(|w| {
                    held.and_then(|r| {
                        let o = (va - r.va + 4 * w) as usize;
                        let whole = (r.data.len() - (va - r.va) as usize) / 16 * 16;
                        r.data
                            .get(o..o + 4)
                            .filter(|_| o + 4 <= (va - r.va) as usize + whole)
                    })
                    .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                })
                .collect()
        }
    }
}

/// 20 000 random calls: the fill's regions equal what the replay's CPU route binds, for root
/// constants (any dest, count and base) and root CBVs (addresses inside, between and past the
/// registered buffers, aligned or not), with regions shorter and longer than the data.
#[test]
fn fill_matches_the_replay() {
    let mut g = Rng(0x9e37_79b9_7f4a_7c15);
    for case in 0..20_000 {
        let mut reg = Registry::default();
        let mut res = Vec::new();
        for i in 0..g.below(5) {
            let len = 4 * (1 + g.below(300)) as usize;
            let va = (1 << 32) + i * (64 << 10);
            let data: Vec<u8> = (0..len).map(|_| g.next() as u8).collect();
            let addr = 0x1_0000_0000 * (i + 1);
            assert!(reg.insert(i as u32 + 1, va, len as u64));
            res.push(Res { va, data, addr });
        }
        let entries: Vec<VaEntry> = reg
            .iter()
            .map(|(va, len, id)| VaEntry {
                va,
                len,
                addr: res[id as usize - 1].addr,
            })
            .collect();
        let read = |a: u64| {
            res.iter()
                .find(|r| a >= r.addr && a - r.addr < r.data.len() as u64)
                .map_or(0xdead_beef, |r| {
                    let o = (a - r.addr) as usize;
                    u32::from_le_bytes([r.data[o], r.data[o + 1], r.data[o + 2], r.data[o + 3]])
                })
        };
        let op = if g.below(2) == 0 {
            let n = 1 + g.below(MAX_BASE as u64) as u32;
            let num = 1 + g.below(u64::from(n)) as u32;
            let dest = g.below(u64::from(n - num + 1)) as u32;
            let base = (0..n).map(|_| g.next() as u32).collect();
            consts(4 * g.below(8) as u32, dest, num, base)
        } else {
            cbv(4 * g.below(8) as u32)
        };
        let mut rec: Vec<u8> = (0..op.at + op.bytes()).map(|_| g.next() as u8).collect();
        if let (Kind::Cbv, false) = (&op.kind, res.is_empty()) {
            let r = &res[g.below(res.len() as u64) as usize];
            let off = match g.below(4) {
                0 => g.below(r.data.len() as u64 + 64),
                1 => r.data.len() as u64,
                _ => 16 * g.below(r.data.len() as u64 / 16 + 1),
            };
            let at = op.at as usize;
            rec[at..at + 8].copy_from_slice(&(r.va + off).to_le_bytes());
        }
        let need = [0, 16, 112, 256, 4 * g.below(400) as u32][g.below(5) as usize];
        let l = layout(core::slice::from_ref(&op), &[need], 1).unwrap();
        let words = l.regions[0].words;
        let got = fill_region(&op, words, &rec, &entries, read);
        assert_eq!(got.len(), words as usize);
        assert_eq!(
            got,
            replay_view(&op, words, &rec, &res),
            "case {case}: {op:?}"
        );
    }
}

/// A destroyed buffer's range leaves the registry, and a buffer created later at the same
/// addresses resolves to the new buffer, never the old one.
#[test]
fn a_destroyed_buffers_range_resolves_to_its_successor() {
    let mut r = Registry::default();
    let va = 1u64 << 32;
    assert!(r.insert(7, va, 256));
    assert!(r.contains(7));
    let v = r.version;
    assert!(!r.insert(8, va, 256), "the live range is 7's");
    assert!(r.remove(7));
    assert!(!r.contains(7) && r.version > v);
    assert!(r.insert(8, va, 256), "the same range, a new buffer");
    let entries: Vec<VaEntry> = r
        .iter()
        .map(|(va, len, id)| VaEntry {
            va,
            len,
            addr: u64::from(id) << 40,
        })
        .collect();
    assert_eq!(
        cbv_source(&entries, va + 32),
        Some(((8u64 << 40) + 32, 224))
    );
    assert!(!r.remove(7), "removed once");
}

/// A root CBV reads whole vectors: the tail of a range that is not a multiple of 16 bytes
/// reads zeros, as the replay's window leaves it.
#[test]
fn root_cbvs_read_whole_vectors() {
    let e = [VaEntry {
        va: 1 << 32,
        len: 44,
        addr: 0x1000,
    }];
    assert_eq!(cbv_source(&e, 1 << 32), Some((0x1000, 32)));
    assert_eq!(cbv_source(&e, (1 << 32) + 32), Some((0x1020, 0)));
    let got = fill_region(&cbv(0), 12, &((1u64 << 32).to_le_bytes()), &e, |_| 5);
    assert_eq!(got, [5, 5, 5, 5, 5, 5, 5, 5, 0, 0, 0, 0]);
}

/// Records past 4 GiB of the argument buffer are refused (the kernels index in 32 bits).
#[test]
fn records_past_4_gib_are_refused() {
    let ops = vec![cbv(0)];
    let big = 1u64 << 40;
    assert_eq!(check(&ops, 0, 1 << 20, 4096, 24, big), Ok(()));
    assert_eq!(
        check(&ops, 0, 1 << 20, 4097, 24, big),
        Err("root records past 4 GiB")
    );
}

/// The executor's side: ranges unregistered (their buffers still alive)
/// leave room, so a loop far past the cap keeps registering; a full table refuses the next new
/// range and nothing else.
#[test]
fn unregistered_ranges_free_the_table() {
    let mut r = Registry::default();
    let va = |i: u64| (1u64 << 32) + i * (64 << 10);
    for i in 0..MAX_ENTRIES as u64 + 500 {
        assert!(r.insert(1, va(i), 256), "{i}");
        assert!(r.remove(1));
    }
    assert!(r.is_empty());
    for i in 0..MAX_ENTRIES as u32 {
        assert!(r.insert(i + 1, va(u64::from(i)), 256));
    }
    assert!(!r.insert(MAX_ENTRIES as u32 + 1, va(1 << 20), 256), "full");
    assert!(
        r.insert(1, va(1 << 20), 256),
        "a registered buffer still moves"
    );
    assert!(r.remove(2));
    assert!(r.insert(MAX_ENTRIES as u32 + 1, va(1 << 20) + (64 << 10), 256));
}
