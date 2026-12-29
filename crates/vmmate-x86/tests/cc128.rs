//! XPERF-CC128 (`Config::cc128`): 128 MiB code caches instead of 64 MiB, and the
//! counters that show how full they get (`jit::Stats` cache_size, cache_used, cache_peak,
//! cache_replaced; the engine's STATS thread line).

use vmmate_x86::jit::{Config, Jit, replace_cache_now};

fn stats_after_a_replacement(cfg: Config) -> (vmmate_x86::jit::Stats, vmmate_x86::jit::Stats) {
    let mut j = Jit::new(cfg);
    let before = j.stats();
    replace_cache_now(&mut j);
    (before, j.stats())
}

#[test]
fn the_switch_doubles_the_cache_and_the_counters_follow_a_replacement() {
    for (cfg, mib) in [
        (Config::default(), 64u64),
        (Config::default().with_levers("cc128").expect("lever"), 128),
    ] {
        let (a, b) = stats_after_a_replacement(cfg);
        // (the last MiB of each mapping is the fault handler's patch arena)
        assert_eq!(a.cache_size, (mib - 1) << 20, "{mib} MiB");
        assert_eq!(b.cache_size, a.cache_size);
        // the stubs are in use from the start, in the old cache and the new one
        assert!(a.cache_used > 0 && b.cache_used > 0);
        assert_eq!(a.cache_replaced, 0);
        assert_eq!(b.cache_replaced, 1);
        assert!(
            b.cache_peak >= a.cache_used,
            "{} < {}",
            b.cache_peak,
            a.cache_used
        );
    }
}
