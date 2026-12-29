//! Shared by the look-ahead tests (flags_calls_smc.rs, flags_calls_noslot.rs,
//! flags_calls_i386.rs): a caller whose Jcc target, a host page away, is read only by the
//! translator's flag look-ahead until the target is rewritten to read CF.
#![allow(dead_code, reason = "each test binary uses a part of it")]

use vmmate_x86::jit::{Config, smc};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

pub const SPAN: u64 = 0x10000;

/// `entry`: CF from the cmp is read only at the Jcc's target (the fall-through writes every
/// flag); the target, a host page away, starts with a full flag writer.
pub const SRC: &str = "
.globl _entry
_entry:
    cmp %rbx, %rax
    jne Ltarget
    add $0, %ecx
.globl _end
_end:
    nop
.p2align 15
.globl _target
_target:
Ltarget:
    sub $0x28, %rsp
    add $0x28, %rsp
    int3
";

/// The same in a loop of 200 rounds (a tier-2 region), the Jcc its side exit; DEC keeps CF.
pub const LOOP: &str = "
.globl _entry
_entry:
    mov $200, %r10d
1:
    cmp %rbx, %rax
    jne Ltarget
    dec %r10d
    jnz 1b
.globl _end
_end:
    nop
.p2align 15
.globl _target
_target:
Ltarget:
    sub $0x28, %rsp
    add $0x28, %rsp
    int3
";

/// `setb %dl` (the same bytes in 32- and 64-bit code), written over the target's first
/// instruction.
pub const SETB_DL: [u8; 3] = [0x0f, 0x92, 0xc2];

/// Three spans of fresh read/write memory, the first span-aligned address in them (`at`: a
/// fixed address instead, Linux only).
pub fn map(at: Option<u64>) -> u64 {
    if let Some(a) = at {
        return vmmate_x86::testkit::map_fixed(a, 3 * SPAN as usize)
            .unwrap_or_else(|| panic!("{a:#x} is taken"))
            .next_multiple_of(SPAN);
    }
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            3 * SPAN as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    (m as u64).next_multiple_of(SPAN)
}

/// A plain store of `bytes` at `at` (no invalidate call; a tracked page faults and the smc
/// handler resolves it).
pub fn store(at: u64, bytes: &[u8]) {
    for (i, &c) in bytes.iter().enumerate() {
        // SAFETY: inside one of our mappings.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, c) };
    }
}

/// Write `bytes` at `at` the way another process does, with no fault in this one (a Mach
/// write through the task port, `process_vm_writev`): true when it landed. A page we
/// write-protected refuses it, which is what lets the K5.9 code word stay clean.
#[cfg(target_os = "macos")]
pub fn write_unfaulted(at: u64, bytes: &[u8]) -> bool {
    unsafe extern "C" {
        static mach_task_self_: u32;
        fn mach_vm_write(task: u32, address: u64, data: usize, cnt: u32) -> i32;
    }
    // SAFETY: our own task; `bytes` is a live buffer of that length.
    unsafe {
        mach_vm_write(
            mach_task_self_,
            at,
            bytes.as_ptr() as usize,
            bytes.len() as u32,
        ) == 0
    }
}

#[cfg(target_os = "linux")]
pub fn write_unfaulted(at: u64, bytes: &[u8]) -> bool {
    let local = libc::iovec {
        iov_base: bytes.as_ptr() as *mut libc::c_void,
        iov_len: bytes.len(),
    };
    let remote = libc::iovec {
        iov_base: at as *mut libc::c_void,
        iov_len: bytes.len(),
    };
    // SAFETY: our own process; the local buffer is live, the remote range is checked by the
    // kernel (EFAULT on a page that is not writable).
    unsafe {
        libc::process_vm_writev(libc::getpid(), &local, 1, &remote, 1, 0) == bytes.len() as isize
    }
}

/// The current bytes at `at`.
pub fn bytes_at(at: u64, n: usize) -> Vec<u8> {
    // SAFETY: inside one of our mappings.
    (0..n)
        .map(|i| unsafe { std::ptr::read_volatile((at + i as u64) as *const u8) })
        .collect()
}

/// `src` (64-bit, or 32-bit code with `bits32`) placed in its own mapping, run by one
/// emulator; exits at `_end` and 3 bytes into `_target` (after `setb %dl`).
pub struct Case {
    pub base: u64,
    pub end: u64,
    pub target: u64,
    pub emu: Emulator,
    bits32: bool,
}

impl Case {
    pub fn new(src: &str, cfg: Config, at: Option<u64>) -> Case {
        let src = if cfg.bits32 {
            format!(
                ".code32\n{}",
                src.replace("%r", "%e").replace("%e10d", "%esi")
            )
        } else {
            src.to_string()
        };
        let obj = testkit::assemble(&src).expect("assemble");
        let code = &obj.text[obj.sym("entry")..];
        let base = map(at);
        store(base, code);
        let end = base + (obj.sym("end") - obj.sym("entry")) as u64;
        let target = base + (obj.sym("target") - obj.sym("entry")) as u64;
        let ps = smc::page_size();
        assert_ne!(target & !(ps - 1), base & !(ps - 1));
        assert_ne!(target & !(ps - 1), (end + 15) & !(ps - 1));
        let mut emu = Emulator::with_config(Mode::Jit, cfg);
        emu.add_exit(end);
        emu.add_exit(target + 3);
        Case {
            base,
            end,
            target,
            emu,
            bits32: cfg.bits32,
        }
    }

    /// The target's host page.
    pub fn page(&self) -> (u64, u64) {
        let ps = smc::page_size();
        let p = self.target & !(ps - 1);
        (p, p + ps)
    }

    /// Run from the entry with rax, rbx and CF clear: the exit and the state.
    pub fn go(&mut self, rax: u64, rbx: u64) -> (Exit, CpuState) {
        let mut cpu = CpuState::new();
        cpu.rip = self.base;
        cpu.bits32 = self.bits32 as u64;
        cpu.gpr[0] = rax;
        cpu.gpr[3] = rbx;
        cpu.set_rflags(0x202);
        // SAFETY: the code lies in our mapping; it touches no memory.
        let e = unsafe { self.emu.run(&mut cpu) };
        (e, cpu)
    }
}
