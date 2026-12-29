// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! Transport benchmark for docs/designs/vmmate-server.md: one round trip of a small request
//! between a client and a server process, through
//! - `ring`: vmmate-server's shared-memory channel (`ring.rs`), spin budgets on both sides;
//! - `pipe`: Wine's transport today (client: sigprocmask x2 + write request + read reply on
//!   pipes; server: kevent wake-up + read + write).
//!
//! Run the server natively (aarch64) and the client as x86_64 under Rosetta, as Wine clients
//! run:
//! ```text
//! ringbench server ring <file> <server_spin_us> &   ringbench client ring <file> <iters> <client_spin_us>
//! ringbench server pipe <dir> &                      ringbench client pipe <dir> <iters>
//! ```
//! The client prints median/p90/p99 round-trip ns and both processes' CPU per round trip.

use std::ffi::CString;
use std::sync::atomic::Ordering;
use std::time::Instant;
use vmmate_server::host::kq;
use vmmate_server::ring::{self, CHANNEL_SIZE, Channel, Header, REQUEST};

fn now_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: valid timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

fn cpu_us() -> (u64, u64) {
    // SAFETY: valid rusage.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `ru` is a live local rusage; getrusage only writes into it.
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let us = |t: libc::timeval| t.tv_sec as u64 * 1_000_000 + t.tv_usec as u64;
    (us(ru.ru_utime), us(ru.ru_stime))
}

const RING_SIZE: usize = 64 + 4 * CHANNEL_SIZE;

fn map_file(path: &str, create: bool) -> *mut u8 {
    let c = CString::new(path).unwrap();
    // SAFETY: plain open/ftruncate/mmap.
    unsafe {
        let fd = libc::open(
            c.as_ptr(),
            if create {
                libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC
            } else {
                libc::O_RDWR
            },
            0o600,
        );
        assert!(fd >= 0, "open {path}");
        if create {
            assert_eq!(libc::ftruncate(fd, RING_SIZE as libc::off_t), 0);
        }
        let p = libc::mmap(
            std::ptr::null_mut(),
            RING_SIZE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        );
        assert_ne!(p, libc::MAP_FAILED);
        libc::close(fd);
        p.cast()
    }
}

fn parts(base: *mut u8) -> (&'static Header, &'static Channel) {
    // SAFETY: the mapping holds a header (64 bytes) and channels, page aligned.
    unsafe {
        (
            &*(base as *const Header),
            &*(base.add(CHANNEL_SIZE) as *const Channel),
        )
    }
}

fn ring_server(path: &str, spin_us: u64) {
    let base = map_file(path, true);
    let (h, ch) = parts(base);
    h.channels.store(1, Ordering::Release);
    let t0 = cpu_us();
    let mut n = 0u64;
    while h.stop.load(Ordering::Acquire) == 0 {
        let work = || ch.state.load(Ordering::Acquire) == REQUEST;
        if ring::spin_until(spin_us * 1000, now_ns, work) {
            // "handle" the request: echo its first word + 1
            let v = u32::from_le_bytes(ch.data[..4].try_into().unwrap());
            // SAFETY: the client waits while state is REQUEST; only the server writes now.
            unsafe { std::ptr::write_volatile(ch.data.as_ptr() as *mut u32, v.wrapping_add(1)) };
            ring::reply(ch);
            n += 1;
        } else {
            ring::server_sleep(h, || {
                ch.state.load(Ordering::Acquire) == REQUEST || h.stop.load(Ordering::Relaxed) != 0
            });
        }
    }
    let t1 = cpu_us();
    println!(
        "server: {n} requests, cpu user {} us sys {} us",
        t1.0 - t0.0,
        t1.1 - t0.1
    );
}

fn report(name: &str, mut v: Vec<u64>, cpu0: (u64, u64), cpu1: (u64, u64), wall_ns: u64) {
    v.sort_unstable();
    let p = |q: f64| v[((v.len() as f64 * q) as usize).min(v.len() - 1)];
    let n = v.len() as f64;
    println!(
        "{name}: n={} median {} ns p90 {} ns p99 {} ns mean {:.0} ns; client cpu/rt user {:.2} us sys {:.2} us",
        v.len(),
        p(0.5),
        p(0.9),
        p(0.99),
        wall_ns as f64 / n,
        (cpu1.0 - cpu0.0) as f64 / n,
        (cpu1.1 - cpu0.1) as f64 / n
    );
}

