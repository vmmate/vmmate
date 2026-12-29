//! Pre-translating atomic-adjacent blocks (`Config::prelock`, `jit/prelock.rs`,
//! docs/designs/x86-emulator.md 10.65).
//!
//! Runs every case on x64 and, wherever this process can map guest memory below 4 GiB
//! (`testkit::guest_widths`), its 32-bit twin. Its own test binary: `PUBLISH_HOOK`,
//! `exec::test_set_enabled`, `prelock` counters and `smc` are process-wide.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex, MutexGuard, Once};

use vmmate_x86::jit::native::{Intrinsic, NativeBind, NativeRet, WINDOW_PRE};
use vmmate_x86::jit::{
    self, Config, Jit, JitThread, PUBLISH_HOOK, SharedJit, exec, fault, prelock, smc,
};
use vmmate_x86::{CpuState, Exit, Fault, testkit};

const PAGE_STRIDE: usize = 0x4000;
const REGION_ALIGN: usize = 0x10000;
const T1_HEAD: u64 = 1 << 63;

/// mingw-w64 lock-init shape (identical encoding in 64-bit and 32-bit mode):
///   rcx/ecx = &state (u32), rdx/edx = &init_count (u32)
///
///   0x00: mov eax, [rcx]          ; 8b 01
///   0x02: test eax, eax           ; 85 c0
///   0x04: je +6 -> 0x0c (slow)    ; 74 06
///   0x06: mov eax, 10             ; b8 0a 00 00 00
///   0x0b: ret                     ; c3
///   0x0c: mov eax, 1              ; b8 01 00 00 00   (immediate byte at 0x0d)
///   0x11: xchg [rcx], eax         ; 87 01
///   0x13: test eax, eax           ; 85 c0
///   0x15: je +23 -> 0x2e (init)   ; 74 17
///   0x17: cmp eax, 2              ; 83 f8 02
///   0x1a: jne +12 -> 0x28 (cont)  ; 75 0c
///   0x1c: mov dword [rcx], 2      ; c7 01 02 00 00 00
///   0x22: mov eax, 30             ; b8 1e 00 00 00
///   0x27: ret                     ; c3
///   0x28: mov eax, 40             ; b8 28 00 00 00
///   0x2d: ret                     ; c3
///   0x2e: mov eax, [rcx]          ; 8b 01            (reads the value xchg stored)
///   0x30: add dword [rdx], 1      ; 83 02 01
///   0x33: mov dword [rcx], 2      ; c7 01 02 00 00 00
///   0x39: add eax, 20             ; 83 c0 14
///   0x3c: ret                     ; c3
const MINGW_LOCK: [u8; 61] = [
    0x8b, 0x01, // mov eax, [rcx]
    0x85, 0xc0, // test eax, eax
    0x74, 0x06, // je +6 -> 0x0c
    0xb8, 0x0a, 0x00, 0x00, 0x00, // mov eax, 10
    0xc3, // ret
    // slow (0x0c)
    0xb8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1
    0x87, 0x01, // xchg [rcx], eax
    0x85, 0xc0, // test eax, eax
    0x74, 0x17, // je +23 -> 0x2e
    // check2 (0x17)
    0x83, 0xf8, 0x02, // cmp eax, 2
    0x75, 0x0c, // jne +12 -> 0x28
    // set2 (0x1c)
    0xc7, 0x01, 0x02, 0x00, 0x00, 0x00, // mov dword [rcx], 2
    0xb8, 0x1e, 0x00, 0x00, 0x00, // mov eax, 30
    0xc3, // ret
    // contended (0x28)
    0xb8, 0x28, 0x00, 0x00, 0x00, // mov eax, 40
    0xc3, // ret
    // do_init (0x2e)
    0x8b, 0x01, // mov eax, [rcx]
    0x83, 0x02, 0x01, // add dword [rdx], 1
    0xc7, 0x01, 0x02, 0x00, 0x00, 0x00, // mov dword [rcx], 2
    0x83, 0xc0, 0x14, // add eax, 20
    0xc3, // ret
];
const OFF_SLOW: u64 = 0x0c;
const OFF_CHECK2: u64 = 0x17;
const OFF_SET2: u64 = 0x1c;
const OFF_CONT: u64 = 0x28;
const OFF_INIT: u64 = 0x2e;

fn serial() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    static INIT: Once = Once::new();
    let g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    INIT.call_once(|| {
        smc::enable();
        fault::install();
    });
    g
}

/// Allocate a fresh RW guest region of at least `len` bytes (64 KiB aligned), in the low 4 GiB
/// when `bits32` is true. Optionally registers the first `image_len` bytes in `TEST_IMAGES`.
fn alloc_region(len: usize, bits32: bool, image_len: usize) -> u64 {
    static NEXT_LOW32: AtomicU64 = AtomicU64::new(0x3200_0000);
    let len = len.next_multiple_of(REGION_ALIGN);
    let base = if bits32 {
        let at = NEXT_LOW32.fetch_add(len as u64, Ordering::Relaxed);
        testkit::map_fixed(at, len).unwrap_or_else(|| panic!("map_fixed({at:#x}, {len:#x}) failed"))
    } else {
        // SAFETY: fresh anonymous RW mapping owned by the test process.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED, "mmap({len:#x}) failed");
        p as u64
    };
    // SAFETY: `base..base + len` is a fresh writable mapping of ours.
    unsafe {
        std::ptr::write_bytes(base as *mut u8, 0xcc, len);
    }
    if image_len > 0 {
        jit::test_image(base, image_len as u64);
    }
    base
}

fn put_bytes(addr: u64, bytes: &[u8]) {
    // SAFETY: callers pass addresses within writable regions allocated by `alloc_region`.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), addr as *mut u8, bytes.len());
    }
}

fn read_u32(addr: u64) -> u32 {
    // SAFETY: callers pass aligned addresses within their mapped data region.
    unsafe { *(addr as *const u32) }
}

fn write_u32(addr: u64, val: u32) {
    // SAFETY: callers pass aligned addresses within their writable data region.
    unsafe { *(addr as *mut u32) = val };
}

