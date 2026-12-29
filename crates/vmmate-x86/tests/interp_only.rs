//! The JIT's interpreter-only debugging mode (`Config::interp_only`: every non-branch
//! instruction through the interpreter helper) agrees with the normal JIT on stack-pointer and
//! frame code (push/pop, mov from/to RSP, calls), which the random tests do not generate.

use vmmate_x86::Mode;
use vmmate_x86::jit::Config;
use vmmate_x86::testkit::{self, Case, Snap};

#[test]
fn interp_only_matches_jit_on_frames() {
    let _g = testkit::lock();
    let src = "
        .globl _f
        _f:
        movq %rsp, %r12
        pushq %rbp
        movq %rsp, %rbp
        pushq %rsi
        subq $0x18, %rsp
        movq %rbp, %rax
        movq 8(%rbp), %rbx
        leaq 0xb0(%rbp), %rcx
        movq %rcx, 4(%rsp)
        call 1f
        jmp 2f
    1:  movq %rsp, %rdx
        ret
    2:  addq $0x18, %rsp
        popq %rsi
        popq %rbp
        subq %rsp, %r12
    ";
    let obj = testkit::assemble(src).expect("assemble");
    let code = obj.func("f");
    let w = testkit::window();
    let data = vec![0u8; 4096];
    let mut snap = Snap::default();
    snap.gpr[4] = w.data + 2048;
    snap.gpr[5] = 0x1111;
    snap.gpr[6] = 0x2222;
    let case = Case {
        name: "frames",
        code,
        data: &data,
        snap,
        flag_mask: 0,
    };
    let jit = testkit::run_emulated(&case, Mode::Jit, Config::default()).expect("jit");
    let only = testkit::run_emulated(
        &case,
        Mode::Jit,
        Config {
            interp_only: true,
            ..Config::default()
        },
    )
    .expect("interp_only");
    let d = testkit::diff(&jit, &only, 0);
    assert!(d.is_empty(), "interp_only differs from the JIT:\n{d}");
}
