//! Host microbenchmark of the translated-shader cache's puts (VMMATE_XLATE_PUT_ASYNC and
//! VMMATE_XLATE_PACK): the time the calling thread spends per put inline (DiskCache::put) and queued
//! (DiskCache::put_async), with a file per entry and with the pack, how long the writes then take to
//! land, a warm get per entry, and (pack) the walk of a reopened pack, in a cache root given on the
//! command line (internal disk vs the X9).
//!   cargo run --release -p vmmate-xlate --example putbench -- <root dir> [puts=2000] [bytes=16384]
use std::time::Instant;
use vmmate_xlate::cache::entry_key;
use vmmate_xlate::{Counters, DiskCache};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let root = std::path::PathBuf::from(a.get(1).expect("root dir"));
    let n: usize = a.get(2).and_then(|v| v.parse().ok()).unwrap_or(2000);
    let bytes: usize = a.get(3).and_then(|v| v.parse().ok()).unwrap_or(16384);
    let payload = vec![0x5a; bytes];
    for mode in ["inline", "async", "pack", "pack-async"] {
        let packed = mode.starts_with("pack");
        let dir = root.join(format!("putbench-{mode}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let counters: &'static Counters = Box::leak(Box::new(Counters::new()));
        let mut c = DiskCache::open(&dir, b"\x01", [7; 32], counters).unwrap();
        if packed {
            c.enable_pack().unwrap();
        }
        let c: &'static DiskCache = Box::leak(Box::new(c));
        let keys: Vec<_> = (0..n)
            .map(|i| entry_key(mode.as_bytes(), b"o", &i.to_le_bytes()))
            .collect();
        let t0 = Instant::now();
        for k in &keys {
            if mode.ends_with("async") {
                c.put_async(*k, payload.clone());
            } else {
                c.put(k, &payload);
            }
        }
        let caller = t0.elapsed();
        while counters.snapshot().cache_writes
            + counters.snapshot().cache_write_drops
            + counters.snapshot().cache_write_errors
            < n as u64
        {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let landed = t0.elapsed();
        let t1 = Instant::now();
        let hits = keys
            .iter()
            .filter(|k| c.get(k, |p| Some(p.len())).is_some())
            .count();
        let get = t1.elapsed();
        let walk_ms = if packed {
            let t2 = Instant::now();
            let mut r = DiskCache::open(&dir, b"\x01", [7; 32], counters).unwrap();
            r.enable_pack().unwrap();
            t2.elapsed().as_secs_f64() * 1e3
        } else {
            0.0
        };
        let s = counters.snapshot();
        println!(
            "PUTBENCH {mode} root={} puts={n} bytes={bytes} caller_us_per_put={:.1} landed_ms={:.0} get_us={:.1} hits={hits} walk_ms={walk_ms:.1} writes={} drops={} errors={}",
            root.display(),
            caller.as_secs_f64() * 1e6 / n as f64,
            landed.as_secs_f64() * 1e3,
            get.as_secs_f64() * 1e6 / n as f64,
            s.cache_writes,
            s.cache_write_drops,
            s.cache_write_errors
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