#[allow(
    clippy::too_many_arguments,
    reason = "one guest call: registers, stack, exit"
)]
fn call_guest(
    th: &mut JitThread,
    entry: u64,
    exit: u64,
    bits32: bool,
    rcx: u64,
    rdx: u64,
    stack_top: u64,
    fault_sentinel: u64,
) -> (Exit, CpuState) {
    let sp = if bits32 {
        let sp = stack_top - 4;
        // SAFETY: `stack_top` lies inside the caller's writable data region.
        unsafe { *(sp as *mut u32) = exit as u32 };
        sp
    } else {
        let sp = stack_top - 8;
        // SAFETY: `stack_top` lies inside the caller's writable data region.
        unsafe { *(sp as *mut u64) = exit };
        sp
    };
    let mut cpu = Box::new(CpuState::new());
    cpu.bits32 = u64::from(bits32);
    cpu.rip = entry;
    cpu.gpr[1] = rcx;
    cpu.gpr[2] = rdx;
    cpu.gpr[4] = sp;
    cpu.mxcsr = 0x1f80;
    cpu.fault_addr = fault_sentinel;
    // SAFETY: code, data, and stack live in regions mapped by `alloc_region`.
    let e = unsafe { th.run(&mut cpu) };
    (e, *cpu)
}

/// Reset `PUBLISH_HOOK` to 0 even if a test panics.
struct PublishHookGuard;
impl Drop for PublishHookGuard {
    fn drop(&mut self) {
        PUBLISH_HOOK.store(0, Ordering::SeqCst);
    }
}

/// Reset `exec::test_set_enabled(false)` even if a test panics.
struct ExecCheckGuard;
impl Drop for ExecCheckGuard {
    fn drop(&mut self) {
        exec::test_set_enabled(false);
    }
}

/// (a) The mingw lock shape: after ONE fast-path call into X (state = 2), the exchange block
/// and the blocks after it are already translated with `prelock: true`, and every path gives
/// the right state and return value. With `prelock: false`, none of them is translated yet.
#[test]
fn a_mingw_lock_pretranslates_and_runs_every_path() {
    let _s = serial();
    for &bits32 in testkit::guest_widths() {
        let base = alloc_region(0x20000, bits32, 0x10000);
        let code = base;
        let exit = base + 0x2000;
        let data = base + 0x10000;
        let state_addr = data;
        let init_addr = data + 64;
        let stack_top = data + 0x8000;
        put_bytes(code, &MINGW_LOCK);

        // prelock ON
        prelock::test_reset();
        let shared = SharedJit::new(Config {
            bits32,
            prelock: true,
            ..Config::default()
        });
        shared.lock().add_exit(exit);
        let mut th = JitThread::new(shared.clone());

        write_u32(state_addr, 2);
        write_u32(init_addr, 0);
        let (e, cpu) = call_guest(
            &mut th, code, exit, bits32, state_addr, init_addr, stack_top, 0,
        );
        assert_eq!(e, Exit::Boundary(exit), "bits32={bits32}");
        assert_eq!(cpu.gpr[0] & 0xffff_ffff, 10, "fast path return");
        assert_eq!(read_u32(state_addr), 2);
        assert_eq!(read_u32(init_addr), 0);

        {
            let j = shared.lock();
            assert!(jit::block_span_now(&j, code).is_some(), "X translated");
            assert!(
                jit::block_span_now(&j, code + OFF_SLOW).is_some(),
                "exchange block translated ahead (bits32={bits32})"
            );
            assert!(
                jit::block_span_now(&j, code + OFF_INIT).is_some(),
                "init block translated ahead (bits32={bits32})"
            );
            assert!(
                jit::block_span_now(&j, code + OFF_CHECK2).is_some(),
                "check2 block translated ahead (bits32={bits32})"
            );
            assert!(
                jit::block_span_now(&j, code + OFF_SET2).is_some(),
                "set2 block translated ahead (bits32={bits32})"
            );
            assert!(
                jit::block_span_now(&j, code + OFF_CONT).is_some(),
                "contended block translated ahead (bits32={bits32})"
            );
        }
        let c = prelock::test_counts();
        assert!(c[prelock::GROUPS] >= 1, "{c:?}");
        assert!(c[prelock::TRANSLATED] >= 3, "{c:?}");
        assert!(c[prelock::LINKS] >= 1, "{c:?}");

        // Slow path: state = 0 -> wins init, state = 2, init_count = 1, returns 21.
        write_u32(state_addr, 0);
        let (e, cpu) = call_guest(
            &mut th, code, exit, bits32, state_addr, init_addr, stack_top, 0,
        );
        assert_eq!(e, Exit::Boundary(exit));
        assert_eq!(cpu.gpr[0] & 0xffff_ffff, 21);
        assert_eq!(read_u32(state_addr), 2);
        assert_eq!(read_u32(init_addr), 1);

        // Slow path after race: enter `slow` with state = 2 -> last == 2, restores state = 2, returns 30.
        write_u32(state_addr, 2);
        let (e, cpu) = call_guest(
            &mut th,
            code + OFF_SLOW,
            exit,
            bits32,
            state_addr,
            init_addr,
            stack_top,
            0,
        );
        assert_eq!(e, Exit::Boundary(exit));
        assert_eq!(cpu.gpr[0] & 0xffff_ffff, 30);
        assert_eq!(read_u32(state_addr), 2);

        // Slow path contended: enter `slow` with state = 1 -> last == 1, leaves state = 1, returns 40.
        write_u32(state_addr, 1);
        let (e, cpu) = call_guest(
            &mut th,
            code + OFF_SLOW,
            exit,
            bits32,
            state_addr,
            init_addr,
            stack_top,
            0,
        );
        assert_eq!(e, Exit::Boundary(exit));
        assert_eq!(cpu.gpr[0] & 0xffff_ffff, 40);
        assert_eq!(read_u32(state_addr), 1);

        // prelock OFF: neighbours are NOT translated after the fast path.
        let shared_off = SharedJit::new(Config {
            bits32,
            prelock: false,
            ..Config::default()
        });
        shared_off.lock().add_exit(exit);
        let mut th_off = JitThread::new(shared_off.clone());
        write_u32(state_addr, 2);
        let (e, cpu) = call_guest(
            &mut th_off,
            code,
            exit,
            bits32,
            state_addr,
            init_addr,
            stack_top,
            0,
        );
        assert_eq!(e, Exit::Boundary(exit));
        assert_eq!(cpu.gpr[0] & 0xffff_ffff, 10);
        {
            let j = shared_off.lock();
            assert!(jit::block_span_now(&j, code).is_some());
            assert!(jit::block_span_now(&j, code + OFF_SLOW).is_none());
            assert!(jit::block_span_now(&j, code + OFF_INIT).is_none());
            assert!(jit::block_span_now(&j, code + OFF_CHECK2).is_none());
            assert!(jit::block_span_now(&j, code + OFF_SET2).is_none());
            assert!(jit::block_span_now(&j, code + OFF_CONT).is_none());
        }
    }
}

