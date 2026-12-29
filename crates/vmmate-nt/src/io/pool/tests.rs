// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Host tests of the read pool: the ring, the default switch, and whole reads against K3's local
//! events and ports on the test host (the K2 mirror is left out: [`submit`] and [`bind_key`] take
//! the file's key).

use super::*;
use crate::io::bind::bind_key;
use crate::sync::status::{EVENT_ALL_ACCESS, STANDARD_RIGHTS_REQUIRED, SYNCHRONIZE};
use crate::sync::{Res, iocp, ops};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

const IO_ALL: u32 = STANDARD_RIGHTS_REQUIRED | SYNCHRONIZE | 3;

fn cfg(vars: &'static [(&'static str, &'static str)]) -> Config {
    Config::from_env(&|k| {
        vars.iter()
            .find(|(n, _)| *n == k)
            .map(|(_, v)| v.as_bytes())
    })
}

#[test]
fn on_by_default_with_kill_switches() {
    assert!(crate::config::DEFAULT_ON.contains(&&b"io_pool"[..]));
    assert!(wanted(&cfg(&[])));
    assert!(!wanted(&cfg(&[("VMMATE_IO_POOL", "0")])));
    assert!(!wanted(&cfg(&[("VMMATE_NT_OFF", "io_pool")])));
    assert!(!wanted(&cfg(&[("VMMATE_NT_FILE", "0")])));
    assert!(!wanted(&cfg(&[("VMMATE_NT", "0")])));
    assert!(wanted(&cfg(&[
        ("VMMATE_NT_OFF", "io_pool"),
        ("VMMATE_IO_POOL", "1")
    ])));
    assert!(wanted(&cfg(&[("VMMATE_IO_POOL", "1")])));
    assert!(wanted(&cfg(&[("VMMATE_NT_ON", "io_pool")])));
    assert!(!wanted(&cfg(&[
        ("VMMATE_NT_ON", "io_pool"),
        ("VMMATE_IO_POOL", "0")
    ])));
}

fn req(id: u64) -> Req {
    Req { key: id, ..NO_REQ }
}

#[test]
fn ring_is_fifo_and_bounded() {
    static R: Ring = Ring::new();
    for round in 0..3u64 {
        for i in 0..RING as u64 {
            assert!(R.push(req(round * 1000 + i)));
        }
        assert!(!R.push(req(9)));
        for i in 0..RING as u64 {
            assert_eq!(R.pop().map(|r| r.key), Some(round * 1000 + i));
        }
        assert!(R.pop().is_none());
    }
}

#[test]
fn ring_hands_each_request_to_one_consumer() {
    static R: Ring = Ring::new();
    const PER: u64 = 20_000;
    let done = std::sync::Arc::new(AtomicBool::new(false));
    let consumers: Vec<_> = (0..4)
        .map(|_| {
            let done = done.clone();
            std::thread::spawn(move || {
                let mut got = Vec::new();
                loop {
                    match R.pop() {
                        Some(r) => got.push(r.key),
                        None if done.load(Ordering::Acquire) => match R.pop() {
                            Some(r) => got.push(r.key),
                            None => return got,
                        },
                        None => std::thread::yield_now(),
                    }
                }
            })
        })
        .collect();
    let producers: Vec<_> = (0..4u64)
        .map(|p| {
            std::thread::spawn(move || {
                for i in 0..PER {
                    while !R.push(req(p * PER + i + 1)) {
                        std::thread::yield_now();
                    }
                }
            })
        })
        .collect();
    producers.into_iter().for_each(|t| t.join().unwrap());
    done.store(true, Ordering::Release);
    let mut all: Vec<u64> = consumers
        .into_iter()
        .flat_map(|t| t.join().unwrap())
        .collect();
    all.sort_unstable();
    assert_eq!(all, (1..=4 * PER).collect::<Vec<_>>());
}

/// Reads with libc's pread; a read of length 77777 waits for [`GATE`] first.
static GATE: AtomicBool = AtomicBool::new(true);
const GATED_LEN: u32 = 77777;

