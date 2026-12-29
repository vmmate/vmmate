//! LOCK BTS/BTR/BTC, LOCK NEG and LOCK NOT on memory run
//! inline as LSE atomics, and a locked operand that is misaligned but inside one aligned 16-byte
//! granule takes the LSE atomic (FEAT_LSE2) instead of the interpreter helper; one that
//! crosses a granule still takes the helper. The JIT's results
//! (memory, CF/SF/ZF captured with SETcc) equal the interpreter's, and the blocks hold the LSE
//! forms.

#![cfg(target_arch = "aarch64")]

use std::sync::atomic::Ordering;
use vmmate_x86::jit::{self, Config, SharedJit};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

/// A fresh read-write mapping of `len` bytes, unmapped on drop.
struct Map {
    p: *mut libc::c_void,
    len: usize,
}

impl Map {
    fn new(len: usize) -> Map {
        // SAFETY: a fresh anonymous mapping, unmapped by drop.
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
        Map { p, len }
    }

    fn addr(&self) -> u64 {
        self.p as u64
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        // SAFETY: the mapping made in new; nothing uses it any more.
        unsafe { libc::munmap(self.p, self.len) };
    }
}

const SRC: &str = ".globl _f\n_f:\n\
    lock btsl $3,0x05(%rsi)\nsetc %al\n\
    lock btrq $40,0x10(%rsi)\nsetc %bl\n\
    mov $77,%ecx\nlock btcw %cx,0x20(%rsi)\nsetc %cl\n\
    mov $-3,%edx\nlock btsl %edx,0x40(%rsi)\nsetc %dl\n\
    mov $1000,%r9\nlock btrq %r9,0x48(%rsi)\nsetc %r9b\n\
    lock negl 0x51(%rsi)\nsetc %r8b\nsets %r10b\nsete %r11b\n\
    lock notw 0x62(%rsi)\n\
    lock incl 0x71(%rsi)\n\
    lock addq $5,0x83(%rsi)\n\
    lock negb 0x90(%rsi)\nsetc %r12b\n\
    lock incl 0x9e(%rsi)\n\
    lock btsl $3,0xae(%rsi)\nsetc %r13b\n\
    _fe:\n";

/// Bytes of the pattern the code works on (BTRQ 1000 reaches 0x48 + 125 = 0xc5).
const DATA: usize = 0x200;

/// The JIT's blocks: (guest start, guest end, the A64 words).
type Blocks = Vec<(u64, u64, Vec<u32>)>;

/// Run `SRC` in `mode` on a fresh copy of the pattern: (memory, gprs, the JIT's blocks).
fn run(mode: Mode) -> (Vec<u8>, [u64; 16], Blocks) {
    let obj = testkit::assemble(SRC).expect("assemble");
    let text = &obj.text[obj.sym("f")..obj.sym("fe")];
    let code = Map::new(0x4000);
    // SAFETY: the fresh page, larger than the code.
    unsafe { std::ptr::copy_nonoverlapping(text.as_ptr(), code.p as *mut u8, text.len()) };
    let mem = Map::new(0x4000);
    let base = mem.addr() + 0x100;
    let data = |k: usize| (k as u8).wrapping_mul(37).wrapping_add(11);
    // SAFETY: inside the mapping.
    unsafe {
        for k in 0..DATA {
            *((base as usize + k) as *mut u8) = data(k);
        }
    }
    let shared = SharedJit::new(Config::default());
    let mut emu = match mode {
        Mode::Jit => Emulator::with_shared(shared.clone()),
        _ => Emulator::with_config(mode, Config::default()),
    };
    let entry = code.addr();
    emu.add_exit(entry + text.len() as u64);
    let mut cpu = CpuState::new();
    cpu.rip = entry;
    cpu.gpr[6] = base;
    cpu.gpr[4] = mem.addr() + 0x3000;
    // SAFETY: the code reads and writes the data mapping alone.
    let exit = unsafe { emu.run(&mut cpu) };
    assert!(matches!(exit, Exit::Boundary(_)), "{mode:?}: {exit:?}");
    drop(emu);
    let blocks = if matches!(mode, Mode::Jit) {
        jit::test_block_code(&shared.lock())
    } else {
        Vec::new()
    };
    // SAFETY: inside the mapping.
    let out = unsafe { std::slice::from_raw_parts(base as *const u8, DATA).to_vec() };
    (out, cpu.gpr, blocks)
}

#[test]
fn locked_bit_neg_not_and_misaligned_match_the_interpreter() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let split0 = vmmate_x86::mem::SPLIT_LOCKS[0].load(Ordering::Relaxed);
    let (mi, gi, _) = run(Mode::Interp);
    let (mj, gj, blocks) = run(Mode::Jit);
    assert_eq!(mi, mj, "memory");
    for r in [0usize, 1, 2, 3, 8, 9, 10, 11, 12, 13] {
        assert_eq!(gi[r] & 0xff, gj[r] & 0xff, "r{r}'s low byte");
    }
    let words: Vec<u32> = blocks.iter().flat_map(|b| b.2.iter().copied()).collect();
    let has = |want: u32| words.iter().any(|&w| w & 0xffe0_fc00 == want);
    // the whole element (it faults where x86's does): LDSETAL w, LDCLRAL x, LDEORALH (BTCW)
    assert!(has(0xb8e0_3000), "LDSETAL w");
    assert!(has(0xf8e0_1000), "LDCLRAL x");
    assert!(!has(0x38e0_3000), "no byte LDSETALB");
    // LOCK NOTW: LDEORALH; LOCK NEGL: CASAL (32-bit); the misaligned LOCK INCL: LDADDAL
    assert!(has(0x78e0_2000), "LDEORALH");
    assert!(has(0x88e0_fc00), "CASAL w");
    assert!(has(0xb8e0_0000), "LDADDAL w");
    // only LOCK INCL 0x9e(%rsi) and LOCK BTSL 0xae(%rsi) cross a 16-byte granule: two split
    // locks in each mode (the JIT's through the helper); the operands inside a granule are none
    assert_eq!(
        vmmate_x86::mem::SPLIT_LOCKS[0].load(Ordering::Relaxed),
        split0 + 4
    );
}