/// (b) `prelock: false` produces the exact same translated host words and compiled count as
/// `Config::default()`.
#[test]
fn b_prelock_off_matches_default_words_and_compiled_count() {
    let _s = serial();
    assert!(!Config::default().prelock);
    for &bits32 in testkit::guest_widths() {
        let base = alloc_region(0x20000, bits32, 0x10000);
        let code = base;
        let exit = base + 0x2000;
        let data = base + 0x10000;
        let state_addr = data;
        let init_addr = data + 64;
        let stack_top = data + 0x8000;
        put_bytes(code, &MINGW_LOCK);

        let run_cfg = |cfg: Config| -> (u64, u64, Vec<(u64, Vec<u32>)>) {
            let shared = SharedJit::new(cfg);
            shared.lock().add_exit(exit);
            let mut th = JitThread::new(shared.clone());

            write_u32(state_addr, 2);
            write_u32(init_addr, 0);
            let (e, _) = call_guest(
                &mut th, code, exit, bits32, state_addr, init_addr, stack_top, 0,
            );
            assert_eq!(e, Exit::Boundary(exit));

            write_u32(state_addr, 0);
            let (e, _) = call_guest(
                &mut th, code, exit, bits32, state_addr, init_addr, stack_top, 0,
            );
            assert_eq!(e, Exit::Boundary(exit));

            write_u32(state_addr, 2);
            let (e, _) = call_guest(
                &mut th,
                code + OFF_SLOW,
                exit,
                bits32,
                state_addr,
                init_addr,
                stack_top,
                0,
            );
            assert_eq!(e, Exit::Boundary(exit));

            let j = shared.lock();
            let st = j.stats();
            let mut hosts = j.block_hosts();
            hosts.sort_by_key(|&(rip, _, _)| rip);
            let words = hosts
                .into_iter()
                .map(|(rip, host, host_len)| {
                    // SAFETY: live block code inside the locked Jit's code cache.
                    let w = unsafe { std::slice::from_raw_parts(host as *const u32, host_len / 4) };
                    // (the immediates of movz/movk hold host addresses of this translation's
                    // own helper instructions, which differ between any two translations)
                    let w = w
                        .iter()
                        .map(|&w| match w & 0x7f80_0000 {
                            0x5280_0000 | 0x7280_0000 => w & !0x001f_ffe0,
                            _ => w,
                        })
                        .collect();
                    (rip, w)
                })
                .collect();
            (st.compiled, st.host_bytes, words)
        };

        let def = run_cfg(Config {
            bits32,
            ..Config::default()
        });
        let off = run_cfg(Config {
            bits32,
            prelock: false,
            ..Config::default()
        });
        assert_eq!(def.0, off.0, "compiled count (bits32={bits32})");
        assert_eq!(def.1, off.1, "host_bytes (bits32={bits32})");
        assert_eq!(def.2, off.2, "translated ARM64 words (bits32={bits32})");
    }
}

static HOOK_TARGET: AtomicU64 = AtomicU64::new(0);
static HOOK_FIRED: AtomicBool = AtomicBool::new(false);

/// Spawn a writer thread during `PUBLISH_HOOK` (after decode, before write-protection) to
/// rewrite `mov eax, 1` into `mov eax, 5` in `slow`.
extern "C" fn publish_hook_rewrite(rip: u64) {
    let target = HOOK_TARGET.load(Ordering::SeqCst);
    if rip == target && !HOOK_FIRED.swap(true, Ordering::SeqCst) {
        let h = std::thread::spawn(move || {
            // SAFETY: `target` lies in the test's writable page not yet write-protected.
            unsafe { *((target + 1) as *mut u8) = 5 };
        });
        h.join().expect("writer thread");
    }
}