unsafe extern "C" fn test_pread(fd: i32, buf: *mut u8, len: u32, off: i64, got: *mut u32) -> u32 {
    if len == GATED_LEN {
        while !GATE.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    // SAFETY: the test's buffer of len bytes.
    let n = unsafe { libc::pread(fd, buf.cast(), len as usize, off) };
    if n < 0 {
        return 0xC000_0185; // STATUS_IO_DEVICE_ERROR
    }
    // SAFETY: the caller's out pointer.
    unsafe { *got = n as u32 };
    0
}

struct Fixture {
    _serial: std::sync::MutexGuard<'static, ()>,
    fd: i32,
    data: Vec<u8>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // SAFETY: our fd.
        unsafe { libc::close(self.fd) };
    }
}

fn fixture() -> Fixture {
    let serial = crate::obj::TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    crate::sync::host::test_host::install();
    ON.store(2, Ordering::Relaxed);
    let data: Vec<u8> = (0..256 * 1024u32)
        .map(|i| (i * 7 + i / 251) as u8)
        .collect();
    let path = std::env::temp_dir().join(format!("vmm-io-pool-{}", std::process::id()));
    std::fs::write(&path, &data).unwrap();
    let c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    // SAFETY: a NUL-terminated path.
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY) };
    assert!(fd >= 0);
    std::fs::remove_file(&path).unwrap();
    Fixture {
        _serial: serial,
        fd,
        data,
    }
}

fn event(state: bool) -> u64 {
    crate::sync::create(
        crate::sync::K_EVENT_MANUAL,
        EVENT_ALL_ACCESS,
        0,
        state as i32,
        0,
    )
    .unwrap()
}

fn rm(port: u64, ms: i64) -> Option<iocp::Pkt> {
    let mut p = [iocp::Pkt::ZERO];
    match iocp::remove(port, &mut p, false, Some(-ms * 10_000)) {
        iocp::Removed::Done(0, 1) => Some(p[0]),
        _ => None,
    }
}

fn wait_status(iosb: &[u64; 2]) -> u32 {
    let t = Instant::now();
    // SAFETY: the test's IOSB.
    let st = || unsafe { (*(iosb.as_ptr() as *const AtomicU32)).load(Ordering::Acquire) };
    while st() == STATUS_PENDING && t.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(1));
    }
    st()
}

const FILE: u64 = 0x1_0000_0040;

#[test]
fn a_read_fills_the_iosb_then_sets_the_event_and_posts_the_packet() {
    let f = fixture();
    let ev = event(true);
    let port = iocp::create(IO_ALL, 0).unwrap();
    bind_key(FILE, port, 0x77);
    let mut buf = vec![0u8; 64 * 1024];
    let mut iosb = [STATUS_PENDING as u64, 0];
    // SAFETY: a live fd, IOSB and buffer that outlive the read (the test waits for its packet).
    let st = unsafe {
        submit(
            FILE,
            f.fd,
            ev,
            0x1234,
            iosb.as_mut_ptr().cast(),
            0,
            buf.as_mut_ptr(),
            buf.len() as u32,
            4096,
            test_pread,
        )
    };
    assert_eq!(st, STATUS_PENDING);
    let p = rm(port, 5000).expect("packet");
    assert_eq!((p.key, p.value, p.status, p.info), (0x77, 0x1234, 0, 65536));
    assert_eq!(iosb, [0, 65536]);
    assert_eq!(buf[..], f.data[4096..4096 + 65536]);
    assert_eq!(ops::reset_event(ev), (Res::Done(0), 1));
    crate::sync::close(ev);
    crate::sync::close(port);
}

