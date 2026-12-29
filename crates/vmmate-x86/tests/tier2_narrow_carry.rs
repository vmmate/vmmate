//! Tier 2 derives NZCV for an 8/16/32/64-bit ADC or SBB record (lower.rs
//! ensure_nz, from the carry in that res, the kept first operand and the source give back), so a
//! flag reader after a narrow ADC/SBB no longer stops the region there. Each case runs a loop
//! over a table of operands and carry-ins, stores what SETO, SETC, SETS, SETZ, SETL and SETBE
//! read after the ADC/SBB, and must end as the interpreter does, with a region installed. A JO
//! right after the ADC/SBB goes to a JRCXZ, which tier 2 does not lower: the region leaves there
//! with the record live, and tier 1 reads every flag.

use vmmate_x86::Mode;
use vmmate_x86::jit::{Config, tier2_log, tier2_stats};
use vmmate_x86::testkit::{self, Case, Snap};

const ARITH_FLAGS: u64 = 0x8d5;

/// (name, the loads of a and b, the ADC/SBB).
const CASES: &[(&str, &str, &str)] = &[
    (
        "adc8",
        "movzbl (%rsi),%eax; movzbl 8(%rsi),%edx",
        "adc %dl,%al",
    ),
    (
        "sbb8",
        "movzbl (%rsi),%eax; movzbl 8(%rsi),%edx",
        "sbb %dl,%al",
    ),
    (
        "adc16",
        "movzwl (%rsi),%eax; movzwl 8(%rsi),%edx",
        "adc %dx,%ax",
    ),
    (
        "sbb16",
        "movzwl (%rsi),%eax; movzwl 8(%rsi),%edx",
        "sbb %dx,%ax",
    ),
    (
        "adc32",
        "mov (%rsi),%eax; mov 8(%rsi),%edx",
        "adc %edx,%eax",
    ),
    (
        "sbb32",
        "mov (%rsi),%eax; mov 8(%rsi),%edx",
        "sbb %edx,%eax",
    ),
    (
        "adc64",
        "mov (%rsi),%rax; mov 8(%rsi),%rdx",
        "adc %rdx,%rax",
    ),
    (
        "sbb64",
        "mov (%rsi),%rax; mov 8(%rsi),%rdx",
        "sbb %rdx,%rax",
    ),
];

/// 200 entries of 32 bytes at data 0x100: a at +0, b at +8 (every width reads its own bytes),
/// the carry-in compare's pair at +16, and at +18 the JRCXZ's count (never 0). On overflow the
/// side path's tier-1 code stores the flags at +16 of the output entry.
fn kernel(load: &str, op: &str) -> Vec<u8> {
    let body = format!(
        "mov $200,%r10d; lea 0x100(%rbx),%rsi; lea 0x2000(%rbx),%rdi; \
         1: {load}; movzbl 16(%rsi),%r8d; movzbl 17(%rsi),%r9d; movzbl 18(%rsi),%ecx; \
         cmp %r9b,%r8b; {op}; jo 3f; \
         2: seto 0(%rdi); setc 1(%rdi); sets 2(%rdi); setz 3(%rdi); setl 4(%rdi); setbe 5(%rdi); \
         mov %rax,8(%rdi); add $32,%rsi; add $32,%rdi; dec %r10d; jnz 1b; jmp 4f; \
         3: jrcxz 2b; seto 16(%rdi); setc 17(%rdi); sets 18(%rdi); setz 19(%rdi); \
         setl 20(%rdi); setbe 21(%rdi); jmp 2b; 4: nop"
    );
    let src = format!(".text\n_p:\n{}\n_e:\n", body.replace("; ", "\n"));
    testkit::assemble(&src)
        .expect("assemble")
        .func("p")
        .to_vec()
}

#[test]
fn flags_after_a_narrow_adc_or_sbb_are_exact_in_a_region() {
    vmmate_x86::jit::fault::install_guest_faults();
    let _g = testkit::lock();
    // each edge pair (0, 1, 0x7f.., 0x80.., all ones) runs with both carry-ins, plus a spread
    let edges: [u64; 6] = [
        0,
        1,
        0x7f7f_7f7f_7f7f_7f7f,
        0x8080_8080_8080_8080,
        u64::MAX,
        0x7fff_ffff_ffff_ffff,
    ];
    let mut data = vec![0u8; 0x6000];
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    for i in 0..200usize {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let (a, b) = if i < 72 {
            (edges[i % 6], edges[(i / 6) % 6])
        } else {
            (x, x.rotate_left(17) ^ 0x5555)
        };
        let e = &mut data[0x100 + 32 * i..0x120 + 32 * i];
        e[..8].copy_from_slice(&a.to_le_bytes());
        e[8..16].copy_from_slice(&b.to_le_bytes());
        if i < 72 {
            e[16] = 0;
            e[17] = (i / 36) as u8;
        } else {
            e[16] = (i % 2) as u8;
            e[17] = ((i / 2) % 2) as u8;
        }
        e[18] = 1;
    }
    let w = testkit::window();
    for &(name, load, op) in CASES {
        let code = kernel(load, op);
        let mut s = Snap {
            rflags: 0x202,
            mxcsr: 0x1f80,
            ..Snap::default()
        };
        s.gpr[3] = w.data;
        s.gpr[4] = w.data + 0x8000;
        let c = Case {
            name: "tier2_narrow_carry",
            code: &code,
            data: &data,
            snap: s,
            flag_mask: ARITH_FLAGS,
        };
        let want = testkit::run_emulated(&c, Mode::Interp, Config::default()).expect("interp");
        for levers in [
            "",
            "fault_flags",
            "nzcv_carrier",
            "every,ic,fault_flags,x87_t1,flaginl",
        ] {
            let mut cfg = Config::default()
                .with_levers(levers)
                .unwrap_or_else(|| panic!("unknown lever in {levers}"));
            cfg.tier2 = 2;
            let before = tier2_stats().regions;
            let got = testkit::run_emulated(&c, Mode::Jit, cfg).expect("jit");
            let d = testkit::diff(&want, &got, ARITH_FLAGS);
            assert!(d.is_empty(), "{name} [{levers}]: {d}\n{:#?}", tier2_log());
            assert!(
                tier2_stats().regions > before,
                "{name} [{levers}]: no region\n{:#?}",
                tier2_log()
            );
        }
    }
}