/// (c) Self-modifying code: guest rewrites the pre-translated exchange block (value 1 -> 5, and
/// turning it into plain code), plus a cross-thread rewrite via `PUBLISH_HOOK` between the walk
/// and publish.
#[test]
fn c_smc_rewrites_and_publish_hook_race() {
    let _s = serial();
    for &bits32 in testkit::guest_widths() {
        // 5 separate 16 KiB pages for code (case 1, writer, case 2, case 3 X, case 3 slow) + data
        let base = alloc_region(0x30000, bits32, 0x20000);
        let c1 = base;
        let writer1 = base + PAGE_STRIDE as u64;
        let c2 = base + 2 * PAGE_STRIDE as u64;
        let writer2 = base + 3 * PAGE_STRIDE as u64;
        let c3_x = base + 4 * PAGE_STRIDE as u64;
        let c3_slow = base + 5 * PAGE_STRIDE as u64;
        let exit = base + 0x1f000;
        let data = base + 0x20000;
        let state_addr = data;
        let init_addr = data + 64;
        let stack_top = data + 0x8000;

        // Case 1: guest rewrites `mov eax, 1` -> `mov eax, 5` after fast path pre-translated `slow`.
        put_bytes(c1, &MINGW_LOCK);
        // writer1: mov byte ptr [rcx], 5; ret
        put_bytes(writer1, &[0xc6, 0x01, 0x05, 0xc3]);

        let shared = SharedJit::new(Config {
            bits32,
            prelock: true,
            ..Config::default()
        });
        shared.lock().add_exit(exit);
        let mut th = JitThread::new(shared.clone());

        write_u32(state_addr, 2);
        write_u32(init_addr, 0);
        let (e, cpu) = call_guest(
            &mut th, c1, exit, bits32, state_addr, init_addr, stack_top, 0,
        );
        assert_eq!(e, Exit::Boundary(exit));
        assert_eq!(cpu.gpr[0] & 0xffff_ffff, 10);
        assert!(jit::block_span_now(&shared.lock(), c1 + OFF_SLOW).is_some());

        // Guest rewrites the immediate byte of `mov eax, 1` in `slow` to `5`.
        let (e, _) = call_guest(
            &mut th,
            writer1,
            exit,
            bits32,
            c1 + OFF_SLOW + 1,
            0,
            stack_top,
            0,
        );
        assert_eq!(e, Exit::Boundary(exit));

        // Now run the slow path for the first time: must execute `xchg(&state, 5)` -> returns 25.
        write_u32(state_addr, 0);
        let (e, cpu) = call_guest(
            &mut th, c1, exit, bits32, state_addr, init_addr, stack_top, 0,
        );
        assert_eq!(e, Exit::Boundary(exit));
        assert_eq!(
            cpu.gpr[0] & 0xffff_ffff,
            25,
            "stale exchange value 1 ran after guest rewrite to 5 (bits32={bits32})"
        );
        assert_eq!(read_u32(state_addr), 2);
        assert_eq!(read_u32(init_addr), 1);

        // Case 2: guest rewrites `slow` into plain non-atomic code:
        //   mov dword [rcx], 77; mov eax, 99; ret
        //   = c7 01 4d 00 00 00  b8 63 00 00 00  c3
        put_bytes(c2, &MINGW_LOCK);
        let plain_writer: [u8; 21] = [
            0xc7, 0x01, 0xc7, 0x01, 0x4d, 0x00, // mov dword [rcx], 0x004d01c7
            0xc7, 0x41, 0x04, 0x00, 0x00, 0xb8, 0x63, // mov dword [rcx+4], 0x63b80000
            0xc7, 0x41, 0x08, 0x00, 0x00, 0x00, 0xc3, // mov dword [rcx+8], 0xc3000000
            0xc3, // ret
        ];
        put_bytes(writer2, &plain_writer);

        write_u32(state_addr, 2);
        let (e, _) = call_guest(
            &mut th, c2, exit, bits32, state_addr, init_addr, stack_top, 0,
        );
        assert_eq!(e, Exit::Boundary(exit));
        assert!(jit::block_span_now(&shared.lock(), c2 + OFF_SLOW).is_some());

        let (e, _) = call_guest(
            &mut th,
            writer2,
            exit,
            bits32,
            c2 + OFF_SLOW,
            0,
            stack_top,
            0,
        );
        assert_eq!(e, Exit::Boundary(exit));

        write_u32(state_addr, 0);
        let (e, cpu) = call_guest(
            &mut th, c2, exit, bits32, state_addr, init_addr, stack_top, 0,
        );
        assert_eq!(e, Exit::Boundary(exit));
        assert_eq!(
            cpu.gpr[0] & 0xffff_ffff,
            99,
            "old exchange block ran after rewrite to plain code (bits32={bits32})"
        );
        assert_eq!(read_u32(state_addr), 77);

        // Case 3: cross-thread rewrite via `PUBLISH_HOOK` between walk/decode and publish.
        // X at `c3_x` branches with `je rel32` to `c3_slow` on its own page.
        let rel = (c3_slow as i64 - (c3_x as i64 + 10)) as i32;
        let mut x_bytes = Vec::new();
        x_bytes.extend([0x8b, 0x01, 0x85, 0xc0, 0x0f, 0x84]); // mov; test; je rel32
        x_bytes.extend(rel.to_le_bytes());
        x_bytes.extend([0xb8, 0x0a, 0x00, 0x00, 0x00, 0xc3]); // mov eax, 10; ret
        put_bytes(c3_x, &x_bytes);
        put_bytes(c3_slow, &MINGW_LOCK[OFF_SLOW as usize..]);

        HOOK_TARGET.store(c3_slow, Ordering::SeqCst);
        HOOK_FIRED.store(false, Ordering::SeqCst);
        let _hook = PublishHookGuard;
        PUBLISH_HOOK.store(
            publish_hook_rewrite as extern "C" fn(u64) as usize,
            Ordering::SeqCst,
        );

        write_u32(state_addr, 2);
        write_u32(init_addr, 0);
        let (e, cpu) = call_guest(
            &mut th, c3_x, exit, bits32, state_addr, init_addr, stack_top, 0,
        );
        drop(_hook);
        assert_eq!(e, Exit::Boundary(exit));
        assert_eq!(cpu.gpr[0] & 0xffff_ffff, 10);
        assert!(
            HOOK_FIRED.load(Ordering::SeqCst),
            "PUBLISH_HOOK did not fire"
        );

        write_u32(state_addr, 0);
        let (e, cpu) = call_guest(
            &mut th, c3_x, exit, bits32, state_addr, init_addr, stack_top, 0,
        );
        assert_eq!(e, Exit::Boundary(exit));
        assert_eq!(
            cpu.gpr[0] & 0xffff_ffff,
            25,
            "pre-translated block published stale bytes across PUBLISH_HOOK race (bits32={bits32})"
        );
        assert_eq!(read_u32(state_addr), 2);
        assert_eq!(read_u32(init_addr), 1);
    }
}

