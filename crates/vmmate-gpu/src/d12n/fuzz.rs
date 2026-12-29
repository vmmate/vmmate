//! The encode-ahead oracle for fuzzing (M9; `fuzz/fuzz_targets/cmd12_ahead.rs`, and crate tests):
//! arbitrary bytes as the Cmd12 arenas of up to four lists, closed and executed in an order the
//! input picks, once without workers and once with them, on a dry-run encoder (`check::Null12`,
//! no Metal call). Every producer word, every counter but the encode-ahead ones and every group
//! serial must be the same: a worker can only ever save the executor work, never change it.

use std::collections::BTreeMap;
use std::sync::Arc;

use vmmate_gpucmd::cmd::{ArenaRange, ListRef, RootParam12};

use super::ahead::Ahead12;
use super::barrier::BarrierMode;
use super::check::{Null12, NullPages};
use super::enc::{Backend12, Raster};
use super::host::{Ack12, Counters12, Encode12, FbQueue, Native12, Resid12, Submit12, Wait12};
use super::list::NoHooks;
use super::reg::{Buf12, GfxPso12, Obj12};
use super::root::RecordPages;

pub(crate) struct FuzzB;

impl Backend12 for FuzzB {
    type Buffer = ();
    type Texture = ();
    type RenderPso = ();
    type ComputePso = ();
    type DepthStencil = ();
    type CounterHeap = ();
}

type Job = (Null12<FuzzB>, RecordPages<NullPages>);

fn job() -> Job {
    (Null12::with_stamps(64), RecordPages::new(NullPages::new()))
}

#[derive(Default)]
struct Sub {
    serial: u64,
    ev: Vec<String>,
}

impl Submit12 for Sub {
    type B = FuzzB;
    type Job = Job;
    type Mark = ();

