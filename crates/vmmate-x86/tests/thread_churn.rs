//! Translation while threads come and go (emu-10, Godot's cold-start crashes): waves of new
//! threads, each with its own emulator on one shared translator, call thousands of small
//! functions nobody has run yet, directly (links) and through registers (the indirect table),
//! in their own order. Every call must come back with the right sum and no fault: a block
//! published, linked or entered before its code is in place shows as a wrong sum, an invalid
//! word (#UD) or a fault at a strange address.

use std::sync::Arc;
use vmmate_x86::jit::{Config, SharedJit};
use vmmate_x86::{CpuState, Emulator, Exit};

/// Guest memory for the test (read/write; the emulator only reads guest code).
struct Region {
    base: u64,
    len: usize,
}

impl Region {
    fn new(len: usize) -> Region {
        // SAFETY: a fresh anonymous mapping, owned by this Region.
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
        assert_ne!(p, libc::MAP_FAILED);
        Region {
            base: p as u64,
            len,
        }
    }

    fn write(&self, off: usize, bytes: &[u8]) {
        assert!(off + bytes.len() <= self.len);
        // SAFETY: inside our mapping.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                (self.base as usize + off) as *mut u8,
                bytes.len(),
            )
        };
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        // SAFETY: our own mapping (no emulator runs any more).
        unsafe { libc::munmap(self.base as *mut libc::c_void, self.len) };
    }
}

/// xorshift64*
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
}

const FUNCS: usize = 24_000;
const FN_SIZE: usize = 32;

/// Function `i`: callee-saved pushes and pops around `ebx += i`, a branch on the low bit (two
/// blocks per function), distinct bytes per function.
fn func(i: u32) -> Vec<u8> {
    let mut f = vec![0x41, 0x57, 0x41, 0x56]; // push r15; push r14
    f.push(0xb8); // mov $i,%eax
    f.extend_from_slice(&i.to_le_bytes());
    f.extend_from_slice(&[0xa8, 0x01]); // test $1,%al
    f.extend_from_slice(&[0x74, 0x02]); // jz +2
    f.extend_from_slice(&[0xff, 0xc3]); // inc %ebx (odd i: +1 more)
    f.extend_from_slice(&[0x01, 0xc3]); // add %eax,%ebx
    f.extend_from_slice(&[0x41, 0x5e, 0x41, 0x5f, 0xc3]); // pop r14; pop r15; ret
    assert!(f.len() <= FN_SIZE);
    f.resize(FN_SIZE, 0xcc);
    f
}

fn expected(i: u32) -> u32 {
    i.wrapping_add(i & 1)
}

#[test]
fn new_threads_run_fresh_translations() {
    let waves: usize = std::env::var("CHURN_WAVES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let per_wave = 8usize;
    let calls = 1500usize;
    let funcs = Region::new(FUNCS * FN_SIZE);
    for i in 0..FUNCS {
        funcs.write(i * FN_SIZE, &func(i as u32));
    }
    // one driver per thread: `call rel32` or `mov $f,%rax; call *%rax`, then the exit (int3,
    // never reached: the exit address is registered)
    let drv_size = calls * 12 + 16;
    let drivers = Region::new(waves * per_wave * drv_size);
    let stacks = Region::new(per_wave * 0x10000);
    let shared = SharedJit::new(Config::default());
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut plans = Vec::new();
    for t in 0..waves * per_wave {
        let off = t * drv_size;
        let base = drivers.base + off as u64;
        let mut code = Vec::with_capacity(drv_size);
        let mut sum = 0u32;
        // later waves reach further into the functions: most calls are first calls
        let span = (FUNCS * (t / per_wave + 1) / waves).max(calls);
        for _ in 0..calls {
            let i = (rng.next() % span as u64) as usize;
            let f = funcs.base + (i * FN_SIZE) as u64;
            sum = sum.wrapping_add(expected(i as u32));
            if rng.next().is_multiple_of(4) {
                code.extend_from_slice(&[0x48, 0xb8]);
                code.extend_from_slice(&f.to_le_bytes());
                code.extend_from_slice(&[0xff, 0xd0]);
            } else {
                let next = base + code.len() as u64 + 5;
                let rel = (f as i64 - next as i64) as i32;
                code.push(0xe8);
                code.extend_from_slice(&rel.to_le_bytes());
            }
        }
        let end = base + code.len() as u64;
        code.push(0xcc);
        drivers.write(off, &code);
        plans.push((base, end, sum));
    }
    let plans = Arc::new(plans);
    let stacks_base = stacks.base;
    for w in 0..waves {
        let hs: Vec<_> = (0..per_wave)
            .map(|k| {
                let shared = shared.clone();
                let plans = plans.clone();
                std::thread::spawn(move || {
                    let (start, end, sum) = plans[w * per_wave + k];
                    let mut emu = Emulator::with_shared(shared);
                    emu.add_exit(end);
                    let mut cpu = CpuState::new();
                    cpu.rip = start;
                    cpu.gpr[4] = stacks_base + (k as u64 + 1) * 0x10000 - 0x100;
                    // SAFETY: guest code and stack are our mappings, alive until the join.
                    let exit = unsafe { emu.run(&mut cpu) };
                    (exit, cpu.rip, cpu.gpr[3] as u32, end, sum)
                })
            })
            .collect();
        for h in hs {
            let (exit, rip, got, end, sum) = h.join().expect("thread");
            assert_eq!(exit, Exit::Boundary(end), "wave {w}: stopped at {rip:#x}");
            assert_eq!(got, sum, "wave {w}: wrong sum");
        }
    }
}