/// Build the probe snippet for test (d):
///   0x00: mov eax, [rcx]          ; 8b 01
///   0x02: test eax, eax           ; 85 c0
///   0x04: jne +15 -> 0x15 (fast)  ; 75 0f
///   0x06: mov eax, 1              ; b8 01 00 00 00
///   0x0b: xchg [rcx], eax         ; 87 01
///   0x0d: test eax, eax           ; 85 c0
///   0x0f: je target (rel32)       ; 0f 84 <rel32>
///   0x15: mov eax, 10             ; b8 0a 00 00 00
///   0x1a: ret                     ; c3
fn probe_with_target(x_addr: u64, target: u64) -> Vec<u8> {
    let rel = (target as i64 - (x_addr as i64 + 0x15)) as i32;
    let mut b = Vec::with_capacity(27);
    b.extend([
        0x8b, 0x01, 0x85, 0xc0, 0x75, 0x0f, 0xb8, 0x01, 0x00, 0x00, 0x00, 0x87, 0x01, 0x85, 0xc0,
        0x0f, 0x84,
    ]);
    b.extend(rel.to_le_bytes());
    b.extend([0xb8, 0x0a, 0x00, 0x00, 0x00, 0xc3]);
    b
}

/// Native binding stand-in for test (d5).
unsafe extern "C" fn native_77(_: *mut CpuState, _: u64, _: u64, _: u64, _: u64) -> NativeRet {
    NativeRet::ret(77, 0)
}

/// (d) Unreadable page, unverified page, undecodable bytes, exit, and native-bound targets:
/// X runs normally with `cpu.fault_addr` unchanged and target not translated; jumping to the
/// target afterwards gives the same exit as with `prelock` off.
#[test]
fn d_unsafe_and_special_targets_do_not_fault_or_translate() {
    let _s = serial();
    const SENTINEL: u64 = 0xdead_beef_cafe_0000;
    for &bits32 in testkit::guest_widths() {
        // Five independent 2-page (32 KiB) slots + data page.
        let base = alloc_region(0x40000, bits32, 0x30000);
        let data = base + 0x30000;
        let state_addr = data;
        let stack_top = data + 0x8000;
        let exit = base + 0x2f000;

        #[derive(Clone, Copy)]
        enum Kind {
            Unreadable,
            Unverified,
            Undecodable,
            ExitTarget,
            NativeBound,
        }
        for (idx, kind) in [
            Kind::Unreadable,
            Kind::Unverified,
            Kind::Undecodable,
            Kind::ExitTarget,
            Kind::NativeBound,
        ]
        .into_iter()
        .enumerate()
        {
            let x_addr = base + (idx * 2 * PAGE_STRIDE) as u64;
            let target_page = x_addr + PAGE_STRIDE as u64;
            let target = target_page + 0x20;
            let code = probe_with_target(x_addr, target);
            put_bytes(x_addr, &code);

            // Prepare target page according to `kind`.
            match kind {
                Kind::Unreadable => {
                    // SAFETY: our own page-aligned mapping.
                    let rc = unsafe {
                        libc::mprotect(
                            target_page as *mut libc::c_void,
                            PAGE_STRIDE,
                            libc::PROT_NONE,
                        )
                    };
                    assert_eq!(rc, 0);
                }
                Kind::Unverified | Kind::ExitTarget => {
                    put_bytes(target, &[0xb8, 55, 0, 0, 0, 0xc3]); // mov eax, 55; ret
                }
                Kind::Undecodable => {
                    // `0xfe /7` (`fe ff`) is DecodeError::Unsupported in both x64 and i386.
                    put_bytes(target, &[0xfe, 0xff, 0x90, 0x90]);
                }
                Kind::NativeBound => {
                    put_bytes(target - WINDOW_PRE, &[0x90; 16]);
                    put_bytes(target, &[0xb8, 55, 0, 0, 0, 0xc3]);
                }
            }

            let make_jit = |prelock_on: bool| -> (Arc<SharedJit>, JitThread) {
                let shared = SharedJit::new(Config {
                    bits32,
                    prelock: prelock_on,
                    ..Config::default()
                });
                {
                    let mut j = shared.lock();
                    j.add_exit(exit);
                    if matches!(kind, Kind::ExitTarget) {
                        j.add_exit(target);
                    }
                    if matches!(kind, Kind::NativeBound) {
                        let lo = (target - WINDOW_PRE) as *const u8;
                        // SAFETY: readable 16 bytes around `target`.
                        let win = unsafe { std::slice::from_raw_parts(lo, 16) };
                        let head = u128::from_le_bytes(win.try_into().expect("16 bytes"));
                        j.bind_native(
                            target,
                            NativeBind {
                                f: Some(native_77),
                                ctx: 0,
                                intrinsic: Intrinsic::None,
                                leaf: false,
                                head,
                                keep: u128::MAX,
                                aux: 0,
                                thunk: 0,
                                thunk_expect: 0,
                                stable_id: 0,
                            },
                        );
                    }
                }
                let th = JitThread::new(shared.clone());
                (shared, th)
            };

            let _exec_guard = if matches!(kind, Kind::Unverified) {
                exec::forget(x_addr, 2 * PAGE_STRIDE as u64);
                exec::allow(x_addr);
                exec::test_set_enabled(true);
                Some(ExecCheckGuard)
            } else {
                None
            };

            let (shared_on, mut th_on) = make_jit(true);
            // Fast path into X: must succeed cleanly without faulting or translating `target`.
            write_u32(state_addr, 2);
            let (e_fast, cpu_fast) = call_guest(
                &mut th_on, x_addr, exit, bits32, state_addr, 0, stack_top, SENTINEL,
            );
            assert_eq!(e_fast, Exit::Boundary(exit), "case {idx} bits32={bits32}");
            assert_eq!(cpu_fast.gpr[0] & 0xffff_ffff, 10);
            assert_eq!(
                cpu_fast.fault_addr, SENTINEL,
                "fault_addr changed on fast path (case {idx} bits32={bits32})"
            );
            assert!(
                jit::block_span_now(&shared_on.lock(), target).is_none(),
                "target translated ahead (case {idx} bits32={bits32})"
            );

            // Now actually jump to `target` (`state = 0`) with prelock ON and OFF: same exit!
            write_u32(state_addr, 0);
            let (e_on, cpu_on) = call_guest(
                &mut th_on, x_addr, exit, bits32, state_addr, 0, stack_top, SENTINEL,
            );

            if matches!(kind, Kind::Unverified) {
                exec::forget(target_page, PAGE_STRIDE as u64);
            }
            let (_shared_off, mut th_off) = make_jit(false);
            write_u32(state_addr, 0);
            let (e_off, cpu_off) = call_guest(
                &mut th_off,
                x_addr,
                exit,
                bits32,
                state_addr,
                0,
                stack_top,
                SENTINEL,
            );

            assert_eq!(e_on, e_off, "exit mismatch (case {idx} bits32={bits32})");
            assert_eq!(
                cpu_on.fault_addr, cpu_off.fault_addr,
                "fault_addr mismatch (case {idx} bits32={bits32})"
            );
            if matches!(e_on, Exit::Boundary(a) if a == exit) {
                assert_eq!(
                    cpu_on.gpr[0] & 0xffff_ffff,
                    cpu_off.gpr[0] & 0xffff_ffff,
                    "return value mismatch (case {idx} bits32={bits32})"
                );
            }
            match kind {
                Kind::Unreadable => {
                    assert_eq!(e_on, Exit::Fault(Fault::PageFault));
                    assert_eq!(cpu_on.fault_addr, target);
                }
                Kind::Undecodable => {
                    assert_eq!(e_on, Exit::Fault(Fault::InvalidOpcode));
                }
                Kind::ExitTarget => {
                    assert_eq!(e_on, Exit::Boundary(target));
                }
                Kind::Unverified => {
                    assert_eq!(e_on, Exit::Boundary(exit));
                    assert_eq!(cpu_on.gpr[0] & 0xffff_ffff, 55);
                }
                Kind::NativeBound => {
                    assert_eq!(e_on, Exit::Boundary(exit));
                    assert_eq!(cpu_on.gpr[0] & 0xffff_ffff, if bits32 { 77 } else { 55 });
                }
            }
            drop(_exec_guard);
        }
    }
}

