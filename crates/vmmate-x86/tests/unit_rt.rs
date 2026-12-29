//! TIER3 WP-E (plan tier3-function-translation §3.3-E): the runtime of function units. A unit is
//! one block over several guest ranges: indexed under every page it covers, dropped whole by a
//! write to any of them (kicking the threads looping in it), never parked, never seeding tier 2
//! inside it, refused on written pages. The translator's units (translate/unit.rs) are stood in
//! for by `unitrt::TEST_MARK`, which makes tier-1 translations units at the runtime level.
//! Every test runs x86-64 guest code, then i386 (WoW64) guest code where the window below
//! 4 GiB can be mapped, on macOS in the signed runner.
//! Its own test binary: smc, the fault handler and the mark are process-wide.

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::unitrt::{self, Cause};
use vmmate_x86::jit::{self, Config, JitThread, SharedJit, fault, smc, tier2_stats};
use vmmate_x86::state::reg;
use vmmate_x86::{CpuState, Exit, testkit};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The tests' lock, smc and guest faults on, the mark off when the test ends.
struct Setup {
    _g: std::sync::MutexGuard<'static, ()>,
}

impl Drop for Setup {
    fn drop(&mut self) {
        unitrt::TEST_MARK.store(0, Relaxed);
        unitrt::TEST_MARK_RIP.store(0, Relaxed);
    }
}

fn setup(mark: u64) -> Setup {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    smc::enable();
    fault::install_guest_faults();
    unitrt::TEST_MARK.store(mark, Relaxed);
    unitrt::TEST_MARK_RIP.store(0, Relaxed);
    Setup { _g: g }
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

/// `len` bytes of fresh pages below 4 GiB (i386 guest code, where the window below 4 GiB can
/// be mapped, on macOS in the signed runner).
fn map_low(len: usize) -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0x5800_0000);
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

/// `e9 rel32` (jmp), `0f 84 rel32` (jz), `0f 85 rel32` (jnz) at `at` to `to`.
fn jmp(at: u64, to: u64) -> Vec<u8> {
    let mut v = vec![0xe9];
    v.extend_from_slice(&(to.wrapping_sub(at + 5) as u32).to_le_bytes());
    v
}

fn jcc(op: u8, at: u64, to: u64) -> Vec<u8> {
    let mut v = vec![0x0f, op];
    v.extend_from_slice(&(to.wrapping_sub(at + 6) as u32).to_le_bytes());
    v
}

fn jz(at: u64, to: u64) -> Vec<u8> {
    jcc(0x84, at, to)
}

