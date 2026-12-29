//! Debug tool: translate an AT&T snippet with the JIT and print the generated AArch64 code.
//! `cargo run -p vmmate-x86 --example jitdump -- 'xor %eax,%eax; 1: add %rcx,%rax; dec %rcx; jnz 1b'`
//! (needs clang and objdump; set `VMMATE_X86_TSO=rcpc|acqrel|fence` to pick an ordering.)

use std::process::Command;

use vmmate_x86::jit::{Config, Tso};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Mode};

fn main() {
    let body = std::env::args().nth(1).unwrap_or_else(|| "nop".into());
    let tso = match std::env::var("VMMATE_X86_TSO").as_deref() {
        Ok("rcpc") => Tso::Rcpc,
        Ok("acqrel") => Tso::AcqRel,
        Ok("fence") => Tso::Fence,
        _ => Tso::None,
    };
    let obj =
        testkit::assemble(&format!("_p:\n{}\n_e:\n", body.replace("; ", "\n"))).expect("assemble");
    let code = obj.func("p");
    let _g = testkit::lock();
    let w = testkit::window();
    // SAFETY: window owned under the lock.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len()) };
    // Capture the dump: run a child of ourselves? Simpler: the JIT prints to stderr when
    // VMMATE_X86_JIT_DUMP is set; re-exec with it and post-process.
    if std::env::var_os("VMMATE_X86_JIT_DUMP").is_none() {
        let me = std::env::current_exe().expect("exe");
        let out = Command::new(me)
            .args(std::env::args().skip(1))
            .env("VMMATE_X86_JIT_DUMP", "1")
            .output()
            .expect("re-exec");
        let text = String::from_utf8_lossy(&out.stderr);
        let dir = std::env::temp_dir().join(format!("jitdump-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("tmp");
        let s = dir.join("d.s");
        let o = dir.join("d.o");
        std::fs::write(&s, text.as_bytes()).expect("write");
        let ok = Command::new("clang")
            .args(["-arch", "arm64", "-c", "-o"])
            .arg(&o)
            .arg(&s)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        for l in text.lines().filter(|l| l.starts_with("//")) {
            println!("{l}");
        }
        if ok {
            let dis = Command::new("objdump")
                .args(["-d", "--no-show-raw-insn"])
                .arg(&o)
                .output()
                .expect("objdump");
            print!("{}", String::from_utf8_lossy(&dis.stdout));
        } else {
            print!("{text}");
        }
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }
    let mut emu = Emulator::with_config(
        Mode::Jit,
        Config {
            tso,
            ..Config::default()
        },
    );
    emu.add_exit(w.code + code.len() as u64);
    let mut cpu = CpuState::new();
    cpu.rip = w.code;
    cpu.gpr[4] = w.data + 0x8000;
    for r in [1, 2, 6, 7, 8, 9] {
        cpu.gpr[r] = w.data + 0x100 * r as u64;
    }
    // SAFETY: snippet code and data live in the window.
    let exit = unsafe { emu.run(&mut cpu) };
    eprintln!("// exit {exit:?}");
}