/// (e) Eight threads, fresh group shape every round on a barrier: right results every round,
/// no deadlock; and a second run with a 9th thread concurrently invalidating the code.
#[test]
fn e_eight_threads_barrier_and_concurrent_invalidation() {
    let _s = serial();
    const THREADS: usize = 8;
    const ROUNDS: usize = 64;
    const STRIDE: u64 = 0x80;

    for &bits32 in testkit::guest_widths() {
        for &with_inval in &[false, true] {
            let base = alloc_region(0x30000, bits32, 0x10000);
            let exit = base + 0xf000;
            let data = base + 0x10000;
            for r in 0..ROUNDS {
                put_bytes(base + r as u64 * STRIDE, &MINGW_LOCK);
                write_u32(data + r as u64 * 64, 0); // state
                write_u32(data + r as u64 * 64 + 4, 0); // init_count
            }

            let shared = SharedJit::new(Config {
                bits32,
                prelock: true,
                ..Config::default()
            });
            shared.lock().add_exit(exit);

            let start_bar = Arc::new(Barrier::new(THREADS));
            let end_bar = Arc::new(Barrier::new(THREADS));
            let winners: Vec<AtomicU32> = (0..ROUNDS).map(|_| AtomicU32::new(0)).collect();
            let stop = AtomicBool::new(false);

            struct StopGuard<'a>(&'a AtomicBool);
            impl Drop for StopGuard<'_> {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Relaxed);
                }
            }

            std::thread::scope(|sc| {
                if with_inval {
                    let shared = shared.clone();
                    let stop = &stop;
                    sc.spawn(move || {
                        let mut k = 0u64;
                        while !stop.load(Ordering::Relaxed) && k < 20_000 {
                            let at = base + (k % ROUNDS as u64) * STRIDE;
                            shared.lock().invalidate(at, STRIDE);
                            k += 1;
                            std::thread::sleep(std::time::Duration::from_micros(50));
                        }
                    });
                }
                for tid in 0..THREADS {
                    let shared = shared.clone();
                    let start_bar = start_bar.clone();
                    let end_bar = end_bar.clone();
                    let winners = &winners;
                    let stop = &stop;
                    let stack_top = data + 0x10000 + (tid as u64 + 1) * 0x1000;
                    sc.spawn(move || {
                        let _stop_guard = (tid == 0).then_some(StopGuard(stop));
                        let mut th = JitThread::new(shared);
                        for (r, won) in winners.iter().enumerate() {
                            let entry = base + r as u64 * STRIDE;
                            let state_addr = data + r as u64 * 64;
                            let init_addr = state_addr + 4;
                            start_bar.wait();
                            let (e, cpu) = call_guest(
                                &mut th,
                                entry,
                                exit,
                                bits32,
                                state_addr,
                                init_addr,
                                stack_top,
                                0,
                            );
                            assert_eq!(e, Exit::Boundary(exit), "tid={tid} r={r} bits32={bits32}");
                            let ret = cpu.gpr[0] & 0xffff_ffff;
                            assert!(
                                matches!(ret, 10 | 21 | 30 | 40),
                                "unexpected ret {ret} (tid={tid} r={r} bits32={bits32})"
                            );
                            if ret == 21 {
                                won.fetch_add(1, Ordering::Relaxed);
                            }
                            end_bar.wait();
                            if tid == 0 {
                                assert_eq!(
                                    read_u32(state_addr),
                                    2,
                                    "state != 2 after round {r} (inval={with_inval} bits32={bits32})"
                                );
                                assert_eq!(
                                    read_u32(init_addr),
                                    1,
                                    "init_count != 1 after round {r} (inval={with_inval} bits32={bits32})"
                                );
                                assert_eq!(
                                    won.load(Ordering::Relaxed),
                                    1,
                                    "winners != 1 after round {r} (inval={with_inval} bits32={bits32})"
                                );
                            }
                        }
                    });
                }
            });
        }
    }
}