#[test]
fn the_event_is_reset_at_submit_and_a_wow64_iosb_gets_32_bit_fields() {
    let f = fixture();
    let ev = event(true);
    let mut buf = vec![0u8; 20000];
    let mut iosb = [STATUS_PENDING as u64 | 0xdead_0000_0000, 0x5555];
    GATE.store(false, Ordering::Release);
    let mut big = vec![0u8; GATED_LEN as usize];
    let mut iosb2 = [STATUS_PENDING as u64, 0];
    // SAFETY: as above.
    unsafe {
        assert_eq!(
            submit(
                FILE,
                f.fd,
                ev,
                0,
                iosb2.as_mut_ptr().cast(),
                0,
                big.as_mut_ptr(),
                GATED_LEN,
                0,
                test_pread
            ),
            STATUS_PENDING
        );
    }
    // the gated read has not finished, so the event the submit reset is still clear
    assert_eq!(ops::reset_event(ev), (Res::Done(0), 0));
    GATE.store(true, Ordering::Release);
    assert_eq!(wait_status(&iosb2), 0);
    // SAFETY: as above; a read past the end of the file.
    unsafe {
        assert_eq!(
            submit(
                FILE,
                f.fd,
                ev,
                0,
                iosb.as_mut_ptr().cast(),
                1,
                buf.as_mut_ptr(),
                20000,
                250_000,
                test_pread
            ),
            STATUS_PENDING
        );
    }
    assert_eq!(wait_status(&iosb), 0);
    // Status 0 in the low half, Information 250000-262144 = 12144 bytes in the next 4, the rest untouched
    assert_eq!(iosb[0], 12144u64 << 32);
    assert_eq!(iosb[1], 0x5555);
    let mut iosb3 = [STATUS_PENDING as u64, 0];
    // SAFETY: as above; at the end of the file.
    unsafe {
        assert_eq!(
            submit(
                FILE,
                f.fd,
                ev,
                0,
                iosb3.as_mut_ptr().cast(),
                0,
                buf.as_mut_ptr(),
                20000,
                1 << 20,
                test_pread
            ),
            STATUS_PENDING
        );
    }
    assert_eq!(wait_status(&iosb3), STATUS_END_OF_FILE);
    assert_eq!(iosb3[1], 0);
    crate::sync::close(ev);
}

#[test]
fn reads_it_cannot_complete_locally_stay_with_wine() {
    let f = fixture();
    let mut buf = vec![0u8; 20000];
    let mut iosb = [STATUS_PENDING as u64, 0];
    let io = iosb.as_mut_ptr().cast();
    let port = iocp::create(IO_ALL, 0).unwrap();
    let ev = event(false);
    // SAFETY: nothing is read: every call is refused before the push.
    unsafe {
        // a completion value on a handle with no local port record
        assert_eq!(
            submit(
                FILE + 1,
                f.fd,
                0,
                9,
                io,
                0,
                buf.as_mut_ptr(),
                20000,
                0,
                test_pread
            ),
            NOT_TAKEN
        );
        // an event that is not a local K3 event (a server handle, or the port)
        assert_eq!(
            submit(
                FILE,
                f.fd,
                0x44,
                0,
                io,
                0,
                buf.as_mut_ptr(),
                20000,
                0,
                test_pread
            ),
            NOT_TAKEN
        );
        assert_eq!(
            submit(
                FILE,
                f.fd,
                port,
                0,
                io,
                0,
                buf.as_mut_ptr(),
                20000,
                0,
                test_pread
            ),
            NOT_TAKEN
        );
        // a port record whose handle was closed and reused for an event
        bind_key(FILE + 2, ev, 1);
        assert_eq!(
            submit(
                FILE + 2,
                f.fd,
                0,
                9,
                io,
                0,
                buf.as_mut_ptr(),
                20000,
                0,
                test_pread
            ),
            NOT_TAKEN
        );
        // an APC, a small read, no way to learn of the completion
        assert_eq!(
            vmm_io_pool_read(
                0x40,
                f.fd,
                ev,
                0x1000,
                0,
                io,
                0,
                buf.as_mut_ptr(),
                20000,
                0,
                Some(test_pread)
            ),
            NOT_TAKEN
        );
        assert_eq!(
            vmm_io_pool_read(
                0x40,
                f.fd,
                ev,
                0,
                0,
                io,
                0,
                buf.as_mut_ptr(),
                4096,
                0,
                Some(test_pread)
            ),
            NOT_TAKEN
        );
        assert_eq!(
            vmm_io_pool_read(
                0x40,
                f.fd,
                0,
                0,
                0,
                io,
                0,
                buf.as_mut_ptr(),
                20000,
                0,
                Some(test_pread)
            ),
            NOT_TAKEN
        );
    }
    assert_eq!(iosb, [STATUS_PENDING as u64, 0]);
    // nothing stayed pinned: closing them frees them at once
    crate::sync::close(ev);
    crate::sync::close(port);
    assert_eq!(pin::deferred_len(), 0);
}

