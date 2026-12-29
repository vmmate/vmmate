//! ExecuteIndirect root arguments: the GPU route's root blocks against the replay's own CPU
//! route. Platform-free: the CPU side is the code the replay runs
//! (`vmmate_d3d12::indirect::decode` for the records, `apply_root_constants` and
//! `root_constant_words` for root constants, `VaSpace::lookup` and
//! `footprint::root_cbv_window` for root CBVs), the GPU side the producer's code
//! (`gpu_signature`, `root_ops`, [`crate::indirect12::gpucmd_ops`], the protocol's encode and
//! decode) and the fill kernel's line-by-line model (`vmmate_gpucmd::roots::fill_region`).

use vmmate_d3d12::footprint::root_cbv_window;
use vmmate_d3d12::indirect::{
    Decoded, RawArg, Signature, apply_root_constants, decode, gpu_signature, root_constant_words,
    root_ops, ty,
};
use vmmate_d3d12::layout::{Binding, Layout};
use vmmate_d3d12::ranges::VaSpace;
use vmmate_d3d12::rootsig::{Param, RootParam, RootSignature, ViewKind};
use vmmate_gpucmd::roots::{self as gr, Registry, VaEntry};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }
}

/// Root constants (parameters 0 and 2, `counts` values) and root CBVs (1 and 3).
fn root_signature(counts: [u32; 2]) -> RootSignature {
    let consts = |reg, num| RootParam {
        param: Param::Constants { reg, space: 0, num },
        visibility: 0,
    };
    let cbv = |reg| RootParam {
        param: Param::View {
            kind: ViewKind::Cbv,
            reg,
            space: 0,
            flags: 0,
        },
        visibility: 0,
    };
    RootSignature {
        version: 2,
        params: vec![consts(0, counts[0]), cbv(1), consts(2, counts[1]), cbv(3)],
        ..Default::default()
    }
}

struct Buffer {
    va: u64,
    data: Vec<u8>,
    addr: u64,
}