/// (f) A nearly full code cache cuts the prelock group short without replacing the cache, and
/// guest results stay right.
#[test]
fn f_nearly_full_code_cache_cuts_group_short() {
    let _s = serial();
    for &bits32 in testkit::guest_widths() {
        // 0x10000 image code + 0x20000 non-image filler + 0x10000 data/stack = 0x40000
        let base = alloc_region(0x40000, bits32, 0x10000);
        let code = base;
        let exit = base + 0xf000;
        let filler = base + 0x10000;
        let data = base + 0x30000;
        let state_addr = data;
        let init_addr = data + 64;
        let stack_top = data + 0x8000;
        put_bytes(code, &MINGW_LOCK);

        // 512 filler slots of 256 bytes each: 60x `add eax, 1` (83 c0 01) + `ret` (c3).
        let mut slot_code = Vec::with_capacity(60 * 3 + 1);
        for _ in 0..60 {
            slot_code.extend([0x83, 0xc0, 0x01]);
        }
        slot_code.push(0xc3);
        for s in 0..512u64 {
            put_bytes(filler + s * 256, &slot_code);
        }

        let shared = SharedJit::new(Config {
            bits32,
            prelock: true,
            cache_bytes: 4 << 20,
            ..Config::default()
        });
        shared.lock().add_exit(exit);
        let mut th = JitThread::new(shared.clone());

        // Fill the 4 MiB cache until less than 1 MiB remains (still well above 256 KiB).
        let mut filled = false;
        'fill: for s in 0..512u64 {
            for k in 0..32u64 {
                let entry = filler + s * 256 + k * 3;
                let (e, _) = call_guest(&mut th, entry, exit, bits32, 0, 0, stack_top, 0);
                assert_eq!(e, Exit::Boundary(exit));
                let st = shared.lock().stats();
                if st.cache_size - st.cache_used < (1 << 20) {
                    assert_eq!(st.cache_replaced, 0, "cache replaced during fill");
                    assert!(
                        st.cache_size - st.cache_used > 256 * 1024,
                        "remaining too low: {}",
                        st.cache_size - st.cache_used
                    );
                    filled = true;
                    break 'fill;
                }
            }
        }
        assert!(filled, "filler did not reach < 1 MiB remaining");

        prelock::test_reset();
        write_u32(state_addr, 2);
        write_u32(init_addr, 0);
        let (e, cpu) = call_guest(
            &mut th, code, exit, bits32, state_addr, init_addr, stack_top, 0,
        );
        assert_eq!(e, Exit::Boundary(exit));
        assert_eq!(cpu.gpr[0] & 0xffff_ffff, 10);
        let c = prelock::test_counts();
        assert!(
            c[prelock::CUT_SHORT] >= 1,
            "expected group cut short (bits32={bits32}): {c:?}"
        );
        assert!(
            jit::block_span_now(&shared.lock(), code + OFF_SLOW).is_none(),
            "cut-short group should not have translated slow (bits32={bits32})"
        );

        // Slow path still runs and produces the right result.
        write_u32(state_addr, 0);
        let (e, cpu) = call_guest(
            &mut th, code, exit, bits32, state_addr, init_addr, stack_top, 0,
        );
        assert_eq!(e, Exit::Boundary(exit));
        assert_eq!(cpu.gpr[0] & 0xffff_ffff, 21);
        assert_eq!(read_u32(state_addr), 2);
        assert_eq!(read_u32(init_addr), 1);
    }
}

/// (g) Walk limits: at most 8 wanted entries (no duplicates, never rip), cycles of jumps end,
/// and chains of unconditional JMPs respect the 16-instruction budget.
#[test]
fn g_walk_limits_cap_cycles_and_jmp_chains() {
    let _s = serial();
    for &bits32 in testkit::guest_widths() {
        let base = alloc_region(0x10000, bits32, 0x10000);
        let mut j = Jit::new(Config {
            bits32,
            prelock: true,
            ..Config::default()
        });

        // 1. Cap at 8 wanted: xchg [rcx], eax followed by 12 distinct `je` targets + `ret`.
        let p1 = base;
        let mut fan = [0x90u8; 0x60];
        fan[0..2].copy_from_slice(&[0x87, 0x01]); // xchg [rcx], eax
        for k in 0..12usize {
            let at = 2 + 2 * k;
            let disp = (0x40 + k) as i8 - (at + 2) as i8;
            fan[at] = 0x74;
            fan[at + 1] = disp as u8;
            fan[0x40 + k] = 0xc3; // ret
        }
        fan[26] = 0xc3; // ret
        put_bytes(p1, &fan);
        let w = prelock::test_wants(&mut j, p1);
        assert_eq!(w.len(), 8, "cap at 8 (bits32={bits32}): {w:x?}");
        let uniq: HashSet<u64> = w.iter().copied().collect();
        assert_eq!(uniq.len(), 8, "no duplicates");
        assert!(!uniq.contains(&p1), "never rip itself");

        // 2a. Unconditional JMP cycle terminates with empty list.
        let p2 = base + 0x100;
        put_bytes(p2, &[0xeb, 0x00, 0xeb, 0xfe]);
        assert!(prelock::test_wants(&mut j, p2).is_empty());

        // 2b. Unconditional JMP cycle inside `straight_has_atomic` terminates with empty list.
        let p3 = base + 0x200;
        put_bytes(p3, &[0x85, 0xc0, 0x74, 0x02, 0xc3, 0x90, 0xeb, 0xfe]);
        assert!(prelock::test_wants(&mut j, p3).is_empty());

        // 2c. Conditional Jcc cycle after an atomic terminates with bounded unique targets.
        let p4 = base + 0x300;
        put_bytes(
            p4,
            &[
                0x87, 0x01, // 0x00: xchg [rcx], eax
                0x74, 0x02, // 0x02: je +2 -> 0x06
                0xc3, 0x90, // 0x04: ret; nop
                0x74, 0x02, // 0x06: je +2 -> 0x0a
                0xc3, 0x90, // 0x08: ret; nop
                0x74, 0xfa, // 0x0a: je -6 -> 0x06
                0xc3, // 0x0c: ret
            ],
        );
        let w4 = prelock::test_wants(&mut j, p4);
        assert!(!w4.is_empty() && w4.len() <= 8, "{w4:x?}");
        assert!(w4.contains(&(p4 + 0x06)));
        assert!(w4.contains(&(p4 + 0x04)));
        assert!(w4.contains(&(p4 + 0x0a)));
        assert!(w4.contains(&(p4 + 0x08)));
        assert_eq!(w4.iter().copied().collect::<HashSet<_>>().len(), w4.len());

        // 3a. Chain of 64 JMPs (> 16-inst budget) stops before the atomic at +0x80.
        let p5 = base + 0x400;
        let mut chain64 = vec![0u8; 64 * 2 + 7];
        for k in 0..64 {
            chain64[2 * k] = 0xeb;
            chain64[2 * k + 1] = 0x00;
        }
        chain64[128..135].copy_from_slice(&[0x87, 0x01, 0x74, 0x02, 0xc3, 0x90, 0xc3]);
        put_bytes(p5, &chain64);
        assert!(prelock::test_wants(&mut j, p5).is_empty());

        // 3b. Short chain of 4 JMPs (within 16-inst budget) reaches the atomic and its Jcc.
        let p6 = base + 0x600;
        let short_chain: [u8; 15] = [
            0xeb, 0x00, 0xeb, 0x00, 0xeb, 0x00, 0xeb, 0x00, // 0x00..0x08: 4x jmp +0
            0x87, 0x01, // 0x08: xchg [rcx], eax
            0x74, 0x02, // 0x0a: je +2 -> 0x0e
            0xc3, 0x90, // 0x0c: ret; nop
            0xc3, // 0x0e: ret
        ];
        put_bytes(p6, &short_chain);
        assert_eq!(prelock::test_wants(&mut j, p6), vec![p6 + 0x0e, p6 + 0x0c]);
    }
}

