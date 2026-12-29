//! The submission side against a test consumer that advertises protocol 1.39 and
//! `hello_flags::D3D12_MTL4`: record → Close → `ListClosed` → `Execute12`, with the ring
//! records and the arena's Cmd12 bytes decoded as the executor will.

use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

use vmmate_d3d12::rootpack::{Packed, PackedRange};
use vmmate_d3d12::rootsig::StaticSampler;
use vmmate_gpucmd::cmd12::{self, Cmd12, Limits, Reader12};
use vmmate_gpucmd::{Any, Consumer, Ext, GpuHello, decode_any_record, encode_record, hello_flags};

use super::*;
use crate::d12native::Caps;

type Log = Arc<Mutex<Vec<Vec<u8>>>>;

/// A recorder whose consumer runs native lists, and the records it consumed.
fn harness() -> (Mutex<Recorder>, Log) {
    harness_with(hello_flags::D3D12_MTL4)
}

/// [`harness`] with these hello flags (`D3D12_MTL4` among them).
fn harness_with(flags: u32) -> (Mutex<Recorder>, Log) {
    let mut r = Recorder::new_host().expect("recorder");
    let (base, len) = r.ring_memory();
    // SAFETY: the ring outlives the kick hook (owned by the same recorder).
    let mut c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    c.advertise_minor(vmmate_gpucmd::MINOR_D3D12_MTL4);
    c.publish_hello(&GpuHello {
        apple_family: 7,
        flags,
        ..Default::default()
    });
    let log: Log = Arc::default();
    let l = log.clone();
    r.set_kick(Box::new(move || {
        loop {
            let (bytes, fence) = match c.next_any() {
                None => break,
                Some(rec) => {
                    let cmd = rec.expect("valid command");
                    let fence = match cmd {
                        Any::Core(vmmate_gpucmd::Cmd::Fence { value }) => Some(value),
                        _ => None,
                    };
                    (encode_record(&cmd), fence)
                }
            };
            l.lock().unwrap().push(bytes);
            if let Some(v) = fence {
                c.signal_fence(v);
            }
        }
    }));
    assert!(r.runs_d3d12_mtl4());
    (Mutex::new(r), log)
}

/// The native-list records the consumer saw so far (flushes first), as the executor reads
/// them: ListClosed with the draws its ranges hold, Execute12, AllocReset.
#[derive(Clone, Debug, PartialEq)]
enum Seen {
    Closed {
        list: u32,
        generation: u32,
        alloc: u32,
        n: u32,
        flags: u32,
        word: u64,
        draws: Vec<u32>,
        first_addr: u64,
        /// The other Cmd12 records, as debug text.
        others: Vec<String>,
    },
    Exec(Vec<(u32, u32)>),
    Reset {
        alloc: u32,
        epoch: u64,
        ack: u64,
    },
}

fn seen(rec: &Mutex<Recorder>, log: &Log) -> Vec<Seen> {
    rec.with(Recorder::flush);
    let mut out = Vec::new();
    for b in log.lock().unwrap().drain(..) {
        let Ok(Any::Ext(e)) = decode_any_record(&b) else {
            continue;
        };
        match e {
            Ext::ListClosed {
                list,
                generation,
                alloc,
                n_cmds,
                flags,
                word,
                device: _,
                ranges,
            } => {
                let mut draws = Vec::new();
                let mut first_addr = 0;
                let mut others = Vec::new();
                for g in ranges.iter() {
                    if first_addr == 0 {
                        first_addr = g.addr;
                    }
                    // SAFETY: the ranges are live arena pages (the test holds the allocator).
                    let mut rd = unsafe {
                        Reader12::from_raw(
                            g.addr as usize as *const u8,
                            g.len as usize,
                            Limits::ANY,
                        )
                    };
                    while let Some(c) = rd.next() {
                        match c.expect("valid Cmd12") {
                            Cmd12::Draw { first_vertex, .. } => draws.push(first_vertex),
                            other => others.push(format!("{other:?}")),
                        }
                    }
                }
                out.push(Seen::Closed {
                    list,
                    generation,
                    alloc,
                    n: n_cmds,
                    flags,
                    word,
                    draws,
                    first_addr,
                    others,
                });
            }
            Ext::Execute12 { lists, .. } => {
                out.push(Seen::Exec(
                    lists.iter().map(|l| (l.list, l.generation)).collect(),
                ));
            }
            Ext::AllocReset { alloc, epoch, ack } => out.push(Seen::Reset { alloc, epoch, ack }),
            _ => {}
        }
    }
    out
}