fn translator(exit: u64, bits32: bool) -> Arc<SharedJit> {
    let j = SharedJit::new(Config {
        bits32,
        ..Config::default()
    });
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

/// The three pages' code: mov eax, 1 / add eax, 2 / add eax, 3, each page jumping to the next,
/// the last to `exit` (a tier-1 translation threads the jumps: one block over three pages).
fn three_pages(p: u64, exit: u64) {
    let (a, b, c) = (p, p + ps(), p + 2 * ps());
    let mut x = vec![0xb8, 1, 0, 0, 0];
    x.extend(jmp(a + 5, b));
    put(a, &x);
    let mut y = vec![0x05, 2, 0, 0, 0];
    y.extend(jmp(b + 5, c));
    put(b, &y);
    let mut z = vec![0x05, 3, 0, 0, 0];
    z.extend(jmp(c + 5, exit));
    put(c, &z);
}

/// A unit over three pages is indexed under each of them and holds their instructions; a write
/// to its third page drops it whole (counted), and the page, now written, gets a block.
#[test]
fn a_unit_spans_its_pages_and_a_write_drops_it_whole() {
    let _s = setup(1);
    for &bits32 in testkit::guest_widths() {
        let p = map(4, bits32);
        let exit = p + 3 * ps() + 0x10;
        three_pages(p, exit);
        let j = translator(exit, bits32);
        let mut th = JitThread::new(j.clone());
        let (u0, d0, w0) = (
            unitrt::UNITS_PUBLISHED.load(Relaxed),
            unitrt::UNIT_DROPS.load(Relaxed),
            unitrt::refused_count(Cause::Written),
        );
        assert_eq!(run(&mut th, p, exit, bits32), 6);
        assert_eq!(
            unitrt::UNITS_PUBLISHED.load(Relaxed) - u0,
            1,
            "one unit, bits32 {bits32}"
        );
        {
            let g = j.lock();
            let (unit, (lo, end), kicks) = unitrt::block_shape(&g, p).expect("translated");
            assert!(unit, "a unit, bits32 {bits32}");
            assert!(lo <= p && end > p + 2 * ps(), "span [{lo:#x}, {end:#x})");
            // (no back edge in it: the kick on its drop is the unit's own rule)
            assert!(kicks, "its drop kicks the running threads, bits32 {bits32}");
            for k in 0..3 {
                assert!(
                    unitrt::indexed_at(&g, p, p + k * ps()),
                    "indexed under page {k}"
                );
                assert!(
                    unitrt::in_unit(&g, p + k * ps()),
                    "page {k}'s instruction is in it"
                );
            }
            assert!(
                !unitrt::in_unit(&g, p + ps() + 1),
                "not an instruction start"
            );
        }
        // add eax, 3 -> add eax, 7 on the third page
        put(p + 2 * ps() + 1, &[7]);
        assert_eq!(
            unitrt::UNIT_DROPS.load(Relaxed) - d0,
            1,
            "dropped whole, bits32 {bits32}"
        );
        assert_eq!(run(&mut th, p, exit, bits32), 10);
        let g = j.lock();
        let (unit, _, _) = unitrt::block_shape(&g, p).expect("translated again");
        assert!(!unit, "a written page keeps blocks, bits32 {bits32}");
        assert!(
            unitrt::refused_count(Cause::Written) > w0,
            "refused for the written page, bits32 {bits32}"
        );
    }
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

/// A thread looping in a unit leaves it when another thread writes into the unit's third page,
/// and runs the new code.
#[test]
fn a_thread_looping_in_a_unit_sees_a_write_to_its_third_page() {
    let _s = setup(1);
    for &bits32 in testkit::guest_widths() {
        let p = map(4, bits32);
        let exit = p + 3 * ps() + 0x10;
        let (a, b, c) = (p, p + ps(), p + 2 * ps());
        put(a, &jmp(a, b));
        put(b, &jmp(b, c));
        // mov eax, 0; test eax, eax; jz a; jmp exit
        let mut z = vec![0xb8, 0, 0, 0, 0, 0x85, 0xc0];
        z.extend(jz(c + 7, a));
        z.extend(jmp(c + 13, exit));
        put(c, &z);
        let j = translator(exit, bits32);
        let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
        let d0 = unitrt::UNIT_DROPS.load(Relaxed);
        let rx = spawn(&j, a, exit, bits32);
        units_past(u0);
        std::thread::sleep(std::time::Duration::from_millis(50));
        put(c + 1, &[5]);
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

/// The code cache is replaced (as when it fills up) while a thread loops in a unit: the thread
/// goes on in the new cache and leaves when the data word it polls is set.
#[test]
fn a_cache_replacement_during_a_unit_loop() {
    let _s = setup(1);
    for &bits32 in testkit::guest_widths() {
        let p = map(3, bits32);
        let d = map(1, bits32);
        let exit = p + 2 * ps() + 0x10;
        let (a, b) = (p, p + ps());
        // a: mov rcx, d (i386: mov ecx, d); jmp b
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
        // b: mov eax, [rcx]; test eax, eax; jz a; jmp exit
        let mut y = vec![0x8b, 0x01, 0x85, 0xc0];
        y.extend(jz(b + 4, a));
        y.extend(jmp(b + 10, exit));
        put(b, &y);
        put(d, &[0, 0, 0, 0]);
        let j = translator(exit, bits32);
        let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
        let rx = spawn(&j, a, exit, bits32);
        units_past(u0);
        let flushes = j.lock().stats().flushes;
        for _ in 0..3 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            jit::replace_cache_now(&mut j.lock());
        }
        // the thread translated its unit again in the new cache
        units_past(u0 + 1);
        put(d, &[9]);
        let v = rx
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the looping thread left the unit");
        assert_eq!(v, 9, "bits32 {bits32}");
        assert_eq!(j.lock().stats().flushes - flushes, 3);
    }
}

/// A unit formed before its page was written (the mark without its page checks) is refused at
/// publish; the next round at its entry forms a block, and the veto goes once that is published.
#[test]
fn publish_refuses_a_unit_whose_page_was_written_since() {
    let _s = setup(0);
    for &bits32 in testkit::guest_widths() {
        unitrt::TEST_MARK.store(0, Relaxed);
        let p = map(2, bits32);
        let exit = p + ps() + 0x10;
        // mov eax, 4; jmp exit; data at +0x800
        let mut x = vec![0xb8, 4, 0, 0, 0];
        x.extend(jmp(p + 5, exit));
        put(p, &x);
        let j = translator(exit, bits32);
        let mut th = JitThread::new(j.clone());
        assert_eq!(run(&mut th, p, exit, bits32), 4);
        // a data write next to the code: the page is written now, its block dropped
        put(p + 0x800, &[1]);
        let (w0, r0) = (
            unitrt::refused_count(Cause::Written),
            unitrt::refused_count(Cause::Retry),
        );
        unitrt::TEST_MARK.store(2, Relaxed);
        assert_eq!(run(&mut th, p, exit, bits32), 4);
        assert_eq!(
            unitrt::refused_count(Cause::Written) - w0,
            1,
            "refused at publish, bits32 {bits32}"
        );
        assert_eq!(
            unitrt::refused_count(Cause::Retry) - r0,
            1,
            "the retry keeps a block, bits32 {bits32}"
        );
        let g = j.lock();
        assert!(!unitrt::block_shape(&g, p).expect("translated").0);
        assert_eq!(
            unitrt::veto(&g),
            None,
            "the veto went with the block's publish"
        );
    }
}

/// Tier 2 does not seed a region whose head is an instruction of a unit: a back edge into the
/// middle of a unit tiers up without units (the control) and not with them. i386 with
/// Config::tier2_i386.
#[test]
fn tier2_does_not_seed_inside_a_unit() {
    let _s = setup(0);
    for &bits32 in testkit::guest_widths() {
        let p = map(2, bits32);
        let u = p;
        let h = u + 5;
        let back = u + 0x100;
        let end = back + 8;
        // u: mov ecx, 200; h: dec ecx; jmp back
        // back: test ecx, ecx; jnz h (a back edge to h, inside u); end
        let mut code = vec![0xb9, 200, 0, 0, 0, 0xff, 0xc9];
        code.extend(jmp(u + 7, back));
        put(u, &code);
        let mut tail = vec![0x85, 0xc9];
        tail.extend(jcc(0x85, back + 2, h));
        put(back, &tail);
        for mark in [0, 1] {
            unitrt::TEST_MARK.store(mark, Relaxed);
            let before = tier2_stats().regions;
            let units = unitrt::UNITS_PUBLISHED.load(Relaxed);
            let j = SharedJit::new(Config {
                bits32,
                tier2: 1,
                tier2_i386: bits32,
                ..Config::default()
            });
            j.lock().add_exit(end);
            let mut th = JitThread::new(j.clone());
            run(&mut th, u, end, bits32);
            let regions = tier2_stats().regions - before;
            if mark == 0 {
                assert!(
                    regions > 0,
                    "the control tiers up (else this test shows nothing), bits32 {bits32}"
                );
            } else {
                assert!(
                    unitrt::UNITS_PUBLISHED.load(Relaxed) > units,
                    "units formed"
                );
                assert_eq!(
                    regions, 0,
                    "no region seeded inside the unit, bits32 {bits32}"
                );
            }
        }
    }
}

/// Single-step translations never form units.
#[test]
fn single_step_never_forms_units() {
    let _s = setup(1);
    for &bits32 in testkit::guest_widths() {
        let p = map(2, bits32);
        let exit = p + ps() + 0x10;
        let mut x = vec![0xb8, 3, 0, 0, 0, 0x05, 4, 0, 0, 0];
        x.extend(jmp(p + 10, exit));
        put(p, &x);
        let j = SharedJit::new(Config {
            bits32,
            single_step: true,
            ..Config::default()
        });
        j.lock().add_exit(exit);
        let (u0, s0) = (
            unitrt::UNITS_PUBLISHED.load(Relaxed),
            unitrt::refused_count(Cause::SingleStep),
        );
        let mut th = JitThread::new(j.clone());
        assert_eq!(run(&mut th, p, exit, bits32), 7);
        assert_eq!(unitrt::UNITS_PUBLISHED.load(Relaxed), u0);
        assert!(unitrt::refused_count(Cause::SingleStep) > s0);
    }
}

/// The counters' line names every cause and path.
#[test]
fn the_stats_line_names_every_counter() {
    let l = unitrt::stats_line();
    for k in [
        "units ",
        "unit insts ",
        "unit drops ",
        "given-up ",
        "untracked ",
        "written ",
        "checked ",
        "staging ",
        "single-step ",
        "retry ",
        "form ",
        "tc ",
        "ahead ",
        "fault ",
        "fp ",
        "rollback ",
        "smc ",
        "align ",
    ] {
        assert!(l.contains(k), "{k:?} missing in {l}");
    }
}

/// JITAPP with units on: a JIT page (written: V8's code space with data beside it) holds no
/// unit, so JITAPP parks and revives its blocks as with the switch off. Mark 1: formation
/// refuses the written page ([`Cause::Written`]); mark 2 (no formation checks): publish refuses
/// the unit and the entry's next round forms a block ([`Cause::Retry`]). Either way no unit
/// reaches JITAPP's parking (whose `!out.unit` guard is the last line).
#[test]
fn a_jitapp_page_holds_no_unit_and_its_blocks_park() {
    let _s = setup(0);
    for &bits32 in testkit::guest_widths() {
        for mark in [0, 1, 2] {
            unitrt::TEST_MARK.store(mark, Relaxed);
            let p = map(1, bits32);
            let exit = p + 0x800;
            let mut code = vec![0xb8, 5, 0, 0, 0, 0x05, 2, 0, 0, 0];
            code.extend(jmp(p + 10, exit));
            put(p, &code);
            let j = SharedJit::new(Config {
                bits32,
                jitapp: true,
                ..Config::default()
            });
            j.lock().add_exit(exit);
            let mut th = JitThread::new(j.clone());
            assert_eq!(run(&mut th, p, exit, bits32) & 0xffff_ffff, 7);
            // (the written page's round: its translations are the ones JITAPP keeps)
            put(p + 0xf00, &[1]);
            let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
            let r0 = [Cause::Written, Cause::Retry].map(unitrt::refused_count);
            assert_eq!(run(&mut th, p, exit, bits32) & 0xffff_ffff, 7);
            let k0 = jit::JITAPP_PARKED.load(Relaxed);
            put(p + 0xf00, &[2]);
            assert_eq!(run(&mut th, p, exit, bits32) & 0xffff_ffff, 7);
            assert!(
                jit::JITAPP_PARKED.load(Relaxed) > k0,
                "bits32 {bits32}, mark {mark}: the block is parked"
            );
            assert_eq!(
                unitrt::UNITS_PUBLISHED.load(Relaxed),
                u0,
                "bits32 {bits32}, mark {mark}: a unit on a JIT page"
            );
            {
                let g = j.lock();
                let (unit, _, _) = unitrt::block_shape(&g, p).expect("translated");
                assert!(!unit, "bits32 {bits32}, mark {mark}");
            }
            let r = [Cause::Written, Cause::Retry].map(unitrt::refused_count);
            match mark {
                1 => assert!(r[0] > r0[0], "bits32 {bits32}: refused as written"),
                2 => assert!(
                    r[1] > r0[1],
                    "bits32 {bits32}: refused at publish, then a block"
                ),
                _ => {}
            }
        }
        unitrt::TEST_MARK.store(0, Relaxed);
    }
}
