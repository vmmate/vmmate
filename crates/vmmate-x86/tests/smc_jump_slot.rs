//! V8's lazy WebAssembly compilation on x64 (Signal 8.32): a jump-table slot starts
//! as `jmp <lazy-compile entry>`; the entry pushes the function index and jumps to the
//! WasmCompileLazy builtin, which compiles the function, patches the slot with one 8-byte store
//! (`jmp <code>; int3 x3`) and jumps to the slot again (`jmp r15`). If the slot's translation
//! survives the patch, the thread compiles the same function for ever.
//! Its own test binary: smc and the fault handler are process-wide.

use vmmate_x86::jit::{Config, JitThread, SharedJit, fault, smc};
use vmmate_x86::state::reg;
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Exit};

const SPAN: u64 = 0x10000;

fn map() -> u64 {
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

/// The builtin (`compile`, `entry`) in one 64 KiB span, the jump table (`slot`, `lazy`) and the
/// compiled function (`target`) in the next. `compile` counts in R12 and gives up at 3.
const SRC: &str = "
.globl _entry
_entry:
    call Lslot
    call Lslot
.globl _end
_end:
Lend:
    nop
Lcompile:
    pop %r15
    inc %r12
    cmp $3, %r12
    jae Lend
    lea Ltarget(%rip), %rax
    lea Lslot(%rip), %rdi
    sub %rdi, %rax
    sub $5, %rax
    shl $8, %rax
    or $0xe9, %rax
    movabs $0xcccccc0000000000, %rcx
    or %rcx, %rax
    mov %rax, (%rdi)
    jmp *%rdi
.p2align 16
Lslot:
    .byte 0xe9
    .long Llazy - Lslot - 5
    int3
    int3
    int3
Llazy:
    push $7
    jmp Lcompile
.p2align 6
Ltarget:
    mov $42, %eax
    ret
";

#[test]
fn a_patched_jump_slot_is_not_run_stale() {
    smc::enable();
    fault::install_guest_faults();
    let obj = testkit::assemble(SRC).expect("assemble");
    let code = &obj.text[obj.sym("entry")..];
    let mut stack = vec![0u64; 512];
    let mut failures = Vec::new();
    for (name, cfg) in [
        ("default", Config::default()),
        (
            "unlinked",
            Config {
                link: false,
                ..Config::default()
            },
        ),
    ] {
        let base = map();
        for (i, &c) in code.iter().enumerate() {
            // SAFETY: inside our mapping, written before any translation of it.
            unsafe { std::ptr::write_volatile((base + i as u64) as *mut u8, c) };
        }
        let end = base + (obj.sym("end") - obj.sym("entry")) as u64;
        let j = SharedJit::new(cfg);
        j.lock().add_exit(end);
        let mut th = JitThread::new(j.clone());
        let mut cpu = CpuState::new();
        cpu.rip = base;
        cpu.gpr[reg::RSP] = stack.as_mut_ptr() as u64 + 8 * 500;
        // SAFETY: the code lies in our mapping, the stack is ours.
        let e = unsafe { th.run(&mut cpu) };
        if e != Exit::Boundary(end) || cpu.gpr[reg::RAX] != 42 || cpu.gpr[reg::R12] != 1 {
            failures.push(format!(
                "[{name}] {e:?} eax {} compiles {} (a stale slot compiles again)",
                cpu.gpr[reg::RAX],
                cpu.gpr[reg::R12]
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