fn draws(v: &[u32]) -> impl FnOnce(&mut ListWriter<'_>) -> Result<Psos12, Cause> + '_ {
    draws_with(v, Vec::new())
}

/// [`draws`] naming the pipelines `psos`.
fn draws_with(
    v: &[u32],
    psos: Psos12,
) -> impl FnOnce(&mut ListWriter<'_>) -> Result<Psos12, Cause> + '_ {
    move |w| {
        v.iter().try_for_each(|&i| {
            w.push(&Cmd12::Draw {
                vertices: 3,
                instances: 1,
                first_vertex: i,
                first_instance: 0,
            })
        })?;
        Ok(psos)
    }
}

fn closed(s: &Seen) -> (u32, u32, Vec<u32>) {
    match s {
        Seen::Closed {
            list,
            generation,
            draws,
            ..
        } => (*list, *generation, draws.clone()),
        other => panic!("not a ListClosed: {other:?}"),
    }
}

#[test]
fn a_list_goes_from_close_to_execute12() {
    let (rec, log) = harness();
    let dev = Native12::new().trust_new(true);
    let alloc = Arc::new(Alloc12::new(7));
    let list = List12::new(9);
    let c = close(&dev, &alloc, &list, &rec, draws(&[1, 2, 3]))
        .unwrap()
        .unwrap();
    assert_eq!(c.records, 3);
    assert!(c.live().is_some());
    execute(&rec, &dev, 0, 0, Caps::default(), &[Some(&c)], |_| {
        panic!("nothing replays")
    });
    let s = seen(&rec, &log);
    assert_eq!(s.len(), 2, "{s:?}");
    assert!(matches!(
        &s[0],
        Seen::Closed { list: 9, generation: 0, alloc: 7, n: 3, draws, .. } if draws == &[1, 2, 3]
    ));
    assert_eq!(s[1], Seen::Exec(vec![(9, 0)]));
}

#[test]
fn mixed_executes_keep_submission_order() {
    let (rec, log) = harness();
    let dev = Native12::new().trust_new(true);
    let alloc = Arc::new(Alloc12::new(1));
    let lists12: Vec<List12> = (0..3).map(|i| List12::new(10 + i)).collect();
    let cs: Vec<Closed12> = lists12
        .iter()
        .zip(0u32..)
        .map(|(l, i)| close(&dev, &alloc, l, &rec, draws(&[i])).unwrap().unwrap())
        .collect();
    seen(&rec, &log);
    let lists = [Some(&cs[0]), None, None, Some(&cs[1]), Some(&cs[2]), None];
    let mut replayed = Vec::new();
    execute(&rec, &dev, 0, 0, Caps::default(), &lists, |r| {
        // a marker record where the replay's work lands in the stream
        rec.with(|x| x.alloc_reset(0xdead, r.start as u64 + 1, 0));
        replayed.push(r);
    });
    assert_eq!(replayed, [1..3, 5..6]);
    let marker = |at: u64| Seen::Reset {
        alloc: 0xdead,
        epoch: at,
        ack: 0,
    };
    assert_eq!(
        seen(&rec, &log),
        [
            Seen::Exec(vec![(10, 0)]),
            marker(2),
            Seen::Exec(vec![(11, 0), (12, 0)]),
            marker(6),
        ]
    );
}

#[test]
fn reexecution_and_list_reset_generations() {
    let (rec, log) = harness();
    let dev = Native12::new().trust_new(true);
    let alloc = Arc::new(Alloc12::new(1));
    let list = List12::new(4);
    let c = close(&dev, &alloc, &list, &rec, draws(&[5]))
        .unwrap()
        .unwrap();
    for _ in 0..2 {
        execute(&rec, &dev, 3, 0, Caps::default(), &[Some(&c)], |_| {
            panic!("native")
        });
    }
    assert_eq!(list.reset(), 1);
    let c2 = close(&dev, &alloc, &list, &rec, draws(&[6]))
        .unwrap()
        .unwrap();
    assert_eq!(c2.list.generation, 1);
    let s = seen(&rec, &log);
    assert_eq!(closed(&s[0]), (4, 0, vec![5]));
    assert_eq!(s[1], Seen::Exec(vec![(4, 0)]));
    assert_eq!(s[2], Seen::Exec(vec![(4, 0)]));
    assert_eq!(closed(&s[3]), (4, 1, vec![6]));
}

#[test]
fn a_list_reset_and_closed_again_before_its_execute_runs_replays() {
    let (rec, log) = harness();
    let dev = Native12::new().trust_new(true);
    let alloc = Arc::new(Alloc12::new(1));
    let list = List12::new(4);
    // ExecuteCommandLists queued the first close; the app records the list again meanwhile
    let first = close(&dev, &alloc, &list, &rec, draws(&[1]))
        .unwrap()
        .unwrap();
    list.reset();
    let second = close(&dev, &alloc, &list, &rec, draws(&[2]))
        .unwrap()
        .unwrap();
    let mut replayed = 0;
    execute(&rec, &dev, 0, 0, Caps::default(), &[Some(&first)], |_| {
        replayed += 1
    });
    assert_eq!(
        replayed, 1,
        "the queued execute replays the first recording"
    );
    execute(&rec, &dev, 0, 0, Caps::default(), &[Some(&second)], |_| {
        panic!("the new close runs")
    });
    let s = seen(&rec, &log);
    assert_eq!(s.len(), 3, "{s:?}");
    assert_eq!(s[2], Seen::Exec(vec![(4, 1)]));
}

#[test]
fn allocator_reset_stales_lists_and_reuses_pages_after_the_ack() {
    let (rec, log) = harness();
    let dev = Native12::with_budget(1, 4).trust_new(true);
    let alloc = Arc::new(Alloc12::new(3));
    let list = List12::new(8);
    let c = close(&dev, &alloc, &list, &rec, draws(&[1]))
        .unwrap()
        .unwrap();
    // Reset before the Execute: the arena's records are gone, the list replays
    alloc.reset(&dev, &rec);
    assert_eq!(c.live(), None);
    let mut replayed = 0;
    execute(&rec, &dev, 0, 0, Caps::default(), &[Some(&c)], |_| {
        replayed += 1
    });
    assert_eq!(replayed, 1);
    let s = seen(&rec, &log);
    let Seen::Closed { first_addr, .. } = s[0] else {
        panic!("{s:?}")
    };
    let Seen::Reset {
        alloc: 3,
        epoch,
        ack,
    } = s[1]
    else {
        panic!("{s:?}")
    };
    assert_eq!((s.len(), epoch), (2, 2));
    // the only page waits for the executor's acknowledgement of epoch 2
    list.reset();
    assert_eq!(
        close(&dev, &alloc, &list, &rec, draws(&[2])).err(),
        Some(Cause::Arena)
    );
    assert_eq!(dev.pages(), 1);
    ack_epoch(ack, epoch);
    alloc.reset(&dev, &rec);
    let c3 = close(&dev, &alloc, &list, &rec, draws(&[3]))
        .unwrap()
        .unwrap();
    assert!(c3.live().is_some());
    let s = seen(&rec, &log);
    assert!(
        matches!(&s[..], [Seen::Closed { first_addr: a, draws, .. }] if *a == first_addr && draws == &[3]),
        "{s:?}"
    );
}

/// What the executor does once nothing reads an allocator's older lists: it stores the epoch at
/// the AllocReset's ack address.
fn ack_epoch(ack: u64, epoch: u64) {
    // SAFETY: the address is the device's live ack slot (8-aligned, AckTable).
    unsafe { &*(ack as usize as *const AtomicU64) }
        .store(epoch, std::sync::atomic::Ordering::Release);
}

#[test]
fn released_allocators_send_their_reset_and_stale_their_lists() {
    let (rec, log) = harness();
    let dev = Native12::new().trust_new(true);
    let alloc = Arc::new(Alloc12::new(5));
    let list = List12::new(6);
    let c = close(&dev, &alloc, &list, &rec, draws(&[1]))
        .unwrap()
        .unwrap();
    alloc.release(&dev, &rec);
    assert_eq!((c.live(), alloc.epoch()), (None, 0));
    assert_eq!(
        close(&dev, &alloc, &list, &rec, draws(&[2])).err(),
        Some(Cause::Invalid)
    );
    let s = seen(&rec, &log);
    assert!(
        matches!(
            s[1],
            Seen::Reset {
                alloc: 5,
                epoch: 2,
                ..
            }
        ),
        "{s:?}"
    );
}

#[test]
fn a_released_allocators_pages_come_back_after_the_ack() {
    let (rec, log) = harness();
    let dev = Native12::with_budget(1, 1).trust_new(true);
    let a = Arc::new(Alloc12::new(5));
    let list = List12::new(6);
    close(&dev, &a, &list, &rec, draws(&[1])).unwrap().unwrap();
    a.release(&dev, &rec);
    let b = Arc::new(Alloc12::new(7));
    assert_eq!(
        close(&dev, &b, &list, &rec, draws(&[2])).err(),
        Some(Cause::Arena),
        "the page and the only ack slot wait for the executor"
    );
    let s = seen(&rec, &log);
    let Some(&Seen::Reset { epoch, ack, .. }) = s.last() else {
        panic!("{s:?}")
    };
    ack_epoch(ack, epoch);
    assert!(close(&dev, &b, &list, &rec, draws(&[3])).unwrap().is_some());
    assert_eq!(dev.pages(), 1);
}

#[test]
fn empty_lists_and_the_h4_latch_stay_on_the_replay() {
    let (rec, log) = harness();
    let dev = Native12::new().trust_new(true);
    let alloc = Arc::new(Alloc12::new(1));
    let list = List12::new(2);
    assert!(
        close(&dev, &alloc, &list, &rec, |_| Ok(Vec::new()))
            .unwrap()
            .is_none()
    );
    assert!(dev.dev.refuse().is_some());
    assert_eq!(
        close(&dev, &alloc, &list, &rec, draws(&[1])).err(),
        Some(Cause::Refused)
    );
    assert!(seen(&rec, &log).is_empty());
    // a failed write sends nothing either
    assert_eq!(
        close(
            &Native12::new().trust_new(true),
            &alloc,
            &list,
            &rec,
            |_| Err(Cause::MissingId)
        )
        .err(),
        Some(Cause::MissingId)
    );
    assert!(seen(&rec, &log).is_empty());
}

#[test]
fn nothing_goes_out_to_an_older_consumer() {
    let r = Recorder::new_host().expect("recorder");
    let (base, len) = r.ring_memory();
    // SAFETY: the ring outlives this view (only the minor word is written).
    let c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    c.advertise_minor(vmmate_gpucmd::MINOR_D3D12_MTL4 - 1);
    assert!(!r.runs_d3d12_mtl4());
    assert_eq!(Caps::of(r.flags12()), Caps::default());
    let rec = Mutex::new(r);
    let dev = Native12::new().trust_new(true);
    let alloc = Arc::new(Alloc12::new(1));
    let list = List12::new(2);
    assert_eq!(
        close(&dev, &alloc, &list, &rec, draws(&[1])).err(),
        Some(Cause::Arena)
    );
    // a list closed for a capable executor, executed on this one
    let (capable, _log) = harness();
    let c = close(&dev, &alloc, &list, &capable, draws(&[1]))
        .unwrap()
        .unwrap();
    let mut replayed = Vec::new();
    execute(&rec, &dev, 0, 0, Caps::default(), &[Some(&c), None], |r| {
        replayed.push(r)
    });
    assert_eq!(replayed, [0..1, 1..2], "a refused native run replays");
}

const S5_BITS: u32 = hello_flags::D3D12_MTL4_QUERIES
    | hello_flags::D3D12_MTL4_PREDICATION
    | hello_flags::D3D12_MTL4_SUSPEND
    | hello_flags::D3D12_MTL4_EARLY;

#[test]
fn the_s5_caps_follow_the_hello() {
    assert_eq!(
        harness().0.with(|r| Caps::of(r.flags12())),
        Some(Caps::default())
    );
    let all = harness_with(hello_flags::D3D12_MTL4 | S5_BITS)
        .0
        .with(|r| Caps::of(r.flags12()))
        .unwrap();
    assert!(all.queries && all.predication && all.suspend_resume && all.early_encode);
    let q = harness_with(hello_flags::D3D12_MTL4 | hello_flags::D3D12_MTL4_QUERIES)
        .0
        .with(|r| Caps::of(r.flags12()))
        .unwrap();
    assert_eq!(
        q,
        Caps {
            queries: true,
            ..Caps::default()
        }
    );
}

#[test]
fn queries_predicates_and_split_passes_reach_the_executor_as_written() {
    let (rec, log) = harness();
    let dev = Native12::new().trust_new(true);
    let alloc = Arc::new(Alloc12::new(1));
    let want = [
        Cmd12::BeginPass { flags: 1 | 2 },
        Cmd12::BeginQuery {
            heap: 5,
            kind: 1,
            index: 3,
        },
        Cmd12::EndQuery {
            heap: 5,
            kind: 1,
            index: 3,
        },
        Cmd12::EndQuery {
            heap: 6,
            kind: cmd12::QUERY_TIMESTAMP,
            index: 0,
        },
        Cmd12::EndPass,
        Cmd12::BeginPass { flags: 4 | 8 },
        Cmd12::EndPass,
        Cmd12::ResolveQuery {
            heap: 6,
            kind: cmd12::QUERY_TIMESTAMP,
            first: 0,
            count: 2,
            dst: 8,
            dst_offset: 16,
        },
        predicate12(Some((8, 24)), 1),
        predicate12(None, 7),
    ];
    assert_eq!(
        predicate12(None, 7),
        Cmd12::Predicate {
            buffer: 0,
            offset: 0,
            op: 0
        },
        "predication off names no buffer and a valid op"
    );
    close(&dev, &alloc, &List12::new(2), &rec, |w| {
        want.iter().try_for_each(|c| w.push(c)).map(|()| Vec::new())
    })
    .unwrap()
    .unwrap();
    let s = seen(&rec, &log);
    let [Seen::Closed { n, others, .. }] = &s[..] else {
        panic!("one ListClosed: {s:?}");
    };
    assert_eq!(*n, want.len() as u32);
    let want: Vec<String> = want.iter().map(|c| format!("{c:?}")).collect();
    assert_eq!(others, &want);
}

/// Counts the wakes of an asynchronous executor installed on `rec`.
fn async_wakes(rec: &Mutex<Recorder>) -> Arc<AtomicU32> {
    let n = Arc::new(AtomicU32::new(0));
    let k = n.clone();
    rec.with(|r| {
        r.set_async(crate::recorder::Async {
            kick: Box::new(move |_| {
                k.fetch_add(1, SeqCst);
            }),
            wait: Box::new(|fence, _| fence),
        })
    });
    n
}

#[test]
fn close_wakes_only_an_early_encoder_and_only_for_long_lists() {
    let long: Vec<u32> = (0..EARLY_MIN_CMDS).collect();
    let short: Vec<u32> = (1..EARLY_MIN_CMDS).collect();
    let dev = Native12::new().trust_new(true);
    let alloc = Arc::new(Alloc12::new(1));
    let state = |rec: &Mutex<Recorder>| {
        rec.with(|r| (r.kick_stats().sync, r.submitted_fence()))
            .unwrap()
    };
    // today's executors (no early-encode bit): no wake, however long the list
    let (rec, _log) =
        harness_with(hello_flags::D3D12_MTL4 | (S5_BITS & !hello_flags::D3D12_MTL4_EARLY));
    let wakes = async_wakes(&rec);
    let before = state(&rec);
    close(&dev, &alloc, &List12::new(2), &rec, draws(&long))
        .unwrap()
        .unwrap();
    assert_eq!(wakes.load(SeqCst), 0);
    assert_eq!(rec.with(|r| r.wake12()), Some(false));
    assert_eq!(state(&rec), before);
    // an early encoder: a list of EARLY_MIN_CMDS records wakes it once, a shorter one does not,
    // and a wake ends no pass and submits nothing
    let (rec, _log) = harness_with(hello_flags::D3D12_MTL4 | hello_flags::D3D12_MTL4_EARLY);
    let wakes = async_wakes(&rec);
    let before = state(&rec);
    close(&dev, &alloc, &List12::new(3), &rec, draws(&short))
        .unwrap()
        .unwrap();
    assert_eq!(wakes.load(SeqCst), 0);
    close(&dev, &alloc, &List12::new(4), &rec, draws(&long))
        .unwrap()
        .unwrap();
    assert_eq!(wakes.load(SeqCst), 1);
    assert_eq!(state(&rec), before);
    // a synchronous executor is never kicked from Close
    let (rec, _log) = harness_with(hello_flags::D3D12_MTL4 | hello_flags::D3D12_MTL4_EARLY);
    let before = state(&rec);
    close(&dev, &alloc, &List12::new(5), &rec, draws(&long))
        .unwrap()
        .unwrap();
    assert_eq!(rec.with(|r| r.wake12()), Some(false));
    assert_eq!(state(&rec), before);
}

#[test]
fn root_sig_records_pass_the_wire_rules() {
    let (rec, log) = harness();
    let p = RootPack {
        flags: 1,
        size: 24,
        params: vec![
            Packed {
                kind: PackedKind::Constants {
                    reg: 0,
                    space: 0,
                    num: 2,
                },
                offset: 0,
                bytes: 8,
                visibility: 0,
                stages: vmmate_d3d12::rootpack::STAGES_ALL,
            },
            Packed {
                kind: PackedKind::View {
                    kind: ViewKind::Cbv,
                    reg: 1,
                    space: 0,
                },
                offset: 8,
                bytes: 8,
                visibility: 5,
                stages: 1 << 5,
            },
            Packed {
                kind: PackedKind::Table { first: 0, count: 1 },
                offset: 16,
                bytes: 8,
                visibility: 0,
                stages: vmmate_d3d12::rootpack::STAGES_ALL,
            },
        ],
        ranges: vec![PackedRange {
            kind: RangeKind::Srv,
            base: 0,
            count: u32::MAX,
            space: 0,
            table_offset: 0,
            flags: 0,
        }],
        samplers: vec![StaticSampler {
            filter: 0x15,
            address: [1, 2, 3],
            mip_lod_bias: 0.5f32.to_bits(),
            max_anisotropy: 16,
            comparison: 4,
            border: 1,
            min_lod: 0,
            max_lod: f32::MAX.to_bits(),
            reg: 0,
            space: 0,
            visibility: 5,
            flags: 0,
        }],
    };
    let (params, ranges, samplers) = root_sig_records(&p).unwrap();
    let mut flagged = p.clone();
    flagged.samplers[0].flags = 1;
    assert!(
        root_sig_records(&flagged).is_none(),
        "sampler flags are not on the wire"
    );
    assert_eq!(
        (
            params[1].kind,
            params[2].kind,
            params[2].num,
            ranges[0].class
        ),
        (1, 4, 1, 0)
    );
    assert_eq!(samplers[0].mip_lod_bias, 0.5);
    assert_eq!(
        rec.with(|r| r.root_sig12(11, p.flags, p.size, &params, &ranges, &samplers)),
        Some(true)
    );
    // the decoder takes what the recorder sent
    rec.with(Recorder::flush);
    let n = log
        .lock()
        .unwrap()
        .iter()
        .filter(|b| {
            matches!(
                decode_any_record(b),
                Ok(Any::Ext(Ext::RootSig12 { id: 11, .. }))
            )
        })
        .count();
    assert_eq!(n, 1);
    // what the decoder refuses, the recorder does not send
    let mut bad = params.clone();
    bad[2].first = 1;
    assert_eq!(
        rec.with(|r| r.root_sig12(12, p.flags, p.size, &bad, &ranges, &samplers)),
        Some(false)
    );
    let mut bad = params;
    bad[1].offset = 20;
    assert_eq!(
        rec.with(|r| r.root_sig12(12, p.flags, p.size, &bad, &ranges, &samplers)),
        Some(false)
    );
}

#[test]
fn list_closed_ranges_follow_the_decoder() {
    use vmmate_gpucmd::cmd::ArenaRange;
    let (rec, _log) = harness();
    let ok = ArenaRange {
        addr: 0x1000,
        len: 64,
    };
    assert_eq!(
        rec.with(|r| r.list_closed(1, 0, 1, 1, 0, 0, 0, &[ok])),
        Some(true)
    );
    for bad in [
        ArenaRange {
            addr: 0x1000,
            len: 0,
        },
        ArenaRange {
            addr: 0x1002,
            len: 64,
        },
        ArenaRange {
            addr: 0x1000,
            len: 66,
        },
        ArenaRange {
            addr: 0x1000,
            len: 64 * 1024 + 4,
        },
        ArenaRange {
            addr: u64::MAX - 3,
            len: 8,
        },
    ] {
        assert_eq!(
            rec.with(|r| r.list_closed(1, 0, 1, 1, 0, 0, 0, &[bad])),
            Some(false),
            "{bad:?}"
        );
    }
}

// ---- replay fallback (c-fallback.md): checks, holds, lost closes, pipeline states ----

use vmmate_gpucmd::cmd::{list_flags, verdict};

/// The flags and verdict word of a ListClosed.
fn flags_word(s: &Seen) -> (u32, u64) {
    match s {
        Seen::Closed { flags, word, .. } => (*flags, *word),
        other => panic!("not a ListClosed: {other:?}"),
    }
}

/// What the executor stores for list `l`'s close at its current generation.
fn answer(l: &List12, word: u64, code: u8) {
    let v = verdict::list(l.id, l.generation(), code);
    // SAFETY: `word` is the live word the ListClosed named (the list keeps it).
    unsafe { (*(word as usize as *const AtomicU64)).store(v, SeqCst) };
}

#[test]
fn a_new_shape_is_checked_replays_until_it_passed_then_goes_native() {
    let (rec, log) = harness();
    let dev = Native12::new().trust_new(false);
    let alloc = Arc::new(Alloc12::new(7));
    let list = List12::new(9);
    let c = close(&dev, &alloc, &list, &rec, draws(&[1]))
        .unwrap()
        .unwrap();
    let (flags, word) = flags_word(&seen(&rec, &log)[0]);
    assert_eq!(flags, list_flags::CHECK);
    assert!(word != 0 && word.is_multiple_of(8));
    assert_eq!(c.why_not(), Some(Cause::Check));
    let mut replayed = 0;
    execute(&rec, &dev, 0, 0, Caps::default(), &[Some(&c)], |_| {
        replayed += 1
    });
    assert_eq!(replayed, 1, "no verdict yet: it replays");
    assert!(seen(&rec, &log).is_empty());
    answer(&list, word, verdict::CHECK_OK);
    execute(&rec, &dev, 0, 0, Caps::default(), &[Some(&c)], |_| {
        panic!("the check passed: native")
    });
    assert_eq!(seen(&rec, &log), [Seen::Exec(vec![(9, 0)])]);
    // re-recorded with other immediates: the same shape, native at its close
    list.reset();
    let c = close(&dev, &alloc, &list, &rec, draws(&[7]))
        .unwrap()
        .unwrap();
    assert_eq!(
        flags_word(&seen(&rec, &log)[0]),
        (0, word),
        "native, the same word"
    );
    execute(&rec, &dev, 0, 0, Caps::default(), &[Some(&c)], |_| {
        panic!("native")
    });
    assert_eq!(seen(&rec, &log), [Seen::Exec(vec![(9, 1)])]);
    // another structure is checked again
    list.reset();
    close(&dev, &alloc, &list, &rec, draws(&[1, 2]))
        .unwrap()
        .unwrap();
    assert_eq!(flags_word(&seen(&rec, &log)[0]).0, list_flags::CHECK);
}

#[test]
fn a_refused_shape_is_held_doubling_then_checked_again() {
    let (rec, log) = harness();
    let dev = Native12::new().trust_new(false);
    let alloc = Arc::new(Alloc12::new(7));
    let list = List12::new(9);
    close(&dev, &alloc, &list, &rec, draws(&[1]))
        .unwrap()
        .unwrap();
    let (_, word) = flags_word(&seen(&rec, &log)[0]);
    answer(&list, word, verdict::CHECK_FAIL);
    for hold in [HOLD_MIN, HOLD_MIN * 2] {
        for _ in 0..hold {
            list.reset();
            assert_eq!(
                close(&dev, &alloc, &list, &rec, draws(&[2])).err(),
                Some(Cause::Executor),
                "held"
            );
        }
        assert!(seen(&rec, &log).is_empty(), "nothing sent while held");
        list.reset();
        let c = close(&dev, &alloc, &list, &rec, draws(&[3]))
            .unwrap()
            .unwrap();
        assert_eq!(
            c.why_not(),
            Some(Cause::Check),
            "the hold ends with a check"
        );
        assert_eq!(flags_word(&seen(&rec, &log)[0]).0, list_flags::CHECK);
        answer(&list, word, verdict::CHECK_FAIL);
    }
    // a close of another shape is not held by it
    list.reset();
    close(&dev, &alloc, &list, &rec, draws(&[1, 2]))
        .unwrap()
        .unwrap();
    assert_eq!(flags_word(&seen(&rec, &log)[0]).0, list_flags::CHECK);
}

#[test]
fn the_device_word_turns_every_list_to_the_replay() {
    let (rec, log) = harness();
    let dev = Native12::new().trust_new(true);
    let alloc = Arc::new(Alloc12::new(7));
    let list = List12::new(9);
    let c = close(&dev, &alloc, &list, &rec, draws(&[1]))
        .unwrap()
        .unwrap();
    seen(&rec, &log);
    let off = dev.off_word();
    assert!(off != 0 && off.is_multiple_of(8));
    // SAFETY: the device word lives as long as `dev`.
    unsafe { (*(off as usize as *const AtomicU64)).store(verdict::DEVICE_OFF, SeqCst) };
    let mut replayed = Vec::new();
    execute(&rec, &dev, 0, 0, Caps::default(), &[Some(&c), None], |r| {
        replayed.push((r.start, r.end))
    });
    assert_eq!(replayed, [(0, 2)]);
    assert!(seen(&rec, &log).is_empty(), "no Execute12");
    list.reset();
    assert_eq!(
        close(&dev, &alloc, &list, &rec, draws(&[2])).err(),
        Some(Cause::Executor)
    );
    assert_eq!(dev.dev.off(), Some(Cause::Executor), "latched");
}

/// A compute queue's lists replay only on async lane 1 without the
/// executor's `D3D12_MTL4_LANES`; the lane decides, not the queue's type.
#[test]
fn a_compute_queue_replays_only_on_an_unordered_lane_1() {
    use vmmate_gpucmd::asyncq::{COMPUTE, LANE_EAGER};
    let (rec, log) = harness();
    let dev = Native12::new().trust_new(true);
    let alloc = Arc::new(Alloc12::new(7));
    let list = List12::new(9);
    let c = close(&dev, &alloc, &list, &rec, draws(&[1]))
        .unwrap()
        .unwrap();
    seen(&rec, &log);
    let lanes = Caps::default().on_lanes(true);
    for lane in [COMPUTE, COMPUTE | LANE_EAGER] {
        let mut replayed = Vec::new();
        execute(&rec, &dev, 2, lane, lanes, &[Some(&c)], |r| {
            replayed.push((r.start, r.end))
        });
        assert_eq!(replayed, [(0, 1)]);
        assert!(
            seen(&rec, &log).is_empty(),
            "no Execute12 on an async lane the executor does not order"
        );
    }
    execute(&rec, &dev, 2, 0, Caps::default(), &[Some(&c)], |_| {
        panic!("without lanes a compute queue is lane 0: native")
    });
    assert_eq!(seen(&rec, &log), [Seen::Exec(vec![(9, 0)])]);
    let lane1 = Caps {
        lane1: true,
        ..lanes
    };
    execute(&rec, &dev, 2, COMPUTE, lane1, &[Some(&c)], |_| {
        panic!("an executor that orders lane 1: native")
    });
    assert_eq!(seen(&rec, &log), [Seen::Exec(vec![(9, 0)])]);
    // the guard keys on the lane: a direct queue's lists on lane 0 whatever the caps
    execute(&rec, &dev, 0, 0, lanes, &[Some(&c)], |_| panic!("native"));
    assert_eq!(seen(&rec, &log), [Seen::Exec(vec![(9, 0)])]);
}

#[test]
fn a_close_the_executor_lost_replays_on_reexecution_and_holds_its_list() {
    let (rec, log) = harness();
    let dev = Native12::new().trust_new(true);
    let alloc = Arc::new(Alloc12::new(7));
    let list = List12::new(9);
    let c = close(&dev, &alloc, &list, &rec, draws(&[1]))
        .unwrap()
        .unwrap();
    let (_, word) = flags_word(&seen(&rec, &log)[0]);
    execute(&rec, &dev, 0, 0, Caps::default(), &[Some(&c)], |_| {
        panic!("native the first time")
    });
    answer(&list, word, verdict::FAILED);
    let mut replayed = Vec::new();
    execute(&rec, &dev, 0, 0, Caps::default(), &[Some(&c)], |r| {
        replayed.push((r.start, r.end))
    });
    assert_eq!(replayed, [(0, 1)], "the executor lost it: it replays");
    list.reset();
    assert_eq!(
        close(&dev, &alloc, &list, &rec, draws(&[2])).err(),
        Some(Cause::Executor)
    );
}

#[test]
fn a_list_whose_pipeline_is_not_ready_replays_in_its_place_in_the_run() {
    let (rec, log) = harness();
    let dev = Native12::new().trust_new(true);
    let alloc = Arc::new(Alloc12::new(1));
    let pso = dev.pso_word(40).expect("word");
    let lists12: Vec<List12> = (0..3).map(|i| List12::new(10 + i)).collect();
    let cs: Vec<Closed12> = lists12
        .iter()
        .zip(0u32..)
        .map(|(l, i)| {
            let psos = if i == 1 {
                vec![(40, pso.clone())]
            } else {
                Vec::new()
            };
            close(&dev, &alloc, l, &rec, draws_with(&[i], psos))
                .unwrap()
                .unwrap()
        })
        .collect();
    seen(&rec, &log);
    let lists = [Some(&cs[0]), Some(&cs[1]), Some(&cs[2])];
    let run = |rec: &Mutex<Recorder>| {
        let mut replayed = Vec::new();
        execute(rec, &dev, 0, 0, Caps::default(), &lists, |r| {
            rec.with(|x| x.alloc_reset(0xdead, r.start as u64 + 1, 0));
            replayed.push((r.start, r.end));
        });
        replayed
    };
    // building: L11 replays between L10's and L12's Execute12
    assert_eq!(run(&rec), [(1, 2)]);
    let marker = Seen::Reset {
        alloc: 0xdead,
        epoch: 2,
        ack: 0,
    };
    assert_eq!(
        seen(&rec, &log),
        [
            Seen::Exec(vec![(10, 0)]),
            marker.clone(),
            Seen::Exec(vec![(12, 0)])
        ]
    );
    // another pipeline's state (a reused word) is not this one's
    pso.store(verdict::pso(41, verdict::PSO_READY));
    assert_eq!(run(&rec), [(1, 2)]);
    seen(&rec, &log);
    pso.store(verdict::pso(40, verdict::PSO_REFUSED));
    assert_eq!(run(&rec), [(1, 2)], "refused: replays");
    seen(&rec, &log);
    pso.store(verdict::pso(40, verdict::PSO_READY));
    assert!(run(&rec).is_empty());
    assert_eq!(
        seen(&rec, &log),
        [Seen::Exec(vec![(10, 0), (11, 0), (12, 0)])],
        "one Execute12 once ready"
    );
}

#[test]
fn list_words_come_back_after_a_sealed_reset_is_acked_and_pipeline_words_once_final() {
    let words = Words::new();
    let acks = AckTable::new(2);
    let slot = acks.take().expect("slot");
    let a = words.take(&acks).expect("word");
    a.store(5);
    let addr = a.addr();
    drop(a);
    let keep: Vec<_> = (0..2000)
        .map(|_| words.take(&acks).expect("word"))
        .collect();
    assert!(keep.iter().all(|w| w.addr() != addr), "dropped, not sealed");
    words.seal(slot, 3);
    acks.ack(slot, 2);
    let more: Vec<_> = (0..1100)
        .map(|_| words.take(&acks).expect("word"))
        .collect();
    assert!(
        more.iter().all(|w| w.addr() != addr),
        "sealed, not acknowledged"
    );
    acks.ack(slot, 3);
    let again = (0..2048)
        .map(|_| words.take(&acks).expect("word"))
        .find(|w| w.addr() == addr)
        .expect("reused once acknowledged");
    assert_eq!(again.load(), 0, "reset");
    let mut addrs: Vec<u64> = keep.iter().chain(&more).map(|w| w.addr()).collect();
    addrs.sort_unstable();
    addrs.dedup();
    assert_eq!(addrs.len(), 3100);
    assert!(addrs.iter().all(|a| a.is_multiple_of(8)));
    let p = words.take_pso(&acks, 3).expect("word");
    let pa = p.addr();
    p.store(verdict::pso(3, verdict::PSO_READY));
    drop(p);
    let q = words.take_pso(&acks, 4).expect("word");
    assert_eq!(q.addr(), pa, "final at its drop: reused at once");
    drop(q);
    assert!(
        (0..64).all(|_| words.take(&acks).expect("word").addr() != pa),
        "pending at its drop: never reused"
    );
}

/// A store the executor makes after the device went (a record still in its
/// ring) lands in live memory: the words and ack slots are leaked at the drop, not freed.
#[test]
fn a_dropped_device_leaves_its_words_to_late_executor_stores() {
    let n = Native12::new();
    let words = Arc::downgrade(&n.words);
    let off = n.off_word();
    assert_ne!(off, 0, "the device word");
    drop(n);
    let w = words
        .upgrade()
        .expect("the words outlive the device that took them");
    // SAFETY: the device word lies in a chunk of `w`, which is alive (the assertion above).
    unsafe { &*(off as *const AtomicU64) }.store(verdict::DEVICE_OFF, SeqCst);
    drop(w);
}

/// A held close leaves no records in its allocator's arena.
#[test]
fn a_held_close_takes_its_records_back() {
    let (rec, log) = harness();
    let dev = Native12::new().trust_new(false);
    let alloc = Arc::new(Alloc12::new(7));
    let list = List12::new(9);
    close(&dev, &alloc, &list, &rec, draws(&[1]))
        .unwrap()
        .unwrap();
    let (_, word) = flags_word(&seen(&rec, &log)[0]);
    answer(&list, word, verdict::CHECK_FAIL);
    let fill = || lock(&alloc.arena).as_ref().unwrap().fill();
    let before = fill();
    for _ in 0..HOLD_MIN {
        list.reset();
        assert_eq!(
            close(&dev, &alloc, &list, &rec, draws(&[2])).err(),
            Some(Cause::Executor),
            "held"
        );
        assert_eq!(fill(), before, "nothing written stays");
    }
}

/// A pipeline's word dropped before its state was final is reused once the
/// executor stored the terminal state (at the pipeline's Destroy), never before.
#[test]
fn a_dropped_pipeline_word_comes_back_after_its_terminal_state() {
    let dev = Native12::new();
    let w = dev.pso_word(7).unwrap();
    let addr = w.addr();
    drop(w);
    let mut held = Vec::new();
    for i in 0..3 * 1024 {
        let w = dev.pso_word(100 + i).unwrap();
        assert_ne!(w.addr(), addr, "reused before its state was final");
        held.push(w);
    }
    // SAFETY: the word lives as long as `dev` (chunks never go away).
    unsafe {
        (*(addr as usize as *const AtomicU64)).store(verdict::pso(7, verdict::PSO_REFUSED), SeqCst)
    };
    let back = (0..2 * 1024).any(|i| {
        let w = dev.pso_word(10_000 + i).unwrap();
        let hit = w.addr() == addr;
        held.push(w);
        hit
    });
    assert!(back, "the word comes back once final");
}

/// A list that cannot go native inside a chain (a pass suspended in one list
/// and resumed in the next) sends the whole chain to the replay, never splitting it between an
/// `Execute12` and the replay; the lists after the chain still go native.
#[test]
fn a_chain_with_a_list_not_live_replays_whole() {
    let (rec, log) = harness();
    let dev = Native12::new().trust_new(true);
    let alloc = Arc::new(Alloc12::new(1));
    let pso = dev.pso_word(40).expect("word");
    let lists12: Vec<List12> = (0..4).map(|i| List12::new(10 + i)).collect();
    let pass = |flags: u32| {
        move |w: &mut ListWriter<'_>| {
            w.push(&Cmd12::BeginPass { flags })?;
            w.push(&Cmd12::EndPass)?;
            Ok(Vec::new())
        }
    };
    let a = close(&dev, &alloc, &lists12[0], &rec, pass(2))
        .unwrap()
        .unwrap();
    let b = close(
        &dev,
        &alloc,
        &lists12[1],
        &rec,
        draws_with(&[1], vec![(40, pso.clone())]),
    )
    .unwrap()
    .unwrap();
    let c = close(&dev, &alloc, &lists12[2], &rec, pass(4))
        .unwrap()
        .unwrap();
    let d = close(&dev, &alloc, &lists12[3], &rec, draws(&[3]))
        .unwrap()
        .unwrap();
    assert!((a.suspends, a.resumes, c.suspends, c.resumes) == (true, false, false, true));
    assert!(!b.suspends && !b.resumes && !d.suspends && !d.resumes);
    seen(&rec, &log);
    let run = |lists: &[Option<&Closed12>]| {
        let mut replayed = Vec::new();
        execute(&rec, &dev, 0, 0, Caps::default(), lists, |r| {
            replayed.push((r.start, r.end))
        });
        (replayed, seen(&rec, &log))
    };
    let all = [Some(&a), Some(&b), Some(&c), Some(&d)];
    assert_eq!(
        run(&all),
        (vec![(0, 3)], vec![Seen::Exec(vec![(13, 0)])]),
        "B's pipeline is building: A, B and C replay together"
    );
    assert_eq!(
        run(&[Some(&a), None, Some(&c), Some(&d)]),
        (vec![(0, 3)], vec![Seen::Exec(vec![(13, 0)])]),
        "B replays: so do A and C"
    );
    assert_eq!(
        run(&[Some(&d), Some(&a), None]),
        (vec![(1, 3)], vec![Seen::Exec(vec![(13, 0)])]),
        "a suspending list before a replayed one replays with it"
    );
    assert_eq!(
        run(&[None, Some(&c), Some(&d)]),
        (vec![(0, 2)], vec![Seen::Exec(vec![(13, 0)])]),
        "a resuming list after a replayed one replays with it"
    );
    pso.store(verdict::pso(40, verdict::PSO_READY));
    assert_eq!(
        run(&all),
        (
            vec![],
            vec![Seen::Exec(vec![(10, 0), (11, 0), (12, 0), (13, 0)])]
        ),
        "every list live: one Execute12"
    );
}

/// A chain goes into one executor job, so one whose timestamps add up
/// past the job's counter heap (`cmd12::STAMPS_PER_JOB`) replays whole instead of being lost;
/// a chain that fits goes native.
#[test]
fn a_chain_past_one_jobs_timestamps_replays() {
    let (rec, log) = harness();
    let dev = Native12::new().trust_new(true);
    let alloc = Arc::new(Alloc12::new(1));
    let lists12: Vec<List12> = (0..4).map(|i| List12::new(10 + i)).collect();
    let pass = |flags: u32, stamps: u32| {
        move |w: &mut ListWriter<'_>| {
            w.push(&Cmd12::BeginPass { flags })?;
            w.push(&Cmd12::EndPass)?;
            for index in 0..stamps {
                w.push(&Cmd12::EndQuery {
                    heap: 6,
                    kind: cmd12::QUERY_TIMESTAMP,
                    index,
                })?;
            }
            Ok(Vec::new())
        }
    };
    let half = cmd12::STAMPS_PER_JOB / 2;
    let closes = [(2, half), (4, half + 1), (2, half), (4, half)];
    let cs: Vec<Closed12> = lists12
        .iter()
        .zip(closes)
        .map(|(l, (flags, n))| {
            close(&dev, &alloc, l, &rec, pass(flags, n))
                .unwrap()
                .unwrap()
        })
        .collect();
    assert_eq!(
        cs.iter().map(|c| c.stamps).collect::<Vec<_>>(),
        [half, half + 1, half, half]
    );
    seen(&rec, &log);
    let mut replayed = Vec::new();
    let lists: Vec<Option<&Closed12>> = cs.iter().map(Some).collect();
    execute(&rec, &dev, 0, 0, Caps::default(), &lists, |r| {
        replayed.push((r.start, r.end))
    });
    assert_eq!(replayed, [(0, 2)], "the first chain has one stamp too many");
    assert_eq!(seen(&rec, &log), [Seen::Exec(vec![(12, 0), (13, 0)])]);
}