    fn commit_classic(&mut self) -> u64 {
        self.serial
    }
    fn next_serial(&mut self) -> u64 {
        self.serial += 1;
        self.serial
    }
    fn open_job(&mut self) -> Result<Job, String> {
        Ok(job())
    }
    fn encode<F: Encode12<FuzzB>>(&mut self, job: &mut Job, f: &mut F) -> F::Out {
        f.run(&mut job.0, &mut job.1)
    }
    fn job_mark(&self, _: &Job) {}
    fn job_failed_since(&self, _: &Job, _: ()) -> bool {
        false
    }
    fn job_discard(&mut self, _: &mut Job, _: ()) -> bool {
        true
    }
    fn drop_job(&mut self, _: Job) {}
    fn job_used(&self, _: &Job) -> bool {
        true
    }
    fn start_waits(&mut self) {}
    fn wait(&mut self, _: Wait12) -> bool {
        true
    }
    fn commit_group(&mut self, _: Vec<Job>, serial: u64, _: &FbQueue) -> Result<(), String> {
        self.ev.push(format!("commit {serial}"));
        Ok(())
    }
    fn signal(&mut self, serial: u64) {
        self.ev.push(format!("signal {serial}"));
    }
    fn residency(&mut self, _: Resid12<'_, FuzzB>, _: bool) {}
    fn residency_commit(&mut self) {}
    fn retired(&mut self, _: u64) {}
}

struct Ahead;

impl Ahead12 for Ahead {
    type B = FuzzB;
    type Job = Job;
    type Local = ();
    fn local(&self) -> Result<(), String> {
        Ok(())
    }
    fn open_job(&self, _: bool) -> Result<Job, String> {
        Ok(job())
    }
    fn encode<F: Encode12<FuzzB>>(&self, _: &mut (), job: &mut Job, f: &mut F) -> F::Out {
        f.run(&mut job.0, &mut job.1)
    }
    fn job_failed(&self, _: &Job) -> bool {
        false
    }
    fn drop_job(&self, _: Job) {}
}

#[derive(Default)]
struct Words(BTreeMap<u64, u64>);

impl Ack12 for Words {
    fn store(&mut self, addr: u64, value: u64) {
        self.0.insert(addr, value);
    }
}

const SIG: u32 = 1;
const PSO: u32 = 2;
const BUF: u32 = 3;

/// What one run left (see the module docs).
#[derive(Debug, PartialEq)]
struct Seen {
    words: BTreeMap<u64, u64>,
    counters: Counters12,
    ev: Vec<String>,
}

fn run(arenas: &[Vec<u32>], order: &[(u32, u32)], workers: usize) -> Seen {
    let mut sub = Sub::default();
    let dummy = Buf12 {
        buf: (),
        addr: 0xd000_0000,
        len: 64 << 10,
    };
    let mut n = Native12::new(&mut sub, dummy, BarrierMode::Full);
    let p = RootParam12 {
        kind: 0,
        visibility: 0,
        offset: 0,
        reg: 0,
        space: 0,
        first: 0,
        num: 2,
    };
    let _ = n.root_sig12(SIG, 0, 8, &[p], &[], &[]);
    n.insert(
        &mut sub,
        PSO,
        Obj12::Gfx(GfxPso12 {
            pso: (),
            ds: None,
            raster: Raster::default(),
            root_sig: SIG,
            mesh: None,
            tess: false,
            samplers: Default::default(),
        }),
    );
    n.insert(
        &mut sub,
        BUF,
        Obj12::Buffer(Buf12 {
            buf: (),
            addr: 0x1000_0000,
            len: 0x10000,
        }),
    );
    let _ = n.va12(0x5_0000_0000, 0x10000, BUF, 0);
    if workers > 0 {
        n.ahead_min = 0;
        n.start_workers(Arc::new(Ahead), workers).expect("workers");
    }
    let mut w = Words::default();
    for (i, a) in arenas.iter().enumerate() {
        let g = ArenaRange {
            addr: a.as_ptr().expose_provenance() as u64,
            len: (a.len() * 4) as u32,
        };
        let list = 100 + i as u32;
        // SAFETY: `arenas` outlives `n`, which is dropped (its workers joined) below.
        let _ = unsafe {
            n.list_closed(
                list,
                1,
                50 + (i as u32 & 1),
                64,
                0,
                u64::from(list) * 8,
                0x20_0000,
                [g],
                &mut w,
            )
        };
    }
    for chunk in order.chunks(3) {
        assert!(n.settle_ahead(), "workers did not finish");
        let refs: Vec<ListRef> = chunk
            .iter()
            .map(|&(list, generation)| ListRef { list, generation })
            .collect();
        // SAFETY: as for list_closed.
        let _ = unsafe { n.execute12(&mut sub, &mut NoHooks, &mut w, 0, refs) };
    }
    let mut c = n.counters().clone();
    (
        c.early,
        c.stolen,
        c.reencode,
        c.wasted,
        c.exec_wait_us,
        c.deferred_acks,
        c.ahead_paused,
        c.ahead_full,
    ) = (0, 0, 0, 0, 0, 0, 0, 0);
    drop(n);
    Seen {
        words: w.0,
        counters: c,
        ev: sub.ev,
    }
}

/// The fuzz entry: byte 0 = lists (1..=4), bytes 1..9 = the Execute12 order (list index and
/// generation), the rest split evenly into the lists' 4-aligned arenas.
pub(crate) fn ahead_twin(data: &[u8]) {
    let Some((&head, rest)) = data.split_first() else {
        return;
    };
    let lists = usize::from(head % 4) + 1;
    let (order, body) = rest.split_at(rest.len().min(8));
    let order: Vec<(u32, u32)> = order
        .iter()
        .map(|&b| (100 + u32::from(b) % lists as u32, 1 + u32::from(b >> 7)))
        .collect();
    let per = body.len().div_ceil(lists).next_multiple_of(4).max(4);
    let arenas: Vec<Vec<u32>> = (0..lists)
        .map(|i| {
            let s = body
                .get(i * per..((i + 1) * per).min(body.len()))
                .unwrap_or(&[]);
            s.chunks(4)
                .map(|c| {
                    let mut b = [0u8; 4];
                    b[..c.len()].copy_from_slice(c);
                    u32::from_le_bytes(b)
                })
                .collect()
        })
        .collect();
    let zero = run(&arenas, &order, 0);
    let two = run(&arenas, &order, 2);
    assert_eq!(zero, two, "WORKERS=0 vs 2");
}

#[cfg(test)]
mod tests {
    use vmmate_gpucmd::cmd12::{self, Bind, Cmd12, Viewport};
    use vmmate_gpucmd::wire::List;

    fn bytes(cmds: &[Cmd12]) -> Vec<u8> {
        let mut b = Vec::new();
        let mut w = cmd12::Writer::new(&mut b);
        for c in cmds {
            w.push(c).expect("record");
        }
        b
    }

    #[test]
    fn the_oracle_agrees_on_decodable_and_garbage_input() {
        let list = bytes(&[
            Cmd12::SetRootSig {
                bind: Bind::Graphics,
                sig: super::SIG,
            },
            Cmd12::SetPso { pso: super::PSO },
            Cmd12::Topology(4),
            Cmd12::Viewports(List::Slice(&[Viewport {
                x: 0.0,
                y: 0.0,
                width: 64.0,
                height: 32.0,
                min_depth: 0.0,
                max_depth: 1.0,
            }])),
            Cmd12::Draw {
                vertices: 3,
                instances: 1,
                first_vertex: 0,
                first_instance: 0,
            },
        ]);
        for lists in 0u8..4 {
            let mut d = vec![lists, 0, 1, 0x80, 2, 1, 0, 3, 3];
            for _ in 0..=lists {
                d.extend(&list);
            }
            super::ahead_twin(&d);
        }
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..64 {
            let d: Vec<u8> = (0..200)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect();
            super::ahead_twin(&d);
        }
    }
}
