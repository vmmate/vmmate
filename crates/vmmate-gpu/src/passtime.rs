//! VMMATE_GPU_PASS_TIMES=1 (a measurement knob, default off; docs/designs/gpu-pass-times.md): GPU time per
//! pass and per shader. vmmate-metal samples stage-boundary timestamps at every encoder (counters.rs) and
//! hands each committed command buffer's samples here; a utility-QoS thread waits for completion (never the
//! app or executor thread), resolves, aggregates ([stats]) and writes once a second to stderr (the engine
//! log): a "passtime: sec=" summary, the top passes and the top pixel/compute shaders by GPU ms.
//! scripts/gpu-pass-times.py turns the lines into per-frame tables. Shader hashes are the bytecode's
//! FNV-1a, the file names VMMATE_GPU_DUMP_MSL and VMMATE_D3D_DUMP write.

mod stats;

pub use stats::{Agg, Clock, Kind, PassIn};

use std::sync::OnceLock;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};
use vmmate_metal::Device;
use vmmate_metal::counters::{self, Pending, Resolved};

/// Passes and shaders listed per second.
const TOP: usize = 10;
/// Seconds between reports.
const PERIOD: Duration = Duration::from_secs(1);

/// `VMMATE_GPU_PASS_TIMES=1` (read once via `vmmate_brand::var`).
fn wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| vmmate_brand::var("VMMATE_GPU_PASS_TIMES").is_ok_and(|v| v.trim() == "1"))
}

/// Turns sampling on for dev and starts the resolve thread (once per process; the first executor's
/// device). Does nothing when the switch is off.
pub(crate) fn init(dev: &Device) {
    static STARTED: OnceLock<()> = OnceLock::new();
    if !wanted() {
        return;
    }
    STARTED.get_or_init(|| {
        let (tx, rx) = channel::<Pending>();
        let spawned = std::thread::Builder::new()
            .name("vmmate-passtime".into())
            .spawn(move || {
                // SAFETY: plain call on the current thread (a measurement: below the frame's threads).
                unsafe {
                    libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
                }
                run(&rx);
            });
        if let Err(e) = spawned {
            note(&format!("passtime: off (no thread: {e})"));
            return;
        }
        let sink = Box::new(move |p: Pending| {
            let _ = tx.send(p);
        });
        match counters::enable(dev, sink) {
            Ok(()) => note(&format!(
                "passtime: on ({} samples per command buffer, pool {})",
                counters::SAMPLES,
                counters::POOL_MAX
            )),
            Err(e) => note(&format!("passtime: off ({e})")),
        }
    });
}

/// How often the thread looks at the command buffers it holds (a status read each; no blocking wait,
/// so a command buffer committed out of queue order by an encode worker holds nothing up).
const POLL: Duration = Duration::from_millis(25);

/// One line to stderr (the engine log); a failed write is ignored (eprintln! would panic, and the
/// engine aborts on panic).
fn note(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "{line}");
}

fn run(rx: &std::sync::mpsc::Receiver<Pending>) {
    let mut agg = Agg::default();
    let mut clock = Clock::default();
    let mut since = Instant::now();
    let mut timeouts = 0u64;
    let mut held: Vec<(Pending, Instant)> = Vec::new();
    let start = Instant::now();
    if let Some((host, gpu)) = counters::clock_pair() {
        clock.sample(host, gpu);
    }
    loop {
        let wake = Instant::now() + POLL;
        loop {
            match rx.recv_timeout(wake.saturating_duration_since(Instant::now())) {
                Ok(p) => held.push((p, Instant::now())),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        // calibrate first (one pair at start, the next 100 ms later), so no result uses a guessed ratio;
        // a Mac that never gives a ratio is measured at 1 ns per tick after a second
        if !clock.calibrated()
            && let Some((host, gpu)) = counters::clock_pair()
        {
            clock.sample(host, gpu);
        }
        let ready = clock.calibrated() || start.elapsed() >= PERIOD;
        // completion is in queue order, but commits may not be: look at every one
        let mut i = 0;
        while i < held.len() {
            if ready && held[i].0.is_done() {
                let (p, _) = held.remove(i);
                if let Some(r) = p.resolve(Duration::ZERO) {
                    feed(&mut agg, &r, &clock);
                }
            } else if held[i].1.elapsed() > crate::fences::GPU_WAIT {
                // a GPU hang: dropping it keeps its sample buffer out of the pool for good
                held.remove(i);
                timeouts += 1;
            } else {
                i += 1;
            }
        }
        let dt = since.elapsed();
        if dt < PERIOD {
            continue;
        }
        if let Some((host, gpu)) = counters::clock_pair() {
            clock.sample(host, gpu);
        }
        since = Instant::now();
        // before the cbs check: during a full GPU hang nothing completes, and this is the only line
        if timeouts > 0 {
            note(&format!(
                "passtime: {timeouts} command buffers did not complete in time (their samples are lost)"
            ));
            timeouts = 0;
        }
        if agg.cbs == 0 {
            agg.report(0.0, 0, &clock);
            continue;
        }
        for line in agg.report(dt.as_secs_f64(), TOP, &clock) {
            note(&line);
        }
    }
}

fn feed(agg: &mut Agg, r: &Resolved, clock: &Clock) {
    let passes: Vec<PassIn<'_>> = r
        .entries
        .iter()
        .zip(&r.raw)
        .map(|(e, raw)| PassIn {
            kind: match e.kind {
                counters::Kind::Render => Kind::Render,
                counters::Kind::Compute => Kind::Compute,
                counters::Kind::Blit => Kind::Blit,
            },
            sig: e.sig,
            size: e.size,
            format: e.format,
            attachments: e.attachments,
            tags: e.tags(),
            overflow: e.overflow,
            raw: *raw,
        })
        .collect();
    agg.add_cb(r.gpu_seconds * 1e9, &passes, u64::from(r.dropped), clock);
}