fn ring_client(path: &str, iters: usize, spin_us: u64) {
    while std::fs::metadata(path)
        .map(|m| m.len() < RING_SIZE as u64)
        .unwrap_or(true)
    {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let base = map_file(path, false);
    let (h, ch) = parts(base);
    while h.channels.load(Ordering::Acquire) == 0 {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let mut v = Vec::with_capacity(iters);
    // warm up
    for i in 0..1000u32 {
        // SAFETY: the client owns the channel while it is idle.
        unsafe { std::ptr::write_volatile(ch.data.as_ptr() as *mut u32, i) };
        ring::call(h, ch, spin_us * 1000, now_ns);
        ch.state.store(ring::IDLE, Ordering::Relaxed);
    }
    let cpu0 = cpu_us();
    let w0 = Instant::now();
    for i in 0..iters as u32 {
        let t = now_ns();
        // SAFETY: as above.
        unsafe { std::ptr::write_volatile(ch.data.as_ptr() as *mut u32, i) };
        ring::call(h, ch, spin_us * 1000, now_ns);
        // SAFETY: the reply is complete (state REPLY, acquire).
        let got = unsafe { std::ptr::read_volatile(ch.data.as_ptr() as *const u32) };
        assert_eq!(got, i.wrapping_add(1));
        ch.state.store(ring::IDLE, Ordering::Relaxed);
        v.push(now_ns() - t);
    }
    let wall = w0.elapsed().as_nanos() as u64;
    let cpu1 = cpu_us();
    h.stop.store(1, Ordering::Release);
    h.doorbell.fetch_add(1, Ordering::Release);
    ring::wake(&h.doorbell);
    report(
        &format!("ring client_spin={spin_us}us"),
        v,
        cpu0,
        cpu1,
        wall,
    );
}

fn fifo(dir: &str, name: &str) -> CString {
    CString::new(format!("{dir}/{name}")).unwrap()
}

fn pipe_server(dir: &str) {
    let (rq, rp) = (fifo(dir, "req"), fifo(dir, "rep"));
    // SAFETY: plain fifo + kqueue calls on our own descriptors.
    unsafe {
        libc::unlink(rq.as_ptr());
        libc::unlink(rp.as_ptr());
        assert_eq!(libc::mkfifo(rq.as_ptr(), 0o600), 0);
        assert_eq!(libc::mkfifo(rp.as_ptr(), 0o600), 0);
        let req = libc::open(rq.as_ptr(), libc::O_RDONLY);
        let rep = libc::open(rp.as_ptr(), libc::O_WRONLY);
        let kq = kq::kqueue();
        let mut ev: kq::kevent = std::mem::zeroed();
        ev.ident = req as usize;
        ev.filter = kq::EVFILT_READ;
        ev.flags = kq::EV_ADD;
        kq::kevent(kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null());
        let t0 = cpu_us();
        let mut n = 0u64;
        let mut buf = [0u8; 64];
        loop {
            let mut out: kq::kevent = std::mem::zeroed();
            if kq::kevent(kq, std::ptr::null(), 0, &mut out, 1, std::ptr::null()) <= 0 {
                continue;
            }
            let r = libc::read(req, buf.as_mut_ptr().cast(), 64);
            if r <= 0 {
                break;
            }
            if buf[..4] == u32::MAX.to_le_bytes() {
                break; // the client is done
            }
            let v = u32::from_le_bytes(buf[..4].try_into().unwrap()).wrapping_add(1);
            buf[..4].copy_from_slice(&v.to_le_bytes());
            libc::write(rep, buf.as_ptr().cast(), 64);
            n += 1;
        }
        let t1 = cpu_us();
        println!(
            "server: {n} requests, cpu user {} us sys {} us",
            t1.0 - t0.0,
            t1.1 - t0.1
        );
    }
}

fn pipe_client(dir: &str, iters: usize) {
    let (rq, rp) = (fifo(dir, "req"), fifo(dir, "rep"));
    let mut v = Vec::with_capacity(iters);
    // SAFETY: plain fifo I/O on our own descriptors.
    unsafe {
        let open = |p: &CString, f: i32| loop {
            // the server may still be starting (a first Rosetta translation takes seconds)
            let fd = libc::open(p.as_ptr(), f);
            if fd >= 0 {
                break fd;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let req = open(&rq, libc::O_WRONLY);
        let rep = open(&rp, libc::O_RDONLY);
        let mut buf = [0u8; 64];
        let mut all: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&mut all);
        let mut old: libc::sigset_t = std::mem::zeroed();
        let mut one = |i: u32, buf: &mut [u8; 64]| {
            // Wine's wine_server_call: block signals, write the request, read the reply.
            libc::pthread_sigmask(libc::SIG_BLOCK, &all, &mut old);
            buf[..4].copy_from_slice(&i.to_le_bytes());
            libc::write(req, buf.as_ptr().cast(), 64);
            libc::read(rep, buf.as_mut_ptr().cast(), 64);
            libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
            assert_eq!(
                u32::from_le_bytes(buf[..4].try_into().unwrap()),
                i.wrapping_add(1)
            );
        };
        for i in 0..1000 {
            one(i, &mut buf);
        }
        let cpu0 = cpu_us();
        let w0 = Instant::now();
        for i in 0..iters as u32 {
            let t = now_ns();
            one(i, &mut buf);
            v.push(now_ns() - t);
        }
        let wall = w0.elapsed().as_nanos() as u64;
        let cpu1 = cpu_us();
        buf[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        libc::write(req, buf.as_ptr().cast(), 64);
        libc::close(req);
        report("pipe", v, cpu0, cpu1, wall);
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let arg = |i: usize| a.get(i).map(String::as_str).unwrap_or("");
    let num = |i: usize, d: u64| arg(i).parse().unwrap_or(d);
    match (arg(1), arg(2)) {
        ("server", "ring") => ring_server(arg(3), num(4, 0)),
        ("client", "ring") => ring_client(arg(3), num(4, 100_000) as usize, num(5, 0)),
        ("server", "pipe") => pipe_server(arg(3)),
        ("client", "pipe") => pipe_client(arg(3), num(4, 100_000) as usize),
        _ => {
            eprintln!(
                "usage: ringbench server ring <file> <server_spin_us> | client ring <file> <iters> <client_spin_us>"
            );
            eprintln!("       ringbench server pipe <dir> | client pipe <dir> <iters>");
            std::process::exit(2);
        }
    }
}