#[test]
fn handles_closed_in_flight_are_released_after_the_read() {
    let f = fixture();
    let ev = event(false);
    let port = iocp::create(IO_ALL, 0).unwrap();
    bind_key(FILE + 3, port, 5);
    let mut big = vec![0u8; GATED_LEN as usize];
    let mut iosb = [STATUS_PENDING as u64, 0];
    GATE.store(false, Ordering::Release);
    // SAFETY: as above.
    unsafe {
        assert_eq!(
            submit(
                FILE + 3,
                f.fd,
                ev,
                3,
                iosb.as_mut_ptr().cast(),
                0,
                big.as_mut_ptr(),
                GATED_LEN,
                0,
                test_pread
            ),
            STATUS_PENDING
        );
    }
    // a promotion of a pinned object waits for the read
    let t = std::thread::spawn(move || crate::sync::promote(ev));
    std::thread::sleep(Duration::from_millis(50));
    assert!(!t.is_finished());
    GATE.store(true, Ordering::Release);
    assert!(t.join().unwrap().is_ok());
    assert_eq!(wait_status(&iosb), 0);
    crate::sync::close(ev);
    // the port's last handle goes while a read still holds it
    GATE.store(false, Ordering::Release);
    let mut iosb2 = [STATUS_PENDING as u64, 0];
    let ev2 = event(false);
    // SAFETY: as above.
    unsafe {
        assert_eq!(
            submit(
                FILE + 3,
                f.fd,
                ev2,
                4,
                iosb2.as_mut_ptr().cast(),
                0,
                big.as_mut_ptr(),
                GATED_LEN,
                0,
                test_pread
            ),
            STATUS_PENDING
        );
    }
    let first = rm(port, 5000).expect("the first read's packet");
    assert_eq!((first.key, first.value), (5, 3));
    crate::sync::close(port);
    crate::sync::close(ev2);
    GATE.store(true, Ordering::Release);
    assert_eq!(wait_status(&iosb2), 0);
    let t = Instant::now();
    while pin::deferred_len() < 2 && t.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(pin::deferred_len(), 2);
    pin::drain_deferred();
    assert_eq!(pin::deferred_len(), 0);
    assert_eq!(pin::STAT_LEAKED.load(Ordering::Relaxed), 0);
}

