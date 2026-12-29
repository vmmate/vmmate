//! Debug tool: run AT&T snippets under Rosetta and in the emulator, print both final states.
//! `cargo run -p vmmate-x86 --example x86probe -- 'mov $5,%eax; cmpxchg %edx,%ecx' ...`
//! (`VMMATE_X86_SEED` picks the random start state.)

use vmmate_x86::Mode;
use vmmate_x86::jit::Config;
use vmmate_x86::testkit::{self, Case, Oracle, Rng};

fn main() {
    let seed: u64 = std::env::var("VMMATE_X86_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let _g = testkit::lock();
    let mut o = Oracle::start().expect("oracle");
    for body in std::env::args().skip(1) {
        println!("== {body}");
        let obj = testkit::assemble(&format!("_p:\n{}\n_e:\n", body.replace("; ", "\n")))
            .expect("assemble");
        let code = obj.func("p");
        let mut rng = Rng(seed * 0x9e37_79b9 + code.len() as u64);
        let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
        let snap = testkit::random_snap(&mut rng, data.len() as u64);
        let want = match o.run(code, &data, &snap) {
            Ok(w) => w,
            Err(sig) => {
                println!("oracle : signal {sig}");
                continue;
            }
        };
        println!("start  : gpr {:x?} rflags {:#x}", snap.gpr, snap.rflags);
        println!("oracle : gpr {:x?} rflags {:#x}", want.0.gpr, want.0.rflags);
        for (n, m) in [("interp", Mode::Interp), ("jit", Mode::Jit)] {
            let case = Case {
                name: "probe",
                code,
                data: &data,
                snap,
                flag_mask: u64::MAX,
            };
            match testkit::run_emulated(&case, m, Config::default()) {
                Ok(got) => {
                    println!("{n:7}: gpr {:x?} rflags {:#x}", got.0.gpr, got.0.rflags);
                    print!("{}", testkit::diff(&want, &got, 0xcd5));
                }
                Err(f) => println!("{n}: fault {f:?}"),
            }
        }
    }
}
