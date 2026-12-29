//! TIER3 WP-D with WP-E's runtime: E's unit_rt tests with real units, formed by translate/unit.rs
//! from the code's control flow (no `unitrt::TEST_MARK`): a unit over two pages is indexed under
//! both and dropped whole by a write to either; a thread looping in one leaves it on a write; a
//! cache replacement mid-loop; publish refuses a unit whose page it could not track and the
//! entry's next round forms a block (the veto); a JIT page holds no unit and its blocks park.
//! Every test runs x86-64 guest code, then i386 (WoW64) guest code where the window below
//! 4 GiB can be mapped, on macOS in the signed runner.
//! Its own test binary: smc and the fault handler are process-wide.

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::unitrt::{self, Cause};
use vmmate_x86::jit::{self, Config, JitThread, SharedJit, UNIT_CAP_DEFAULT, fault, smc};
use vmmate_x86::state::reg;
use vmmate_x86::{CpuState, Exit, testkit};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn setup() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    smc::enable();
    fault::install_guest_faults();
    g
}

fn ps() -> u64 {
    smc::page_size()
}

/// `n` fresh host pages, read-write, filled with int3; below 4 GiB for i386 guest code.
fn map(n: u64, bits32: bool) -> u64 {
    let len = (n * ps()) as usize;
    let m = if bits32 {
        map_low(len)
    } else {
        // SAFETY: a fresh anonymous mapping of our own.
        let m = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(m, libc::MAP_FAILED);
        m as u64
    };
    // SAFETY: inside the mapping.
    unsafe { std::ptr::write_bytes(m as *mut u8, 0xcc, len) };
    m
}

fn map_low(len: usize) -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0x6800_0000);
    loop {
        let at = NEXT.fetch_add(len as u64 + ps(), Relaxed);
        assert!(at + len as u64 <= 0xf000_0000, "no low room left");
        if let Some(p) = testkit::map_fixed(at, len) {
            break p;
        }
    }
}

/// Plain byte stores (each faults while the page is write-protected, as a guest's would).
fn put(at: u64, bytes: &[u8]) {
    for (i, &b) in bytes.iter().enumerate() {
        // SAFETY: inside our mapping.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, b) };
    }
}

/// `e9 rel32` (jmp) and `0f 84 rel32` (jz) at `at` to `to`.
fn jmp(at: u64, to: u64) -> Vec<u8> {
    let mut v = vec![0xe9];
    v.extend_from_slice(&(to.wrapping_sub(at + 5) as u32).to_le_bytes());
    v
}

fn jz(at: u64, to: u64) -> Vec<u8> {
    let mut v = vec![0x0f, 0x84];
    v.extend_from_slice(&(to.wrapping_sub(at + 6) as u32).to_le_bytes());
    v
}

fn cfg(bits32: bool) -> Config {
    Config {
        bits32,
        unit_cap: UNIT_CAP_DEFAULT,
        ..Config::default()
    }
}

fn translator(exit: u64, c: Config) -> Arc<SharedJit> {
    let j = SharedJit::new(c);
    j.lock().add_exit(exit);
    j
}

/// Run from `rip` until `exit` on a stack in our own page (low for i386); rax.
fn run(th: &mut JitThread, rip: u64, exit: u64, bits32: bool) -> u64 {
    let stack = map(1, bits32);
    let mut cpu = CpuState::new();
    cpu.rip = rip;
    cpu.gpr[reg::RSP] = stack + ps() - 64;
    // SAFETY: the code lies in our mapping, the stack is ours.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(exit), "bits32 {bits32}");
    cpu.gpr[0]
}

/// Start `rip` on a fresh thread of `j`; its rax comes back on the channel.
fn spawn(j: &Arc<SharedJit>, rip: u64, exit: u64, bits32: bool) -> std::sync::mpsc::Receiver<u64> {
    let (tx, rx) = std::sync::mpsc::channel();
    let jj = j.clone();
    std::thread::spawn(move || {
        let mut th = JitThread::new(jj);
        let _ = tx.send(run(&mut th, rip, exit, bits32));
    });
    rx
}

