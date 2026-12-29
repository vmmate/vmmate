//! Real DXIL translations through the pool give exactly what serial translation gives, whoever runs
//! them (a worker, or a consumer that claims a queued one).

mod common;

use std::sync::{Arc, Weak};
use std::time::Duration;
use vmmate_xlate::{Got, Job, Pool, Task};

#[test]
fn pool_translations_match_serial_ones() {
    let corpus = common::corpus();
    let serial: Vec<_> = corpus.iter().map(|(_, b)| common::translate(b)).collect();
    let ok = serial.iter().filter(|r| r.is_ok()).count();
    assert!(ok >= 40, "{ok} of {} translate", corpus.len());
    let pool = Pool::new(4, 8192, 64 << 20);
    let tasks: Vec<Arc<Task<Result<String, String>>>> = corpus
        .iter()
        .map(|(_, b)| {
            let b: Arc<[u8]> = b.as_slice().into();
            let t = Arc::new(Task::new(Box::new(move || common::translate(&b)), None));
            assert!(pool.submit(Arc::downgrade(&t) as Weak<dyn Job>, 1));
            t
        })
        .collect();
    let mut how = [0usize; 4];
    for ((name, _), (t, want)) in corpus.iter().zip(tasks.iter().zip(&serial)) {
        let (got, kind, _) = t.get(Duration::from_secs(60));
        assert_eq!(got, want, "{name}");
        how[kind as usize] += 1;
    }
    assert_eq!(how[Got::TimedOut as usize], 0, "{how:?}");
}

/// The cache refuses MSL with any preprocessor line beyond the translators' headers: every real
/// translation must pass that check, or the cache would never hit.
#[test]
fn every_translated_shader_is_plain_msl() {
    use vmmate_xlate::record::plain_msl;
    let mut n = 0;
    for (name, b) in common::corpus() {
        if let Ok(src) = common::translate(&b) {
            assert!(plain_msl(&src), "{name}");
            n += 1;
        }
        for records in [false, true] {
            let opts = vmmate_dxil::Options {
                srv_buffers: true,
                texture_records: records,
                ..Default::default()
            };
            if let Ok(t) = vmmate_dxil::translate(&b, &opts) {
                assert!(plain_msl(&t.source), "{name} (records {records})");
                n += 1;
            }
        }
    }
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../vmmate-dxbc/tests");
    for e in walk(&dir) {
        if e.extension().is_none_or(|x| x != "dxbc") {
            continue;
        }
        let b = std::fs::read(&e).unwrap();
        for records in [false, true] {
            let opts = vmmate_dxbc::msl::Options {
                texture_records: records,
                ..Default::default()
            };
            if let Ok(t) = vmmate_dxbc::msl::translate_with(&b, opts) {
                assert!(plain_msl(&t.source), "{}", e.display());
                n += 1;
            }
        }
    }
    assert!(n >= 100, "{n} translations checked");
}

fn walk(d: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut v = Vec::new();
    for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            v.extend(walk(&p));
        } else {
            v.push(p);
        }
    }
    v
}