fn word_at(data: &[u8], o: u64) -> Option<u32> {
    let o = usize::try_from(o).ok()?;
    data.get(o..o.checked_add(4)?)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// 20 000 random calls: for every record and every root argument, the words the GPU route's
/// fill writes where the shader reads equal what the CPU route binds there (root constants
/// over the parameter's current values; root CBVs inside, between, at the end of and past the
/// buffers, aligned or not, in buffers whose size is not a whole number of vectors). Where the
/// CPU route leaves a root CBV unbound (an address no buffer holds, or not 16-aligned) the
/// executor refuses that draw, and the GPU route reads zeros (D3D12 leaves such addresses
/// undefined; docs/designs/d3d12-gpu-indirect.md).
#[test]
fn gpu_route_root_blocks_match_the_cpu_route() {
    let mut g = Rng(0x0d12_1d12_7e57_0001);
    let (mut unbound, mut cbvs, mut consts) = (0u32, 0u32, 0u32);
    for case in 0..20_000 {
        let counts = [1 + g.below(8) as u32, 1 + g.below(16) as u32];
        let rs = root_signature(counts);
        let layout = Layout::new(&rs);
        // the call's root arguments: each parameter at most once, in any order
        let mut params: Vec<u32> = (0..4).collect();
        for i in (1..params.len()).rev() {
            params.swap(i, g.below(i as u64 + 1) as usize);
        }
        params.truncate(g.below(5) as usize);
        let mut raws = Vec::new();
        let mut rec_bytes = 0;
        for &p in &params {
            if p % 2 == 0 {
                let count = counts[p as usize / 2];
                let num = 1 + g.below(u64::from(count)) as u32;
                let dest = g.below(u64::from(count - num + 1)) as u32;
                raws.push(RawArg {
                    ty: ty::CONSTANT,
                    a: p,
                    b: dest,
                    c: num,
                });
                rec_bytes += 4 * num;
            } else {
                raws.push(RawArg {
                    ty: ty::CONSTANT_BUFFER_VIEW,
                    a: p,
                    b: 0,
                    c: 0,
                });
                rec_bytes += 8;
            }
        }
        let (cmd, size, draw) = [
            (ty::DRAW, 16, true),
            (ty::DRAW_INDEXED, 20, true),
            (ty::DISPATCH, 12, false),
        ][g.below(3) as usize];
        raws.push(RawArg {
            ty: cmd,
            a: 0,
            b: 0,
            c: 0,
        });
        let stride = rec_bytes + size + 4 * g.below(4) as u32;
        let sig = Signature::new(stride, &raws, Some(&rs)).unwrap();
        let gs = gpu_signature(&sig, true).unwrap_or_else(|e| panic!("case {case}: {e:?}"));
        // the buffers: the replay's address space, and the executor's registered ranges
        let mut space: VaSpace<usize> = VaSpace::default();
        let mut reg = Registry::default();
        let mut bufs = Vec::new();
        for i in 0..g.below(4) {
            let len = 4 * (1 + g.below(400));
            let va = space.alloc(len, bufs.len()).unwrap();
            assert!(reg.insert(i as u32 + 1, va, len));
            bufs.push(Buffer {
                va,
                data: (0..len).map(|_| g.next() as u8).collect(),
                addr: (i + 1) << 40,
            });
        }
        let entries: Vec<VaEntry> = reg
            .iter()
            .map(|(va, len, id)| VaEntry {
                va,
                len,
                addr: bufs[id as usize - 1].addr,
            })
            .collect();
        let read = |a: u64| {
            bufs.iter()
                .find(|b| a >= b.addr && a - b.addr < b.data.len() as u64)
                .and_then(|b| word_at(&b.data, a - b.addr))
                .unwrap_or(0xdead_beef)
        };
        // the records, root CBV addresses drawn from every case the lookup has
        let n = 1 + g.below(4) as u32;
        let first = 4 * g.below(8) as u32;
        let mut args: Vec<u8> = (0..first + n * stride).map(|_| g.next() as u8).collect();
        for i in 0..n {
            for &(kind, at) in &sig.args {
                if !matches!(kind, vmmate_d3d12::indirect::ArgKind::Cbv { .. }) {
                    continue;
                }
                let va = match (g.below(6), bufs.is_empty()) {
                    (0, _) | (_, true) => g.next(),
                    (choice, false) => {
                        let b = &bufs[g.below(bufs.len() as u64) as usize];
                        let len = b.data.len() as u64;
                        b.va + match choice {
                            1 => g.below(len + 64),
                            2 => len,
                            3 => 256 * g.below(len / 256 + 1),
                            _ => 16 * g.below(len / 16 + 1),
                        }
                    }
                };
                let o = (first + i * stride + at) as usize;
                args[o..o + 8].copy_from_slice(&va.to_le_bytes());
            }
        }
        // the parameters' current constants (shorter than the count, or never set)
        let mut state: [Vec<u32>; 4] = Default::default();
        for p in [0, 2] {
            let have = g.below(u64::from(counts[p / 2]) + 2) as usize;
            state[p] = (0..have.min(counts[p / 2] as usize))
                .map(|_| g.next() as u32)
                .collect();
        }
        // GPU route: the producer's ops through the protocol, the fill's regions
        let runs = if draw {
            [true, true, false, false, false, false]
        } else {
            [false, false, false, false, false, true]
        };
        let ops = root_ops(&gs.roots, &layout, [None; 6], runs, |p| {
            state[p as usize].clone()
        })
        .unwrap_or_else(|e| panic!("case {case}: {e:?}"));
        let ops = crate::indirect12::gpucmd_ops(ops);
        let ops = gr::decode(&gr::encode(&ops)).unwrap();
        assert_eq!(
            gr::check(&ops, first, stride, n, gs.at + size, args.len() as u64),
            Ok(()),
            "case {case}"
        );
        let needs: Vec<u32> = ops
            .iter()
            .map(|_| [0, 16, 48, 256, 4 * g.below(1200) as u32][g.below(5) as usize])
            .collect();
        let blocks = gr::layout(&ops, &needs, n).unwrap();
        // CPU route: each record decoded and applied in order, as the replay runs it
        let mut cpu = state.clone();
        let mut cbv = [None::<u64>; 4];
        for i in 0..n {
            let start = (first + i * stride) as usize;
            let rec = &args[start..start + stride as usize];
            for d in decode(&sig, rec).unwrap() {
                match d {
                    Decoded::Constant {
                        param,
                        dest,
                        values,
                    } => {
                        let room = match &layout.params[param as usize].binding {
                            Binding::Constants { num, .. } => *num,
                            b => panic!("case {case}: {b:?}"),
                        };
                        assert!(apply_root_constants(
                            &mut cpu[param as usize],
                            room,
                            dest,
                            &values
                        ));
                    }
                    Decoded::Cbv { param, va } => cbv[param as usize] = Some(va),
                    _ => {}
                }
            }
            for (k, (root, op)) in gs.roots.iter().zip(&ops).enumerate() {
                let region = blocks.regions[k];
                let got = gr::fill_region(op, region.words, rec, &entries, read);
                let words = (needs[k].min(gr::MAX_NEED) / 4) as usize;
                assert!(
                    words <= got.len(),
                    "case {case}: the region holds what is read"
                );
                let want: Vec<u32> = match *root {
                    vmmate_d3d12::indirect::RootArg::Constants { param, .. } => {
                        consts += 1;
                        let cb =
                            root_constant_words(&cpu[param as usize], counts[param as usize / 2]);
                        (0..words)
                            .map(|w| cb.get(w).copied().unwrap_or(0))
                            .collect()
                    }
                    vmmate_d3d12::indirect::RootArg::Cbv { param, .. } => {
                        cbvs += 1;
                        let va = cbv[param as usize].unwrap();
                        let bound = space.lookup(va).and_then(|(&b, off)| {
                            let (f, nv) = root_cbv_window(off, bufs[b].data.len() as u64)?;
                            Some((b, u64::from(f) * 16, u64::from(nv) * 16))
                        });
                        match bound {
                            Some((b, off, len)) => (0..words as u64)
                                .map(|w| {
                                    if 4 * w + 4 <= len {
                                        word_at(&bufs[b].data, off + 4 * w).unwrap()
                                    } else {
                                        0
                                    }
                                })
                                .collect(),
                            None => {
                                unbound += 1;
                                vec![0; words]
                            }
                        }
                    }
                };
                assert_eq!(
                    got[..words],
                    want[..],
                    "case {case}, record {i}, op {k}: {op:?}"
                );
            }
        }
    }
    // every kind of argument and address was drawn
    assert!(
        consts > 10_000 && cbvs > 10_000 && unbound > 1_000,
        "{consts} {cbvs} {unbound}"
    );
}
