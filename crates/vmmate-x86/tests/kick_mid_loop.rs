//! Under nzcv_into_jcc, a Jcc back to the block's own entry
//! that the block goes on after is a back edge inside the block's code, so the block loops: a
//! drop of it (a write to its page) kicks the running threads (XS1), and `Config::align` places
//! its entry at a 64-byte window. Its own test binary: the kick hook is process-wide.

use vmmate_x86::jit::{Config, JitThread, SharedJit, fault};
use vmmate_x86::{CpuState, Exit};

#[test]
fn a_mid_block_back_edge_kicks_on_drop() {
    // 0: dec rcx; 3: jnz 0; 5: js 9; 7: inc eax; 9: an exit (the block goes on through the
    // chain of Jccs reading DEC's flags: JNZ is inside it, JS ends it)
    let code: Vec<u8> = vec![0x48, 0xff, 0xc9, 0x75, 0xfb, 0x78, 0x02, 0xff, 0xc0, 0x90];
    let base = code.as_ptr() as u64;
    let cfg = Config::default()
        .with_levers("nzcv_jcc,align")
        .expect("levers");
    let j = SharedJit::new(cfg);
    j.lock().add_exit(base + 9);
    let mut th = JitThread::new(j.clone());
    let mut cpu = Box::new(CpuState::new());
    cpu.rip = base;
    cpu.gpr[1] = 100;
    // SAFETY: the test's code (no memory operands).
    assert_eq!(unsafe { th.run(&mut cpu) }, Exit::Boundary(base + 9));
    assert_eq!((cpu.gpr[1], cpu.gpr[0] as u32), (0, 1));
    let host = j
        .lock()
        .block_hosts()
        .into_iter()
        .find(|b| b.0 == base)
        .map(|b| b.1)
        .expect("the loop's block");
    assert_eq!(host % 64, 0, "the loop's entry at {host:#x}");
    let kicked = std::rc::Rc::new(std::cell::Cell::new(false));
    {
        let kicked = kicked.clone();
        fault::after_next_kick(Some(Box::new(move || kicked.set(true))));
    }
    assert!(j.lock().invalidate(base, 1));
    fault::after_next_kick(None);
    assert!(
        kicked.get(),
        "a drop of a block that loops back to its entry mid-block kicked no thread"
    );
    drop(code);
}
