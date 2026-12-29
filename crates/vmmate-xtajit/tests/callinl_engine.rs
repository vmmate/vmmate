//! CALLINL's big leaves with the x64 Config the engine runs (`x64_config`, an unset
//! environment: CALLINL and its big leaves on, with NZCV-CARRIER, STATEMAP, FLAGS2, YWB, FLAGX,
//! REGION, the MMX levers and LOOPSTEADY), as process_jit builds it, hardware-TSO fallback
//! included. The tests are vmmate-x86's (callinl_big/common.rs).

#[path = "../../vmmate-x86/tests/callinl_big/common.rs"]
mod common;

use vmmate_x86::jit::{CALL_INLINE_BIG, Config, Tso};

/// The engine's x64 Config alone.
fn configs() -> Vec<(String, Config)> {
    let mut c = vmmate_xtajit::x64_config();
    if c.tso == Tso::Hardware && !vmmate_x86::jit::enable_hw_tso() {
        c.tso = Tso::Rcpc;
    }
    assert!(
        c.call_inline && c.call_inline_big == CALL_INLINE_BIG && c.flags2 && c.statemap,
        "the engine's Config runs CALLINL with big leaves: {c:?}"
    );
    vec![("engine".to_string(), c)]
}

/// OPT-X64 Item 2: x64_config enables CALL_INLINE_BIG >= 134 and post-Inl::Ret tail
/// fusion (caller + 63-instruction AVX2 leaf + 12-instruction epilogue -> 1 single block),
/// while i386_config keeps call_inline_big == 0.
#[test]
fn engine_callinl_x64_cap_tail_fusion_and_i386_zero() {
    if [
        "VMMATE_X86_CALLINL",
        "VMMATE_X86_CALLINL_BIG",
        "VMMATE_X86_CALLINL_TAIL",
    ]
    .iter()
    .any(|k| std::env::var_os(k).is_some())
    {
        return;
    }
    let x64 = vmmate_xtajit::x64_config();
    let i386 = vmmate_xtajit::i386_config();
    assert!(
        CALL_INLINE_BIG == 136 && x64.call_inline_big == CALL_INLINE_BIG,
        "x64_config call_inline_big={} (const {}) must be 136",
        x64.call_inline_big,
        CALL_INLINE_BIG
    );
    assert!(
        x64.call_inline_tail,
        "x64_config must enable call_inline_tail"
    );
    assert_eq!(
        i386.call_inline_big, 0,
        "i386_config must keep call_inline_big == 0"
    );
    assert!(
        !i386.call_inline_tail,
        "i386_config must keep call_inline_tail == false"
    );

    // Caller -> 63-inst AVX2 leaf -> 12-inst AVX2 epilogue ending in RET: must fuse into ONE
    // single block ending in host RET (`ret x10`), eliminating the post-Inl::Ret link slot and
    // the epilogue block split.
    const RET_T1: u32 = 0xd65f_0140;
    let mut cfg = x64;
    if cfg.tso == Tso::Hardware && !vmmate_x86::jit::enable_hw_tso() {
        cfg.tso = Tso::Rcpc;
    }
    let mut leaf = String::from("Ls:");
    for _ in 0..62 {
        leaf += " vpaddw %ymm1,%ymm0,%ymm0;";
    }
    leaf += " ret";
    let caller = "vmovdqu (%rcx),%ymm0; vmovdqu 32(%rcx),%ymm1; vpxor %ymm6,%ymm6,%ymm6; lea (%rdx,%rdx,2),%r10; call Ls; vextracti128 $1,%ymm0,%xmm2; vpaddw %xmm2,%xmm0,%xmm0; vpshufd $0x4e,%xmm0,%xmm2; vpaddw %xmm2,%xmm0,%xmm0; vmovd %xmm0,%eax; vzeroupper; ret";
    let src = format!(
        "_p0:\n{}\n{}\n_e:\n",
        caller.replace("; ", "\n"),
        leaf.replace("; ", "\n")
    );
    let obj = vmmate_x86::testkit::assemble(&src).expect("assemble");
    let code = obj.func("p0");

    vmmate_x86::jit::fault::install_guest_faults();
    let _g = vmmate_x86::testkit::lock();
    let w = vmmate_x86::testkit::window();
    // SAFETY: testkit window under lock.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, vmmate_x86::testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        assert_eq!(
            libc::mprotect(
                w.code as *mut libc::c_void,
                vmmate_x86::testkit::CODE_REGION,
                libc::PROT_READ
            ),
            0
        );
    }
    let mut jit = vmmate_x86::jit::Jit::new(cfg);
    let words = vmmate_x86::jit::codegen_words_in_place(&mut [&mut jit], w.code)
        .remove(0)
        .expect("translates");
    // SAFETY: restore RW on testkit code window.
    unsafe {
        assert_eq!(
            libc::mprotect(
                w.code as *mut libc::c_void,
                vmmate_x86::testkit::CODE_REGION,
                libc::PROT_READ | libc::PROT_WRITE
            ),
            0
        );
    }
    // If the 12-inst post-Inl::Ret tail was fused into the caller block, the block ends with the
    // caller's own RET (`ret x10`, 0xd65f_0140); if split at Inl::Ret (633ae38900), there is no
    // host RET in the first block (it exits via a link stub to the epilogue).
    assert!(
        words.contains(&RET_T1),
        "expected caller+leaf+epilogue to fuse into one block ending in ret x10 ({} words)",
        words.len()
    );
}
