//! Micro-benchmark, not a gate (always passes). Real numbers need release mode:
//!   cargo test --release -p vmmate-gpucmd --test bench -- --nocapture
mod common;

use std::time::Instant;
use vmmate_gpucmd::cmd::{ShaderStage, VertexBuffer};
use vmmate_gpucmd::{Cmd, Consumer, List, OwnedRing, Producer};

/// A typical per-draw command mix: bind VBs, inline cbuffer bytes, draw indexed.
fn frame_cmds<'a>(vbs: &'a [VertexBuffer], cb: &'a [u8]) -> [Cmd<'a>; 3] {
    [
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(vbs),
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Vertex,
            slot: 0,
            bytes: cb,
        },
        Cmd::DrawIndexed {
            index_count: 36,
            instance_count: 1,
            start_index: 0,
            base_vertex: 0,
            start_instance: 0,
        },
    ]
}

#[test]
fn bench_ns_per_command() {
    let mut ring = OwnedRing::new(1 << 22).unwrap();
    // SAFETY: `ring` outlives both ends (len bytes, read/write); one producer.
    let mut p = unsafe { Producer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
    // SAFETY: as above; this is the ring's only consumer.
    let mut c = unsafe { Consumer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
    let vbs = [VertexBuffer {
        buffer: 1,
        stride: 32,
        offset: 0,
    }];
    let cb = [0u8; 64];
    let draw = Cmd::Draw {
        vertex_count: 3,
        instance_count: 1,
        start_vertex: 0,
        start_instance: 0,
    };
    let mix = frame_cmds(&vbs, &cb);
    let cb1k = [0u8; 1024];
    let big = Cmd::SetConstantBytes {
        stage: ShaderStage::Pixel,
        slot: 1,
        bytes: &cb1k,
    };
    const BATCH: usize = 3000; // commands per "frame" (one commit + one drain)
    const FRAMES: usize = if cfg!(debug_assertions) { 50 } else { 2000 };

    // G13: copy-out (the GPU process) and in-process trust mode (decode in place)
    for ((name, cmds), trusted) in [
        ("Draw (24 B)", &[draw][..]),
        ("VB+cbuf64+DrawIndexed mix", &mix[..]),
        ("cbuf 1 KiB", &[big][..]),
    ]
    .into_iter()
    .flat_map(|c| [(c, false), (c, true)])
    {
        c.set_trusted(trusted);
        let copied_before = c.copied_bytes();
        let (mut push_ns, mut pop_ns, mut n) = (0u128, 0u128, 0usize);
        for _ in 0..FRAMES {
            let t = Instant::now();
            for i in 0..BATCH {
                p.try_push(&cmds[i % cmds.len()]).unwrap();
            }
            p.commit();
            let t1 = Instant::now();
            let mut got = 0;
            while let Some(r) = c.next_cmd() {
                std::hint::black_box(r.unwrap());
                got += 1;
            }
            let t2 = Instant::now();
            assert_eq!(got, BATCH);
            push_ns += (t1 - t).as_nanos();
            pop_ns += (t2 - t1).as_nanos();
            n += BATCH;
        }
        println!(
            "bench {name} [{}]: push {:.1} ns/cmd, pop+validate+decode {:.1} ns/cmd, {:.0} B copied per {BATCH}-cmd frame ({} cmds, {})",
            if trusted { "trusted" } else { "copy-out" },
            push_ns as f64 / n as f64,
            pop_ns as f64 / n as f64,
            (c.copied_bytes() - copied_before) as f64 / FRAMES as f64,
            n,
            if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            }
        );
    }
}