/// Wait until more than `n` units were published.
fn units_past(n: u64) {
    let t = std::time::Instant::now();
    while unitrt::UNITS_PUBLISHED.load(Relaxed) <= n {
        assert!(t.elapsed().as_secs() < 30, "no unit published");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Two pages of fresh code and where things go: the entry `a` 0x40 bytes below the boundary,
/// `b` just past it (inside the unit's extent, on the next page), and the exit on a third page,
/// beyond the extent.
fn two_pages(bits32: bool) -> (u64, u64, u64) {
    let p = map(3, bits32);
    let boundary = p + ps();
    (boundary - 0x40, boundary + 0x10, p + 2 * ps() + 0x10)
}

/// A unit over two pages (a: mov eax, 1; jmp b / b: add eax, 3; jmp exit) is indexed under both
/// and holds their instructions; a write to its second page drops it whole (counted), and the
/// page, now written, gets blocks.
#[test]
fn a_real_unit_spans_its_pages_and_a_write_drops_it_whole() {
    let _s = setup();
    for &bits32 in testkit::guest_widths() {
        let (a, b, exit) = two_pages(bits32);
        let mut x = vec![0xb8, 1, 0, 0, 0];
        x.extend(jmp(a + 5, b));
        put(a, &x);
        let mut y = vec![0x05, 3, 0, 0, 0];
        y.extend(jmp(b + 5, exit));
        put(b, &y);
        let j = translator(exit, cfg(bits32));
        let mut th = JitThread::new(j.clone());
        let (u0, d0, w0) = (
            unitrt::UNITS_PUBLISHED.load(Relaxed),
            unitrt::UNIT_DROPS.load(Relaxed),
            unitrt::refused_count(Cause::Written),
        );
        assert_eq!(run(&mut th, a, exit, bits32), 4);
        assert_eq!(
            unitrt::UNITS_PUBLISHED.load(Relaxed) - u0,
            1,
            "one unit, bits32 {bits32}"
        );
        {
            let g = j.lock();
            let (unit, (lo, end), kicks) = unitrt::block_shape(&g, a).expect("translated");
            assert!(unit, "a unit, bits32 {bits32}");
            assert!(lo <= a && end >= b + 10, "span [{lo:#x}, {end:#x})");
            assert!(kicks, "its drop kicks the running threads, bits32 {bits32}");
            for at in [a, b] {
                assert!(unitrt::indexed_at(&g, a, at), "indexed under {at:#x}");
                assert!(unitrt::in_unit(&g, at), "{at:#x}'s instruction is in it");
            }
            assert!(!unitrt::in_unit(&g, b + 1), "not an instruction start");
        }
        // add eax, 3 -> add eax, 7 on the second page
        put(b + 1, &[7]);
        assert_eq!(
            unitrt::UNIT_DROPS.load(Relaxed) - d0,
            1,
            "dropped whole, bits32 {bits32}"
        );
        assert_eq!(run(&mut th, a, exit, bits32), 8);
        let g = j.lock();
        let (unit, _, _) = unitrt::block_shape(&g, a).expect("translated again");
        assert!(!unit, "a written page keeps blocks, bits32 {bits32}");
        assert!(
            unitrt::refused_count(Cause::Written) > w0,
            "refused for the written page, bits32 {bits32}"
        );
    }
}

/// A thread looping in a real unit (a: jmp b / b: mov eax, 0; test eax, eax; jz a; jmp exit,
/// its loop head the entry) leaves it when another thread writes into the unit's second page,
/// and runs the new code.
#[test]
fn a_thread_looping_in_a_real_unit_sees_a_write_to_its_second_page() {
    let _s = setup();
    for &bits32 in testkit::guest_widths() {
        let (a, b, exit) = two_pages(bits32);
        put(a, &jmp(a, b));
        let mut z = vec![0xb8, 0, 0, 0, 0, 0x85, 0xc0];
        z.extend(jz(b + 7, a));
        z.extend(jmp(b + 13, exit));
        put(b, &z);
        let j = translator(exit, cfg(bits32));
        let (u0, d0) = (
            unitrt::UNITS_PUBLISHED.load(Relaxed),
            unitrt::UNIT_DROPS.load(Relaxed),
        );
        let rx = spawn(&j, a, exit, bits32);
        units_past(u0);
        assert!(
            unitrt::block_shape(&j.lock(), a).expect("translated").0,
            "the loop runs as a unit, bits32 {bits32}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
        put(b + 1, &[5]);
        let v = rx
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the looping thread left the unit");
        assert_eq!(v, 5, "bits32 {bits32}");
        assert!(
            unitrt::UNIT_DROPS.load(Relaxed) > d0,
            "the unit was dropped, bits32 {bits32}"
        );
    }
}

/// The code cache is replaced (as when it fills up) while a thread loops in a real unit (a: mov
/// rcx, d; jmp b / b: mov eax, [rcx]; test eax, eax; jz a; jmp exit): the thread forms it again
/// in the new cache and leaves when the data word it polls is set.
#[test]
fn a_cache_replacement_during_a_real_unit_loop() {
    let _s = setup();
    for &bits32 in testkit::guest_widths() {
        let (a, b, exit) = two_pages(bits32);
        let d = map(1, bits32);
        let mut x = if bits32 {
            let mut v = vec![0xb9];
            v.extend_from_slice(&(d as u32).to_le_bytes());
            v
        } else {
            let mut v = vec![0x48, 0xb9];
            v.extend_from_slice(&d.to_le_bytes());
            v
        };
        let at = a + x.len() as u64;
        x.extend(jmp(at, b));
        put(a, &x);
        let mut y = vec![0x8b, 0x01, 0x85, 0xc0];
        y.extend(jz(b + 4, a));
        y.extend(jmp(b + 10, exit));
        put(b, &y);
        put(d, &[0, 0, 0, 0]);
        let j = translator(exit, cfg(bits32));
        let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
        let rx = spawn(&j, a, exit, bits32);
        units_past(u0);
        let flushes = j.lock().stats().flushes;
        for _ in 0..3 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            jit::replace_cache_now(&mut j.lock());
        }
        units_past(u0 + 1);
        put(d, &[9]);
        let v = rx
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the looping thread left the unit");
        assert_eq!(v, 9, "bits32 {bits32}");
        assert_eq!(j.lock().stats().flushes - flushes, 3);
    }
}

/// A real unit whose second page gets no smc slot (strict mode; its probe window filled) passes
/// formation (the page is neither written nor given up) and is refused at publish as untracked;
/// the entry is vetoed, its next round forms a block ([`Cause::Retry`]), and the veto goes once
/// that is published.
#[test]
fn publish_refuses_a_real_unit_on_an_untracked_page_and_vetoes_its_entry() {
    let _s = setup();
    for &bits32 in testkit::guest_widths() {
        let (a, b, exit) = two_pages(bits32);
        let mut x = vec![0xb8, 1, 0, 0, 0];
        x.extend(jmp(a + 5, b));
        put(a, &x);
        let mut y = vec![0x05, 3, 0, 0, 0];
        y.extend(jmp(b + 5, exit));
        put(b, &y);
        let j = translator(exit, cfg(bits32));
        let mut th = JitThread::new(j.clone());
        let (u0, t0, r0) = (
            unitrt::UNITS_PUBLISHED.load(Relaxed),
            unitrt::refused_count(Cause::Untracked),
            unitrt::refused_count(Cause::Retry),
        );
        smc::set_strict_for_tests(true);
        let filled = smc::fill_window_for_tests(b & !(ps() - 1));
        let v = run(&mut th, a, exit, bits32);
        smc::empty_slots_for_tests(filled);
        smc::set_strict_for_tests(false);
        assert_eq!(v, 4, "bits32 {bits32}");
        assert_eq!(
            unitrt::UNITS_PUBLISHED.load(Relaxed),
            u0,
            "no unit published, bits32 {bits32}"
        );
        assert!(
            unitrt::refused_count(Cause::Untracked) > t0,
            "refused at publish as untracked, bits32 {bits32}"
        );
        assert!(
            unitrt::refused_count(Cause::Retry) > r0,
            "the retry keeps a block, bits32 {bits32}"
        );
        let g = j.lock();
        assert!(!unitrt::block_shape(&g, a).expect("translated").0);
        assert_eq!(
            unitrt::veto(&g),
            None,
            "the veto went with the block's publish"
        );
    }
}

/// JITAPP with real units: the code (a: mov eax, 5; jmp L / L: add eax, 2; jmp exit) forms a
/// unit on a fresh page; once the page is written (V8's code space with data beside it) the
/// unit is dropped, formation refuses the written page ([`Cause::Written`]) and JITAPP parks
/// and revives its blocks as with the switch off.
#[test]
fn a_jitapp_page_holds_no_real_unit_and_its_blocks_park() {
    let _s = setup();
    for &bits32 in testkit::guest_widths() {
        let p = map(1, bits32);
        let exit = p + 0x800;
        let l = p + 0x40;
        let mut code = vec![0xb8, 5, 0, 0, 0];
        code.extend(jmp(p + 5, l));
        put(p, &code);
        let mut tail = vec![0x05, 2, 0, 0, 0];
        tail.extend(jmp(l + 5, exit));
        put(l, &tail);
        let j = translator(
            exit,
            Config {
                jitapp: true,
                ..cfg(bits32)
            },
        );
        let mut th = JitThread::new(j.clone());
        let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
        assert_eq!(run(&mut th, p, exit, bits32) & 0xffff_ffff, 7);
        assert!(
            unitrt::UNITS_PUBLISHED.load(Relaxed) > u0,
            "a unit on the fresh page, bits32 {bits32}"
        );
        // (the written page's round: its translations are the ones JITAPP keeps)
        put(p + 0xf00, &[1]);
        let u1 = unitrt::UNITS_PUBLISHED.load(Relaxed);
        let w0 = unitrt::refused_count(Cause::Written);
        assert_eq!(run(&mut th, p, exit, bits32) & 0xffff_ffff, 7);
        let k0 = jit::JITAPP_PARKED.load(Relaxed);
        put(p + 0xf00, &[2]);
        assert_eq!(run(&mut th, p, exit, bits32) & 0xffff_ffff, 7);
        assert!(
            jit::JITAPP_PARKED.load(Relaxed) > k0,
            "bits32 {bits32}: the block is parked"
        );
        assert_eq!(
            unitrt::UNITS_PUBLISHED.load(Relaxed),
            u1,
            "bits32 {bits32}: a unit on a JIT page"
        );
        assert!(
            unitrt::refused_count(Cause::Written) > w0,
            "bits32 {bits32}: refused as written"
        );
        let g = j.lock();
        let (unit, _, _) = unitrt::block_shape(&g, p).expect("translated");
        assert!(!unit, "bits32 {bits32}");
    }
}
