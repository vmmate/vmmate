//! Serial vs pool translation of the DXIL corpora (the measurement behind docs/designs/shader-xlate.md
//! section 1): `cargo run --release -p vmmate-xlate --example bench [workers] [rounds]`.

use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use vmmate_xlate::{Job, Pool, Task};

fn main() {
    let mut args = std::env::args().skip(1);
    let workers: usize = args.next().and_then(|a| a.parse().ok()).unwrap_or(4);
    let rounds: usize = args.next().and_then(|a| a.parse().ok()).unwrap_or(5);
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../vmmate-dxil/tests/corpus");
    let mut corpus = Vec::new();
    for set in ["godot47", "dgs", "feature", "mesh"] {
        for e in std::fs::read_dir(root.join(set)).unwrap().flatten() {
            if e.path().extension().is_some_and(|x| x == "cso") {
                corpus.push(std::fs::read(e.path()).unwrap());
            }
        }
    }
    let opts = vmmate_dxil::Options::default();
    let mut per: Vec<Duration> = vec![Duration::MAX; corpus.len()];
    let mut serial = Duration::MAX;
    for _ in 0..rounds {
        let t0 = Instant::now();
        for (i, b) in corpus.iter().enumerate() {
            let t = Instant::now();
            let _ = vmmate_dxil::translate(b, &opts);
            per[i] = per[i].min(t.elapsed());
        }
        serial = serial.min(t0.elapsed());
    }
    per.sort();
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    let mean = per.iter().map(|d| ms(*d)).sum::<f64>() / per.len() as f64;
    println!(
        "{} shaders: per shader median {:.3} ms, mean {:.3} ms, p90 {:.3} ms, max {:.3} ms",
        per.len(),
        ms(per[per.len() / 2]),
        mean,
        ms(per[per.len() * 9 / 10]),
        ms(per[per.len() - 1])
    );
    let pool = Pool::new(workers, 1 << 16, 1 << 30);
    let mut pooled = Duration::MAX;
    let mut submit = Duration::MAX;
    for _ in 0..rounds {
        let t0 = Instant::now();
        let tasks: Vec<_> = corpus
            .iter()
            .map(|b| {
                let b: Arc<[u8]> = b.as_slice().into();
                let o = opts.clone();
                let t = Arc::new(Task::new(
                    Box::new(move || vmmate_dxil::translate(&b, &o).is_ok()),
                    None,
                ));
                pool.submit(Arc::downgrade(&t) as Weak<dyn Job>, 1);
                t
            })
            .collect();
        submit = submit.min(t0.elapsed());
        for t in &tasks {
            t.get(Duration::from_secs(60));
        }
        pooled = pooled.min(t0.elapsed());
    }
    println!(
        "serial {:.1} ms; pool of {} workers {:.1} ms ({:.2}x); producer time to push all {:.3} ms ({:.2} us per shader)",
        ms(serial),
        pool.workers(),
        ms(pooled),
        serial.as_secs_f64() / pooled.as_secs_f64(),
        ms(submit),
        submit.as_secs_f64() * 1e6 / corpus.len() as f64
    );
}
