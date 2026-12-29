//! Diagnostic: what Apple Silicon's hardware TSO costs (x86-emulator.md 11).
//!
//! `VMMATE_X86_TSO_PROBE=1` (vmmate_x64's first guest thread) prints, from inside the entitled
//! loader (the only place `thread_set_x86_64_compat` works):
//! - the round trip of switching TSO on and off on the calling thread;
//! - native Rust kernels (stores, copies, sort, hash map, atomics, a store-to-load chain) with the
//!   thread in TSO and in the default weak mode, interleaved, minimum of the rounds.
//!
//! It answers sota-apple-silicon.md's open x86 question (can TSO be toggled at block or
//! x64 <-> ARM64EC boundaries?) and how much native code pays while its thread stays in TSO.
//! Never on by default; it changes nothing else.

use std::hint::black_box;
use std::time::Instant;

type SetCompat = unsafe extern "C" fn(libc::c_int) -> libc::c_int;

fn set_compat() -> Option<SetCompat> {
    // SAFETY: dlsym of a C function looked up by name; transmuted to its documented type.
    unsafe {
        let f = libc::dlsym(libc::RTLD_DEFAULT, c"thread_set_x86_64_compat".as_ptr());
        (!f.is_null()).then(|| std::mem::transmute::<*mut libc::c_void, SetCompat>(f))
    }
}

fn kernel(name: &str, buf: &mut [u64], keys: &[u32]) -> u64 {
    match name {
        "stores" => {
            for r in 0..16u64 {
                for (i, w) in buf.iter_mut().enumerate() {
                    *w = i as u64 ^ r;
                }
            }
            black_box(buf[buf.len() / 2])
        }
        "copy" => {
            let (a, b) = buf.split_at_mut(buf.len() / 2);
            for _ in 0..32 {
                b.copy_from_slice(black_box(&*a));
            }
            black_box(b[7])
        }
        "sort" => {
            let mut v = keys.to_vec();
            v.sort_unstable();
            v[v.len() / 2] as u64
        }
        "hashmap" => {
            let mut m = std::collections::HashMap::with_capacity(keys.len() / 4);
            for &k in &keys[..keys.len() / 4] {
                *m.entry(k).or_insert(0u32) += 1;
            }
            let mut s = 0u64;
            for &k in &keys[..keys.len() / 4] {
                s += *m.get(&k).unwrap_or(&0) as u64;
            }
            s
        }
        "atomics" => {
            let a = std::sync::atomic::AtomicU64::new(0);
            for i in 0..4_000_000u64 {
                a.fetch_add(i, std::sync::atomic::Ordering::Relaxed);
            }
            a.into_inner()
        }
        "st-ld chain" => {
            // a store followed by a dependent load of a nearby slot (stack-like traffic)
            let n = buf.len();
            let mut x = 1u64;
            for i in 0..8_000_000usize {
                let j = (x as usize).wrapping_add(i) & (n - 1) & !7;
                buf[j] = x;
                x = black_box(buf[j ^ 1]).wrapping_add(x).rotate_left(3);
            }
            x
        }
        "alloc" => {
            let mut s = 0usize;
            for i in 0..400_000usize {
                let v: Vec<u8> = vec![i as u8; 16 + (i & 255)];
                s += black_box(v).len();
            }
            s as u64
        }
        _ => 0,
    }
}

const KERNELS: [&str; 7] = [
    "stores",
    "copy",
    "sort",
    "hashmap",
    "atomics",
    "st-ld chain",
    "alloc",
];

/// Run the probe on the calling thread and return its report. The thread is left in the TSO
/// state it had on entry (`was_on`).
pub fn run(was_on: bool) -> String {
    let mut out = String::new();
    let Some(set) = set_compat() else {
        return "tso-probe: thread_set_x86_64_compat missing".into();
    };
    // SAFETY: the documented call on the current thread.
    let r1 = unsafe { set(1) };
    // SAFETY: as above.
    let r0 = unsafe { set(0) };
    out += &format!("tso-probe: set(1) = {r1}, set(0) = {r0}\n");
    if r1 != 0 {
        // SAFETY: as above (the thread's mode as on entry).
        unsafe { set(was_on as libc::c_int) };
        return out;
    }
    // toggle cost: pairs, and a set to the current value
    for &(label, a, b) in &[("on+off pair", 1, 0), ("on+on (no change)", 1, 1)] {
        let n = 20_000u32;
        let mut best = f64::MAX;
        for _ in 0..5 {
            let t = Instant::now();
            for _ in 0..n {
                // SAFETY: as above.
                unsafe {
                    set(a);
                    set(b);
                }
            }
            best = best.min(t.elapsed().as_nanos() as f64 / n as f64);
        }
        out += &format!("tso-probe: {label}: {best:.0} ns per pair\n");
    }
    // SAFETY: as above.
    unsafe { set(0) };
    let mut buf = vec![0u64; 1 << 19]; // 4 MiB
    let mut seed = 0x9e37_79b9u32;
    let keys: Vec<u32> = (0..1_000_000)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        })
        .collect();
    let mut best = [[f64::MAX; 2]; KERNELS.len()];
    for round in 0..7 {
        for mode in [round & 1, 1 - (round & 1)] {
            // SAFETY: as above.
            unsafe { set(mode as libc::c_int) };
            for (k, name) in KERNELS.iter().enumerate() {
                let t = Instant::now();
                black_box(kernel(name, &mut buf, &keys));
                let ms = t.elapsed().as_secs_f64() * 1e3;
                best[k][mode] = best[k][mode].min(ms);
            }
        }
    }
    // SAFETY: as above.
    unsafe { set(was_on as libc::c_int) };
    for (k, name) in KERNELS.iter().enumerate() {
        out += &format!(
            "tso-probe: native {name:12} weak {:8.3} ms  tso {:8.3} ms  tso/weak {:.3}\n",
            best[k][0],
            best[k][1],
            best[k][1] / best[k][0]
        );
    }
    out
}