/// (h) Pure unit tests for `prelock_wants` over hand-assembled bytes: `xchg mem`, and what
/// is none (`lock cmpxchg`, `lock xadd`, `xchg reg, reg`), plus `single_step`, `T1_HEAD`, and non-image guards.
#[test]
fn h_prelock_wants_hand_assembled_exchanges_and_guards() {
    let _s = serial();
    for &bits32 in testkit::guest_widths() {
        let img = alloc_region(0x10000, bits32, 0x10000);
        let non_img = alloc_region(0x10000, bits32, 0);
        let mut j = Jit::new(Config {
            bits32,
            prelock: true,
            ..Config::default()
        });

        // Helper: `0x00: test eax, eax; je +0x0c -> 0x10; ret`, then `body` at 0x10 followed by
        // `je -> 0x20; ret` and `ret` at 0x20.
        let build = |at: u64, body: &[u8]| {
            let mut buf = [0x90u8; 0x30];
            buf[0x00..0x05].copy_from_slice(&[0x85, 0xc0, 0x74, 0x0c, 0xc3]);
            let end = 0x10 + body.len();
            buf[0x10..end].copy_from_slice(body);
            let disp = 0x20i8 - (end + 2) as i8;
            buf[end] = 0x74;
            buf[end + 1] = disp as u8;
            buf[end + 2] = 0xc3;
            buf[0x20] = 0xc3;
            put_bytes(at, &buf);
            (at + 0x10, at + 0x20, at + (end + 2) as u64)
        };

        // xchg [rcx], eax -> atomic
        let p_xchg_mem = img;
        let (t_slow, t_taken, t_fall) = build(p_xchg_mem, &[0x87, 0x01]);
        assert_eq!(
            prelock::test_wants(&mut j, p_xchg_mem),
            vec![t_slow, t_taken, t_fall]
        );

        // `lock cmpxchg [rcx], edx` and `lock xadd [rcx], eax` never write over a change made
        // since the read: nothing to do ahead
        let p_cmpxchg = img + 0x100;
        build(p_cmpxchg, &[0xf0, 0x0f, 0xb1, 0x11]);
        assert!(prelock::test_wants(&mut j, p_cmpxchg).is_empty());
        let p_xadd = img + 0x200;
        build(p_xadd, &[0xf0, 0x0f, 0xc1, 0x01]);
        assert!(prelock::test_wants(&mut j, p_xadd).is_empty());

        // mingw-w64's order (`dtoa_lock`): the read, `cmp eax, 2; je locked`, then the block
        // `test eax, eax; je take` between the read and the exchange: that block too
        let p_two = img + 0x500;
        put_bytes(
            p_two,
            &[
                0x8b, 0x01, 0x83, 0xf8, 0x02, 0x74, 0x09, // mov eax,[rcx]; cmp eax,2; je 0x10
                0x85, 0xc0, 0x74, 0x15, 0xc3, // 0x07: test eax, eax; je 0x20; ret
                0x90, 0x90, 0x90, 0x90, 0xc3, // 0x10: ret
            ],
        );
        put_bytes(
            p_two + 0x20,
            &[0x87, 0x01, 0x85, 0xc0, 0x74, 0x01, 0xc3, 0xc3],
        );
        assert_eq!(
            prelock::test_wants(&mut j, p_two),
            vec![p_two + 0x07, p_two + 0x20, p_two + 0x27, p_two + 0x26]
        );

        // xchg ecx, eax (ModRM reg-reg: 87 c1) -> NOT atomic
        let p_xchg_rr1 = img + 0x300;
        build(p_xchg_rr1, &[0x87, 0xc1]);
        assert!(prelock::test_wants(&mut j, p_xchg_rr1).is_empty());

        // xchg eax, ecx (short opcode: 91) -> NOT atomic
        let p_xchg_rr2 = img + 0x400;
        build(p_xchg_rr2, &[0x91]);
        assert!(prelock::test_wants(&mut j, p_xchg_rr2).is_empty());

        // T1_HEAD key -> empty at once
        assert!(prelock::test_wants(&mut j, p_xchg_mem | T1_HEAD).is_empty());

        // single_step config -> empty at once
        let mut j_step = Jit::new(Config {
            bits32,
            prelock: true,
            single_step: true,
            ..Config::default()
        });
        assert!(prelock::test_wants(&mut j_step, p_xchg_mem).is_empty());

        // The top of the address space (a wild branch target) -> not looked at, no overflow
        for top in [u64::MAX - 7, (1 << 47) - 8, (1 << 32) - 8] {
            if bits32 || top >> 32 != 0 {
                assert!(prelock::test_wants(&mut j, top).is_empty());
            }
        }

        // Outside any mapped image -> empty at once
        build(non_img, &[0x87, 0x01]);
        assert!(prelock::test_wants(&mut j, non_img).is_empty());
    }
}
