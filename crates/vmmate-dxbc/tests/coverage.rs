//! Opcode coverage: every SM4/SM5 opcode in the generated table is run through the
//! translator in a synthetic shader (tests/shaders/probe.rs). The supported set is
//! pinned so adding or losing an opcode is a visible change; the full table (with each
//! rejection's reason) is printed with `--nocapture`.

mod shaders;

use shaders::probe::{Probe, probe};
use vmmate_dxbc::msl::{Options, translate, translate_with};
use vmmate_dxbc::opcodes::OPCODES;

/// Opcodes the translator accepts (in opcode order).
#[rustfmt::skip]
const SUPPORTED: &[&str] = &[
    "add", "and", "break", "breakc", "case", "continue", "continuec", "default",
    "deriv_rtx", "deriv_rty", "discard", "div", "dp2", "dp3", "dp4", "else", "endif",
    "endloop", "endswitch", "eq", "exp", "frc", "ftoi", "ftou", "ge", "iadd", "if", "ieq",
    "ige", "ilt", "imad", "imax", "imin", "imul", "ine", "ineg", "ishl", "ishr", "itof",
    "ld", "ld_ms", "log", "loop", "lt", "mad", "min", "max", "mov", "movc", "mul", "ne",
    "nop", "not", "or", "resinfo", "ret", "retc", "round_ne", "round_ni", "round_pi",
    "round_z", "rsq", "sample", "sample_c", "sample_c_lz", "sample_l", "sample_d",
    "sample_b", "sqrt", "switch", "sincos", "udiv", "ult", "uge", "umul", "umad", "umax", "umin",
    "ushr", "utof", "xor", "lod", "gather4", "sample_info", "bufinfo", "deriv_rtx_coarse",
    "deriv_rtx_fine", "deriv_rty_coarse", "deriv_rty_fine", "gather4_c", "gather4_po",
    "gather4_po_c", "rcp", "f32tof16", "f16tof32", "countbits", "firstbit_hi",
    "firstbit_lo", "firstbit_shi", "ubfe", "ibfe", "bfi", "bfrev", "swapc", "ld_uav_typed",
    "store_uav_typed", "ld_raw", "store_raw", "ld_structured", "store_structured",
    "atomic_and", "atomic_or", "atomic_xor", "atomic_cmp_store", "atomic_iadd", "atomic_imax",
    "atomic_imin", "atomic_umax", "atomic_umin", "imm_atomic_iadd", "imm_atomic_and",
    "imm_atomic_or", "imm_atomic_xor", "imm_atomic_exch", "imm_atomic_cmp_exch",
    "imm_atomic_imax", "imm_atomic_imin", "imm_atomic_umax", "imm_atomic_umin", "sync",
];

#[test]
fn opcode_coverage_is_pinned() {
    let mut supported = Vec::new();
    let mut table = String::from("| opcode | status |\n|---|---|\n");
    for op in OPCODES.iter() {
        let status = match probe(op) {
            Probe::Declaration(what) => format!("n/a ({what})"),
            Probe::Shader(bytes) => match translate(&bytes) {
                Ok(_) => {
                    supported.push(op.name);
                    "supported".to_string()
                }
                Err(e) => format!("rejected: {e}"),
            },
        };
        table.push_str(&format!("| {} | {status} |\n", op.name));
    }
    eprintln!("{table}");
    eprintln!("{} supported", supported.len());
    assert_eq!(supported, SUPPORTED, "supported opcode set changed");
}

/// Opcodes that translate only with the executor's VMMATE_DXBC_NEXT options.
const NEXT_ONLY: &[&str] = &["imm_atomic_alloc", "imm_atomic_consume"];

#[test]
fn next_options_add_exactly_the_next_opcodes() {
    let next = Options {
        append_consume: true,
        ..Default::default()
    };
    let mut added = Vec::new();
    for op in OPCODES.iter() {
        if let Probe::Shader(bytes) = probe(op) {
            match (
                translate(&bytes).is_ok(),
                translate_with(&bytes, next).is_ok(),
            ) {
                (true, false) => panic!("{} translates only without the next options", op.name),
                (false, true) => added.push(op.name),
                _ => {}
            }
        }
    }
    assert_eq!(added, NEXT_ONLY);
}