/// Row 240 M2: a read still queued is cancelled (STATUS_CANCELLED, 0 bytes, packet, no read), one in
/// its pread is found and completes, other IOSBs and other files are not found.
#[test]
fn cancel_marks_queued_reads_and_finds_running_ones() {
    let f = fixture();
    let port = iocp::create(IO_ALL, 0).unwrap();
    bind_key(FILE, port, 0x99);
    GATE.store(false, Ordering::Release);
    let mut bigs: Vec<Vec<u8>> = (0..WORKERS)
        .map(|_| vec![0u8; GATED_LEN as usize])
        .collect();
    let mut iosbs = vec![[STATUS_PENDING as u64, 0]; WORKERS];
    for (b, io) in bigs.iter_mut().zip(iosbs.iter_mut()) {
        // SAFETY: a live fd, IOSB and buffer that outlive the read (the test waits for each packet).
        let st = unsafe {
            submit(
                FILE,
                f.fd,
                0,
                1,
                io.as_mut_ptr().cast(),
                0,
                b.as_mut_ptr(),
                GATED_LEN,
                0,
                test_pread,
            )
        };
        assert_eq!(st, STATUS_PENDING);
    }
    // every worker is inside a gated pread
    let t = Instant::now();
    while SLOT
        .iter()
        .filter(|s| s.state.load(Ordering::Acquire) & S_MASK == S_RUNNING)
        .count()
        < WORKERS
    {
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "workers did not start"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let mut buf = vec![0xAAu8; 20000];
    let mut iosb = [STATUS_PENDING as u64, 0x5555];
    // SAFETY: as above.
    let st = unsafe {
        submit(
            FILE,
            f.fd,
            0,
            2,
            iosb.as_mut_ptr().cast(),
            0,
            buf.as_mut_ptr(),
            20000,
            0,
            test_pread,
        )
    };
    assert_eq!(st, STATUS_PENDING);
    let mut hit = [NO_HIT; SLOTS];
    assert!(!mark(|f| f == FILE + 1, 0, false, &mut hit), "another file");
    assert!(
        !mark(|f| f == FILE, 0x1234, false, &mut hit),
        "another IOSB"
    );
    assert!(
        mark(|f| f == FILE, iosb.as_ptr() as u64, false, &mut hit),
        "the queued read"
    );
    assert!(
        mark(|f| f == FILE, iosbs[0].as_ptr() as u64, true, &mut hit),
        "a running read of this thread"
    );
    let other = std::thread::spawn(|| mark(|f| f == FILE, 0, true, &mut [NO_HIT; SLOTS]))
        .join()
        .unwrap();
    assert!(
        !other,
        "only_thread: another thread's reads are not its own"
    );
    GATE.store(true, Ordering::Release);
    let mut seen = 0;
    while seen < WORKERS + 1 {
        let p = rm(port, 5000).expect("packet");
        if p.value == 2 {
            assert_eq!((p.status, p.info), (STATUS_CANCELLED, 0));
        } else {
            assert_eq!((p.status, p.info), (0, GATED_LEN as u64));
        }
        seen += 1;
    }
    assert_eq!(wait_status(&iosb), STATUS_CANCELLED);
    assert_eq!(iosb, [STATUS_CANCELLED as u64, 0]);
    assert!(
        buf.iter().all(|&b| b == 0xAA),
        "a cancelled read reads nothing"
    );
    for io in &iosbs {
        assert_eq!(*io, [0, GATED_LEN as u64]);
    }
    let t = Instant::now();
    while INFLIGHT.load(Ordering::Acquire) != 0 {
        assert!(t.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !cancel(|f| f == FILE, 0, false),
        "nothing left after completion"
    );
    crate::sync::close(port);
}

#[test]
fn cancel_records_are_claimed_once_and_never_match_after_reuse() {
    let _f = fixture();
    let a = claim(0x10, 0x20).unwrap();
    assert!(mark(|f| f == 0x10, 0x20, true, &mut [NO_HIT; SLOTS]));
    // a cancelled record is skipped by its worker
    assert!(!slot_start(a));
    slot_free(a);
    let b = claim(0x11, 0x21).unwrap();
    assert!(slot_start(b));
    assert!(
        !cancel(|f| f == 0x10, 0, false),
        "the freed record does not match its old read"
    );
    assert!(mark(|f| f == 0x11, 0, false, &mut [NO_HIT; SLOTS]));
    slot_free(b);
    assert!(!cancel(|f| f == 0x11, 0, false));
}

/// Row 259 M1: a cancel that finds a running read returns only after its IOSB is final, and one
/// that finds a queued read only after the worker completed it as cancelled.
#[test]
fn cancel_returns_after_the_reads_it_found_completed() {
    let f = fixture();
    let port = iocp::create(IO_ALL, 0).unwrap();
    bind_key(FILE, port, 0x99);
    GATE.store(false, Ordering::Release);
    let mut bigs: Vec<Vec<u8>> = (0..WORKERS)
        .map(|_| vec![0u8; GATED_LEN as usize])
        .collect();
    let mut iosbs = [[STATUS_PENDING as u64, 0]; WORKERS];
    for (b, io) in bigs.iter_mut().zip(iosbs.iter_mut()) {
        // SAFETY: a live fd, IOSB and buffer that outlive the read (the test waits for each packet).
        let st = unsafe {
            submit(
                FILE,
                f.fd,
                0,
                1,
                io.as_mut_ptr().cast(),
                0,
                b.as_mut_ptr(),
                GATED_LEN,
                0,
                test_pread,
            )
        };
        assert_eq!(st, STATUS_PENDING);
    }
    let t = Instant::now();
    while SLOT
        .iter()
        .filter(|s| s.state.load(Ordering::Acquire) & S_MASK == S_RUNNING)
        .count()
        < WORKERS
    {
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "workers did not start"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let mut buf = vec![0xAAu8; 20000];
    let mut iosb = [STATUS_PENDING as u64, 0x5555];
    // SAFETY: as above.
    let st = unsafe {
        submit(
            FILE,
            f.fd,
            0,
            2,
            iosb.as_mut_ptr().cast(),
            0,
            buf.as_mut_ptr(),
            20000,
            0,
            test_pread,
        )
    };
    assert_eq!(st, STATUS_PENDING);
    let addrs: Vec<usize> = iosbs.iter().map(|io| io.as_ptr() as usize).collect();
    let queued = iosb.as_ptr() as usize;
    let done = std::sync::Arc::new(AtomicBool::new(false));
    let d = done.clone();
    let c = std::thread::spawn(move || {
        let found = cancel(|f| f == FILE, 0, false);
        // SAFETY: the test's IOSBs, alive until this thread is joined.
        let st = |a: usize| unsafe { (*(a as *const AtomicU32)).load(Ordering::Acquire) };
        let finals: Vec<u32> = addrs.iter().map(|&a| st(a)).collect();
        let q = st(queued);
        d.store(true, Ordering::Release);
        (found, finals, q)
    });
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !done.load(Ordering::Acquire),
        "the cancel returned while reads it found were still running"
    );
    GATE.store(true, Ordering::Release);
    let (found, finals, q) = c.join().unwrap();
    assert!(found);
    assert!(
        finals.iter().all(|&s| s == 0),
        "every running read's IOSB is final when the cancel returns"
    );
    assert_eq!(
        q, STATUS_CANCELLED,
        "the queued read completed as cancelled"
    );
    assert_eq!(iosb, [STATUS_CANCELLED as u64, 0]);
    assert!(buf.iter().all(|&b| b == 0xAA));
    for _ in 0..WORKERS + 1 {
        rm(port, 5000).expect("packet");
    }
    let t = Instant::now();
    while INFLIGHT.load(Ordering::Acquire) != 0 {
        assert!(t.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(1));
    }
    crate::sync::close(port);
}

#[test]
fn a_second_cancel_waits_for_a_read_already_cancelled() {
    let f = fixture();
    let port = iocp::create(IO_ALL, 0).unwrap();
    bind_key(FILE, port, 0x99);
    GATE.store(false, Ordering::Release);
    let mut bigs: Vec<Vec<u8>> = (0..WORKERS)
        .map(|_| vec![0u8; GATED_LEN as usize])
        .collect();
    let mut iosbs = [[STATUS_PENDING as u64, 0]; WORKERS];
    for (b, io) in bigs.iter_mut().zip(iosbs.iter_mut()) {
        // SAFETY: a live fd, IOSB and buffer that outlive the read (the test waits for each packet).
        let st = unsafe {
            submit(
                FILE,
                f.fd,
                0,
                1,
                io.as_mut_ptr().cast(),
                0,
                b.as_mut_ptr(),
                GATED_LEN,
                0,
                test_pread,
            )
        };
        assert_eq!(st, STATUS_PENDING);
    }
    let t = Instant::now();
    while SLOT
        .iter()
        .filter(|s| s.state.load(Ordering::Acquire) & S_MASK == S_RUNNING)
        .count()
        < WORKERS
    {
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "workers did not start"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let mut buf = vec![0xAAu8; 20000];
    let mut iosb = [STATUS_PENDING as u64, 0x5555];
    // SAFETY: as above.
    let st = unsafe {
        submit(
            FILE,
            f.fd,
            0,
            2,
            iosb.as_mut_ptr().cast(),
            0,
            buf.as_mut_ptr(),
            20000,
            0,
            test_pread,
        )
    };
    assert_eq!(st, STATUS_PENDING);
    let queued = iosb.as_ptr() as usize;
    let mut hit = [NO_HIT; SLOTS];
    assert!(
        mark(|f| f == FILE, queued as u64, false, &mut hit),
        "first cancel marks the queued read"
    );
    let done = std::sync::Arc::new(AtomicBool::new(false));
    let d = done.clone();
    let c = std::thread::spawn(move || {
        let found = cancel(|f| f == FILE, queued as u64, false);
        // SAFETY: the test's IOSB, alive until this thread is joined.
        let q = unsafe { (*(queued as *const AtomicU32)).load(Ordering::Acquire) };
        d.store(true, Ordering::Release);
        (found, q)
    });
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !done.load(Ordering::Acquire),
        "the second cancel returned while the already-cancelled read had not completed"
    );
    GATE.store(true, Ordering::Release);
    let (found, q) = c.join().unwrap();
    assert!(found);
    assert_eq!(
        q, STATUS_CANCELLED,
        "the already-cancelled read completed as cancelled before the second cancel returned"
    );
    assert_eq!(iosb, [STATUS_CANCELLED as u64, 0]);
    assert!(buf.iter().all(|&b| b == 0xAA));
    for _ in 0..WORKERS + 1 {
        rm(port, 5000).expect("packet");
    }
    let t = Instant::now();
    while INFLIGHT.load(Ordering::Acquire) != 0 {
        assert!(t.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(1));
    }
    crate::sync::close(port);
}

#[test]
fn local_files_are_on_a_local_volume() {
    let f = fixture();
    assert!(local_volume(f.fd));
    assert!(local_volume(f.fd), "cached");
    assert!(!local_volume(-1));
    // SAFETY: a NUL-terminated path.
    let dev = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
    assert!(dev >= 0);
    assert!(!local_volume(dev), "not a regular file");
    // SAFETY: our fd.
    unsafe { libc::close(dev) };
}

struct Mirror {
    _buf: Vec<u64>,
    v: crate::obj::layout::View,
    region: usize,
}

impl Mirror {
    fn new() -> Self {
        use crate::obj::layout::*;
        let mut buf = vec![0u64; TOTAL_SIZE / 8];
        let v = View {
            base: buf.as_mut_ptr().cast(),
            len: TOTAL_SIZE,
        };
        crate::obj::writer::attach(v);
        crate::obj::writer::format(&v, 0x1234, 1, FEAT_PUSH_FD | FEAT_CLOSE_QUEUE);
        let region = crate::obj::writer::proc_new(42).expect("region");
        crate::obj::mirror::attach(v, region, FEAT_PUSH_FD | FEAT_CLOSE_QUEUE, 42);
        crate::obj::set_features_for_tests(crate::obj::OBJ_MIRROR, -1);
        crate::obj::slots::reset_for_tests();
        Self {
            _buf: buf,
            v,
            region,
        }
    }

    fn set(&self, handle: u32, obj: u64, ty: u8, new_handle: bool) -> u64 {
        let idx = crate::obj::index_of(handle).unwrap();
        crate::obj::writer::set(self.region, idx, IO_ALL, obj, ty, 0, new_handle);
        let e = crate::obj::live(handle).unwrap();
        track::BoundSet::key(handle, e.hgen)
    }

    fn clear(&self, handle: u32) {
        let idx = crate::obj::index_of(handle).unwrap();
        crate::obj::writer::clear(self.region, idx);
    }

    fn set_seq_odd(&self, handle: u32) {
        use crate::obj::layout::*;
        let idx = crate::obj::index_of(handle).unwrap();
        let seq = self
            .v
            .a32(View::entry(self.region, idx) + E_SEQ)
            .expect("seq");
        seq.store(seq.load(Ordering::Relaxed) | 1, Ordering::Release);
    }
}

impl Drop for Mirror {
    fn drop(&mut self) {
        crate::obj::mirror::detach();
        crate::obj::writer::attach(crate::obj::layout::View {
            base: core::ptr::null_mut(),
            len: 0,
        });
        crate::obj::set_features_for_tests(0, -1);
        crate::obj::slots::reset_for_tests();
    }
}

fn assert_cancel_waits_for_inflight_read(corrupt: impl FnOnce(&Mirror, u32)) {
    let f = fixture();
    let m = Mirror::new();
    const HANDLE: u32 = 0x40;
    let file = m.set(HANDLE, 0x5000, crate::obj::layout::ty::FILE, true);
    let port = iocp::create(IO_ALL, 0).unwrap();
    bind_key(file, port, 0x77);
    GATE.store(false, Ordering::Release);
    let mut buf = vec![0u8; GATED_LEN as usize];
    let mut iosb = [STATUS_PENDING as u64, 0];
    // SAFETY: live fd, IOSB and buffer outlive the read (drained before return).
    let st = unsafe {
        submit(
            file,
            f.fd,
            0,
            1,
            iosb.as_mut_ptr().cast(),
            0,
            buf.as_mut_ptr(),
            GATED_LEN,
            0,
            test_pread,
        )
    };
    assert_eq!(st, STATUS_PENDING);
    let t = Instant::now();
    while !SLOT.iter().any(|s| {
        s.state.load(Ordering::Acquire) & S_MASK == S_RUNNING
            && s.file.load(Ordering::Acquire) == file
    }) {
        assert!(t.elapsed() < Duration::from_secs(5), "worker did not start");
        std::thread::sleep(Duration::from_millis(1));
    }

    corrupt(&m, HANDLE);

    let iosb_addr = iosb.as_ptr() as usize;
    let done = std::sync::Arc::new(AtomicBool::new(false));
    let d = done.clone();
    let c = std::thread::spawn(move || {
        let found = vmm_io_pool_cancel(HANDLE, 0, 0);
        // SAFETY: the test's IOSB, alive until this thread is joined.
        let final_st = unsafe { (*(iosb_addr as *const AtomicU32)).load(Ordering::Acquire) };
        d.store(true, Ordering::Release);
        (found, final_st)
    });
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !done.load(Ordering::Acquire),
        "vmm_io_pool_cancel returned while the read was still running"
    );
    GATE.store(true, Ordering::Release);
    let (found, final_st) = c.join().unwrap();
    assert_eq!(found, 1, "cancel missed the in-flight read");
    assert_eq!(
        final_st, 0,
        "IOSB was not final when vmm_io_pool_cancel returned"
    );
    rm(port, 5000).expect("packet");
    let t = Instant::now();
    while INFLIGHT.load(Ordering::Acquire) != 0 {
        assert!(t.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(1));
    }
    crate::sync::close(port);
}

#[test]
fn cancel_finds_inflight_read_after_mirror_entry_cleared() {
    assert_cancel_waits_for_inflight_read(|m, h| m.clear(h));
}

#[test]
fn cancel_finds_inflight_read_with_odd_mirror_seq() {
    assert_cancel_waits_for_inflight_read(|m, h| m.set_seq_odd(h));
}

#[test]
fn cancel_ignores_live_non_file_handle() {
    let f = fixture();
    let m = Mirror::new();
    const HANDLE: u32 = 0x40;
    let file = track::BoundSet::key(HANDLE, 1);
    let port = iocp::create(IO_ALL, 0).unwrap();
    bind_key(file, port, 0x77);
    GATE.store(false, Ordering::Release);
    let mut buf = vec![0u8; GATED_LEN as usize];
    let mut iosb = [STATUS_PENDING as u64, 0];
    // SAFETY: live fd, IOSB and buffer outlive the read (drained before return).
    let st = unsafe {
        submit(
            file,
            f.fd,
            0,
            1,
            iosb.as_mut_ptr().cast(),
            0,
            buf.as_mut_ptr(),
            GATED_LEN,
            0,
            test_pread,
        )
    };
    assert_eq!(st, STATUS_PENDING);
    let t = Instant::now();
    while !SLOT.iter().any(|s| {
        s.state.load(Ordering::Acquire) & S_MASK == S_RUNNING
            && s.file.load(Ordering::Acquire) == file
    }) {
        assert!(t.elapsed() < Duration::from_secs(5), "worker did not start");
        std::thread::sleep(Duration::from_millis(1));
    }

    m.set(HANDLE, 0x6000, crate::obj::layout::ty::EVENT, true);
    assert_eq!(
        vmm_io_pool_cancel(HANDLE, 0, 0),
        0,
        "a live non-file handle must not match"
    );

    GATE.store(true, Ordering::Release);
    rm(port, 5000).expect("packet");
    let t = Instant::now();
    while INFLIGHT.load(Ordering::Acquire) != 0 {
        assert!(t.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(1));
    }
    crate::sync::close(port);
}
