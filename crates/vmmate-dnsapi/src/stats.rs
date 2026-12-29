// SPDX-License-Identifier: LGPL-2.1-or-later
//! Counters under VMMATE_DNSAPI_STATS=1: one line on stderr at process exit (boundary rows of
//! docs/designs/dnsapi-rust.md §3). Relaxed atomics; nothing is counted with the switch off.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[derive(Clone, Copy)]
pub enum Counter {
    Queries,
    UdpSends,
    TcpExchanges,
    Retries,
    Truncations,
    Timeouts,
    Forwards,
    ListReads,
}

const NAMES: [&str; 8] = [
    "queries",
    "udp_sends",
    "tcp",
    "retries",
    "truncations",
    "timeouts",
    "forwards",
    "list_reads",
];
static COUNTS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VMMATE_DNSAPI_STATS").is_ok_and(|v| v == "1");
        if on {
            // SAFETY: registers a plain extern "C" function with no arguments
            unsafe { libc::atexit(print) };
        }
        on
    })
}

pub fn bump(c: Counter) {
    if on() {
        COUNTS[c as usize].fetch_add(1, Relaxed);
    }
}

pub fn line() -> String {
    let mut s = String::from("vmmate-dnsapi stats:");
    for (n, c) in NAMES.iter().zip(&COUNTS) {
        s.push_str(&format!(" {n}={}", c.load(Relaxed)));
    }
    s
}

extern "C" fn print() {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "{}", line());
}
