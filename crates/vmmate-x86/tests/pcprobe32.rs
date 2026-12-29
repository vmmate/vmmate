//! PC probes in i386 code: a probe in a 32-bit block logs the 32-bit registers. Needs
//! the i386 window, as tests/i386_jit.rs; its own binary because probes are process-wide.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use vmmate_x86::Mode;
use vmmate_x86::jit::{Config, fault, probe};
use vmmate_x86::testkit::{self, Case, Snap};

#[test]
fn a_probe_logs_an_i386_hit() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let obj = testkit::assemble(".code32\n_p:\nmov $0x1234,%eax\n_q:\nadd $1,%eax\n_e:\n")
        .expect("assemble");
    let code = &obj.text[obj.sym("p")..obj.sym("e")];
    let w = testkit::window32();
    let pc = w.code + (obj.sym("q") - obj.sym("p")) as u64;
    assert!(
        probe::install(probe::parse(&format!("{pc:#x}:eax:0:0:ret=0")).unwrap()),
        "probes decided before this test"
    );
    let mut snap = Snap::default();
    snap.gpr[4] = w.data + 0x8000;
    snap.rflags = 0x202;
    snap.mxcsr = 0x1f80;
    let data = vec![0u8; 0x100];
    let case = Case {
        name: "pcprobe32",
        code,
        data: &data,
        snap,
        flag_mask: 0,
    };
    let (out, _) = testkit::run_emulated32(&case, Mode::Jit, Config::default()).expect("run");
    assert_eq!(out.gpr[0], 0x1235);
    let log = probe::take_captured();
    assert_eq!(log.len(), 1, "{log:#?}");
    assert!(
        log[0].contains(&format!("probe {pc:#x} hit 1/64")),
        "{}",
        log[0]
    );
    assert!(log[0].contains(" eax=0x1234 "), "{}", log[0]);
    assert!(!log[0].contains(" rax="), "{}", log[0]);
}
