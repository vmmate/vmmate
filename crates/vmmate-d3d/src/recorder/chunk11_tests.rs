//! D3D11 mode of chunk recorders (docs/designs/d3d11-deferred-par.md): deferred lists recorded
//! into chunks ahead of time (before the device writes the constants they read), then spliced
//! in spans with the device's work between them (markers and cuts), give the effects of the
//! same calls recorded on the device at execution.

use super::*;
use crate::recorder::chunk::Write11;

/// A deferred list's calls, in record order.
#[derive(Clone, Debug)]
enum Ev {
    /// Render target `k` and the triangle's bindings.
    Target(usize),
    Clear(usize, [f32; 4]),
    /// The inline constant buffer bound to the vertex and compute stages (no write).
    BindCb,
    /// A whole write of the inline buffer by the list (the chunk's own).
    OwnWrite(u8),
    /// A deferred write of the inline buffer done by the device at the splice: 16 bytes at
    /// 32 (a marker; the chunk's later sends are patched).
    DevWrite(u8),
    /// A step at a cut: the device uploads 100 bytes to buffer 0 there.
    Step(u8),
    Draw(u32),
    Dispatch(u32),
    Srv(u32, bool),
}

fn call(r: &mut Recorder, o: &Objs, e: &Ev) {
    match *e {
        Ev::Target(k) => {
            r.set_render_targets(&[o.rt[k]], None);
            bind_triangle(r, &o.s);
        }
        Ev::Clear(k, c) => r.clear_render_target(o.rt[k].view, c),
        Ev::BindCb => {
            r.set_constant_buffers(ShaderStage::Vertex, 0, &[o.cb]);
            r.set_constant_buffers(ShaderStage::Compute, 0, &[o.cb]);
        }
        Ev::OwnWrite(v) => r.update_buffer(o.cb, 0, &[v; 256]),
        Ev::DevWrite(v) => r.update_buffer(o.cb, 32, &[v; 16]),
        Ev::Step(v) => {
            // (at a cut: after the list's pending clears, as in the splice)
            r.order_after_clears();
            r.update_buffer(o.bufs[0], 0, &pattern(100, v))
        }
        Ev::Draw(n) => r.draw(3 * n, 1, 0, 0),
        Ev::Dispatch(x) => {
            r.set_shader(ShaderStage::Compute, o.cs);
            r.dispatch(x, 1, 1);
        }
        Ev::Srv(slot, on) => {
            r.set_shader_resources(ShaderStage::Pixel, slot, &[if on { o.srv } else { 0 }])
        }
    }
}

/// The immediate context's own write of the inline buffer before executing list `i` (its
/// per-frame constants).
fn frame_consts(r: &mut Recorder, o: &Objs, v: u8) {
    r.update_buffer(o.cb, 0, &[v; 256]);
}

/// The reference: each list's calls recorded on the device at execution, after that frame's
/// constants; every list starts cleared (D3D11's ExecuteCommandList).
fn serial11(lists: &[(u8, Vec<Ev>)], times: usize) -> Vec<String> {
    let (mut r, log) = recorder();
    let o = objects(&mut r);
    settle(&mut r, &log);
    for _ in 0..times {
        for (pre, l) in lists {
            frame_consts(&mut r, &o, *pre);
            r.clear_state();
            for e in l {
                call(&mut r, &o, e);
            }
        }
    }
    r.flush();
    effects(&take(&log))
}

/// A recorded list: its chunk and the steps (byte, call) the device makes at the splice.
struct Recorded {
    out: ChunkOut,
    steps: Vec<(usize, Ev)>,
}

fn record11(
    cfg: &crate::recorder::chunk::Cfg,
    o: &Objs,
    l: &[Ev],
) -> Result<Recorded, &'static str> {
    let mut c = Recorder::new_chunk(cfg, None).expect("chunk recorder");
    c.clear_state();
    let mut steps = Vec::new();
    for e in l {
        match e {
            Ev::DevWrite(v) => {
                let parts = [(32u32, Box::from([*v; 16]))];
                match c.chunk_write11(o.cb, None, &parts) {
                    Write11::Device => steps.push((c.chunk_mark(), e.clone())),
                    w => assert_eq!(w, Write11::Own),
                }
            }
            Ev::Step(_) => steps.push((c.chunk_cut(), e.clone())),
            Ev::OwnWrite(v) => {
                let b = [*v; 256];
                assert_eq!(c.chunk_write11(o.cb, Some(&b), &[]), Write11::Own);
            }
            _ => call(&mut c, o, e),
        }
    }
    Ok(Recorded {
        out: c.finish_chunk()?,
        steps,
    })
}

fn splice11(d: &mut Recorder, o: &Objs, l: &Recorded) {
    d.splice_begin();
    let mut from = 0;
    for (at, e) in &l.steps {
        d.splice_span(&l.out, from, *at);
        call(d, o, e);
        from = *at;
    }
    d.splice_span(&l.out, from, l.out.bytes());
    d.splice_end(&l.out);
}

/// Every list recorded into a chunk before the first frame (from `threads` threads), then each
/// executed `times` times: that frame's constants on the device, then the splice.
fn parallel11(lists: &[(u8, Vec<Ev>)], times: usize, threads: usize) -> Vec<String> {
    let (dev, log, o) = device();
    let cfg = Recorder::chunk_cfg11(&dev).expect("cfg");
    let o = Arc::new(o);
    let lists = Arc::new(lists.to_vec());
    let recorded: Vec<Recorded> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..threads.max(1))
            .map(|t| {
                let (cfg, o, lists) = (cfg.clone(), o.clone(), lists.clone());
                s.spawn(move || {
                    (0..lists.len())
                        .filter(|i| i % threads.max(1) == t)
                        .map(|i| (i, record11(&cfg, &o, &lists[i].1).expect("not spoiled")))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut all: Vec<(usize, Recorded)> = hs
            .into_iter()
            .flat_map(|h| h.join().expect("recorder thread"))
            .collect();
        all.sort_by_key(|(i, _)| *i);
        all.into_iter().map(|(_, r)| r).collect()
    });
    for _ in 0..times {
        for (i, l) in recorded.iter().enumerate() {
            let mut d = dev.lock().unwrap();
            frame_consts(&mut d, &o, lists[i].0);
            splice11(&mut d, &o, l);
        }
    }
    dev.lock().unwrap().flush();
    effects(&take(&log))
}

fn lists_b() -> Vec<(u8, Vec<Ev>)> {
    use Ev::*;
    vec![
        // reads the frame's constants, then a deferred map of them, then its own write
        (
            1,
            vec![
                Target(0),
                BindCb,
                Draw(1),
                DevWrite(9),
                Draw(2),
                Dispatch(2),
                OwnWrite(4),
                Draw(1),
                Clear(1, [0.0, 1.0, 0.0, 1.0]),
            ],
        ),
        // a cut with a device upload, constants never written by the list
        (
            2,
            vec![
                Target(1),
                Clear(1, [1.0, 0.0, 0.0, 1.0]),
                BindCb,
                Srv(2, true),
                Draw(1),
                Step(7),
                Draw(3),
                Dispatch(1),
            ],
        ),
        // its own write first: the frame's constants never reach it
        (
            3,
            vec![
                OwnWrite(5),
                Target(0),
                BindCb,
                Draw(2),
                DevWrite(6),
                Dispatch(3),
            ],
        ),
    ]
}

#[test]
fn d3d11_chunks_read_the_constants_at_execution() {
    let lists = lists_b();
    let want = serial11(&lists, 1);
    assert!(want.iter().filter(|e| e.starts_with("Core(Draw")).count() >= 6);
    assert_eq!(parallel11(&lists, 1, 1), want);
}

#[test]
fn d3d11_chunks_recorded_on_threads_executed_twice() {
    let lists = lists_b();
    let want = serial11(&lists, 2);
    assert_eq!(parallel11(&lists, 2, 3), want);
}

#[test]
fn d3d12_chunks_still_spoil_on_constants_they_did_not_write() {
    let (dev, _log, o) = device();
    let cfg = Recorder::chunk_cfg(&dev).expect("cfg");
    let mut c = Recorder::new_chunk(&cfg, None).expect("chunk recorder");
    c.clear_state();
    for e in [Ev::Target(0), Ev::BindCb, Ev::Draw(1)] {
        call(&mut c, &o, &e);
    }
    assert_eq!(
        c.chunk_write11(o.cb, None, &[]),
        Write11::NotInline,
        "no D3D11 chunk"
    );
    assert!(c.finish_chunk().is_err());
    let d11 = Recorder::chunk_cfg11(&dev).expect("cfg");
    let mut c = Recorder::new_chunk(&d11, None).expect("chunk recorder");
    c.clear_state();
    for e in [Ev::Target(0), Ev::BindCb, Ev::Draw(1)] {
        call(&mut c, &o, &e);
    }
    let out = c.finish_chunk().expect("patched, not spoiled");
    assert_eq!(out.patches(), 1, "the draw's vertex stage (no dispatch)");
}

#[test]
fn d3d11_partial_write_of_unknown_constants_spoils() {
    let (dev, _log, o) = device();
    let cfg = Recorder::chunk_cfg11(&dev).expect("cfg");
    let mut c = Recorder::new_chunk(&cfg, None).expect("chunk recorder");
    c.clear_state();
    assert_eq!(c.chunk_write11(o.cb, None, &[]), Write11::Device);
    c.update_buffer(o.cb, 32, &[1; 16]);
    assert!(c.finish_chunk().is_err());
}

#[test]
fn d3d11_constants_materialised_before_the_splice_are_bound_as_a_buffer() {
    let list = [Ev::Target(0), Ev::BindCb, Ev::Draw(1)];
    let (dev, log, o) = device();
    let cfg = Recorder::chunk_cfg11(&dev).expect("cfg");
    let l = record11(&cfg, &o, &list).expect("recorded");
    {
        let mut d = dev.lock().unwrap();
        frame_consts(&mut d, &o, 1);
        // a copy from the inline buffer: it stops being inline on the device
        d.copy_resource(o.bufs[1], o.cb);
        assert!(!d.is_inline(o.cb));
        splice11(&mut d, &o, &l);
        d.flush();
    }
    let got = effects(&take(&log));
    let draw = got
        .iter()
        .find(|e| e.starts_with("Core(Draw"))
        .expect("a draw");
    assert!(draw.contains(&format!("Vertex.cb0={}+0:0", o.cb)), "{draw}");
}

#[test]
fn d3d11_stress_random_lists_have_the_serial_effects() {
    let mut g = Rng(0x00d3_d11d);
    for round in 0..40 {
        let n = 1 + (g.next() % 6) as usize;
        let lists: Vec<(u8, Vec<Ev>)> = (0..n)
            .map(|_| {
                let len = 2 + g.next() % 24;
                let mut l = vec![Ev::Target((g.next() % 2) as usize)];
                for _ in 0..len {
                    let v = (g.next() % 250) as u8 + 1;
                    l.push(match g.next() % 9 {
                        0 => Ev::BindCb,
                        1 => Ev::OwnWrite(v),
                        2 => Ev::DevWrite(v),
                        3 => Ev::Step(v),
                        4 => Ev::Dispatch(1 + (g.next() % 3) as u32),
                        5 => Ev::Clear((g.next() % 2) as usize, [v as f32 / 255.0, 0.0, 0.0, 1.0]),
                        6 => Ev::Srv((g.next() % 3) as u32, g.next().is_multiple_of(2)),
                        7 => Ev::Target((g.next() % 2) as usize),
                        _ => Ev::Draw(1 + (g.next() % 3) as u32),
                    });
                }
                ((g.next() % 250) as u8 + 1, l)
            })
            .collect();
        let times = 1 + (g.next() % 2) as usize;
        let want = serial11(&lists, times);
        let got = parallel11(&lists, times, 1 + round % 3);
        assert_eq!(got, want, "round {round}: {lists:?}");
    }
}

/// An indirect draw's argument readback cannot run in a chunk (a chunk never waits on a
/// fence): the chunk spoils with that reason and its list replays serially
/// (`VMMATE_D3D11_DEFERRED_PAR` with `VMMATE_D3D11_GPU_INDIRECT=0`), so the failure reads
/// as `Chunk`, not as a dropped draw. With an executor that reads indirect arguments, the
/// chunk records the GPU command instead and stays whole.
#[test]
fn d3d11_chunk_indirect_draws() {
    use crate::recorder::IndirectReadbackFailure as Failure;
    let (dev, _log, o) = device();
    let cfg = Recorder::chunk_cfg11(&dev).expect("cfg");
    let mut c = Recorder::new_chunk(&cfg, None).expect("chunk recorder");
    c.clear_state();
    call(&mut c, &o, &Ev::Target(0));
    let mut v = [0u8; 16];
    assert!(!c.readback_buffer_at(o.s.vb, 0, &mut v));
    assert_eq!(
        c.chunk_spoiled(),
        Some("an indirect call's argument readback")
    );
    assert_eq!(
        c.indirect_readback_failed(o.s.vb, 0, false, true),
        Failure::Chunk
    );
    assert!(c.finish_chunk().is_err());

    let (mut r, log) = super::super::recorder_v(vmmate_gpucmd::MINOR_DRAW_INDIRECT);
    let o = objects(&mut r);
    settle(&mut r, &log);
    let dev = Arc::new(Mutex::new(r));
    let cfg = Recorder::chunk_cfg11(&dev).expect("cfg");
    let mut c = Recorder::new_chunk(&cfg, None).expect("chunk recorder");
    c.clear_state();
    call(&mut c, &o, &Ev::Target(0));
    assert_eq!(c.draw_indirect(o.s.vb, 0, false), Ok(()));
    assert_eq!(c.chunk_spoiled(), None);
    assert!(c.finish_chunk().is_ok());
}
