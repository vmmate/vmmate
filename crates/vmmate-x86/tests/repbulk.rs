//! OPT-REPSTR REPBULK (Config::rep_bulk): REP MOVS / STOS in page-bounded segments.
//! - A fault on the source or the destination page, forward and backward, at every offset
//!   around the page boundary (elements across it too): the instruction's fault, RSI/RDI/RCX
//!   x86's (the faulting element's), x86's fault address, every element before it done; once
//!   the page is accessible the instruction runs to the end with x86's result.
//! - The same registers, flags and memory as the interpreter for counts 0..600, alignments,
//!   overlapping copies 1..129 bytes apart either way, DF = 1.
//! - A REP MOVSB that reaches its own block's code mid-way runs the patched code.
//!
//! Its own test binary: smc and the fault handler are process-wide.

use std::sync::Mutex;
use vmmate_x86::jit::{self, Config, JitThread, SharedJit, fault, smc};
use vmmate_x86::state::reg;
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Exit, Fault, Mode};

static SERIAL: Mutex<()> = Mutex::new(());

fn ps() -> u64 {
    smc::page_size()
}

fn bulk() -> Config {
    Config {
        rep_bulk: true,
        ..Config::default()
    }
}

/// n pages, readable and writable.
fn map(n: u64) -> u64 {
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            (n * ps()) as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

fn unmap(at: u64, n: u64) {
    // SAFETY: a mapping of our own, no longer used.
    unsafe { libc::munmap(at as *mut _, (n * ps()) as usize) };
}

fn protect(at: u64, prot: libc::c_int) {
    // SAFETY: one page inside our own mapping.
    let r = unsafe { libc::mprotect(at as *mut _, ps() as usize, prot) };
    assert_eq!(r, 0);
}

fn put(at: u64, b: &[u8]) {
    for (i, &c) in b.iter().enumerate() {
        // SAFETY: inside the callers' mappings.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, c) };
    }
}

fn bytes(at: u64, n: u64) -> Vec<u8> {
    // SAFETY: inside the callers' readable mappings.
    (0..n)
        .map(|i| unsafe { std::ptr::read_volatile((at + i) as *const u8) })
        .collect()
}

/// REP MOVS / STOS of each element size: (code, size, movs).
const OPS: [(&[u8], u64, bool); 8] = [
    (&[0xf3, 0xa4], 1, true),
    (&[0x66, 0xf3, 0xa5], 2, true),
    (&[0xf3, 0xa5], 4, true),
    (&[0xf3, 0x48, 0xa5], 8, true),
    (&[0xf3, 0xaa], 1, false),
    (&[0x66, 0xf3, 0xab], 2, false),
    (&[0xf3, 0xab], 4, false),
    (&[0xf3, 0x48, 0xab], 8, false),
];

/// Which page faults: the destination's or (MOVS) the source's.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Side {
    Dst,
    Src,
}

/// One REP whose side reaches an inaccessible page after room bytes (forward: the bytes before
/// the page; backward, DF = 1: from the page's end to the first element's end), 40 elements
/// more than fit. Returns a failure description, if any.
fn fault_case(
    op: &[u8],
    size: u64,
    movs: bool,
    side: Side,
    back: bool,
    room: u64,
) -> Option<String> {
    let count = room / size + 40;
    let code = map(1);
    let first = code + 0x100;
    put(first, op);
    put(first + op.len() as u64, &[0x90]);
    let end = first + op.len() as u64;
    // three pages each: forward, page 2 faults; backward, page 0
    let (dm, sm) = (map(3), map(3));
    let pat: Vec<u8> = (0..3 * ps()).map(|i| (i * 7 + 3) as u8).collect();
    put(sm, &pat);
    put(dm, &vec![0xeeu8; (3 * ps()) as usize]);
    let at = |m: u64| {
        if back {
            m + ps() + room - size
        } else {
            m + 2 * ps() - room
        }
    };
    let (d0, s0) = if side == Side::Dst {
        (at(dm), sm + ps() + ps() / 2)
    } else {
        (dm + ps() + ps() / 2, at(sm))
    };
    let bad = |m: u64| if back { m } else { m + 2 * ps() };
    let faulting = if side == Side::Dst { dm } else { sm };
    protect(bad(faulting), libc::PROT_NONE);
    let j = SharedJit::new(bulk());
    j.lock().add_exit(end);
    let mut th = JitThread::new(j.clone());
    let mut cpu = CpuState::new();
    cpu.rip = first;
    cpu.gpr[reg::RDI] = d0;
    cpu.gpr[reg::RSI] = s0;
    cpu.gpr[reg::RCX] = count;
    cpu.gpr[reg::RAX] = 0x0102_0304_0506_0708;
    if back {
        let f = cpu.rflags();
        cpu.set_rflags(f | 0x400);
    }
    let what = format!("{op:x?} {side:?} back {back} room {room}");
    let mut fail = Vec::new();
    // SAFETY: the code and the data lie in our mappings; one page faults as intended.
    let e = unsafe { th.run(&mut cpu) };
    let done = room / size;
    let step = |r: u64, n: u64| if back { r - n * size } else { r + n * size };
    if e != Exit::Fault(Fault::PageFault) || cpu.rip != first {
        fail.push(format!("exit {e:?} at {:#x}", cpu.rip));
    }
    if cpu.gpr[reg::RCX] != count - done {
        fail.push(format!("rcx {} want {}", cpu.gpr[reg::RCX], count - done));
    }
    if cpu.gpr[reg::RDI] != step(d0, done) {
        fail.push(format!(
            "rdi {:#x} want {:#x}",
            cpu.gpr[reg::RDI],
            step(d0, done)
        ));
    }
    if movs && cpu.gpr[reg::RSI] != step(s0, done) {
        fail.push(format!(
            "rsi {:#x} want {:#x}",
            cpu.gpr[reg::RSI],
            step(s0, done)
        ));
    }
    // x86's fault address: the faulting element's start when it lies wholly in the page (an
    // element across the boundary: an address in the page)
    let fault_at = if side == Side::Dst {
        step(d0, done)
    } else {
        step(s0, done)
    };
    let page = bad(faulting);
    if room.is_multiple_of(size) && cpu.fault_addr != fault_at {
        fail.push(format!(
            "fault address {:#x} want {fault_at:#x}",
            cpu.fault_addr
        ));
    }
    if cpu.fault_addr < page || cpu.fault_addr >= page + ps() {
        fail.push(format!(
            "fault address {:#x} outside the page {page:#x}",
            cpu.fault_addr
        ));
    }
    let wrote = cpu.fault_info & vmmate_x86::state::fault::WRITE != 0;
    if wrote != (side == Side::Dst) {
        fail.push(format!("fault info {:#x}", cpu.fault_info));
    }
    // the bytes x86 has written by then, and the result once the page is accessible
    let rax = cpu.gpr[reg::RAX];
    let want = |n: u64| -> (u64, Vec<u8>) {
        let lo = if back { d0 + size - n * size } else { d0 };
        let slo = if back { s0 + size - n * size } else { s0 };
        let v = if movs {
            (0..n * size)
                .map(|i| pat[(slo + i - sm) as usize])
                .collect()
        } else {
            (0..n * size)
                .map(|i| (rax >> (8 * (i % size))) as u8)
                .collect()
        };
        (lo, v)
    };
    let (lo, v) = want(done);
    if bytes(lo, done * size) != v {
        fail.push("the elements before the fault".into());
    }
    protect(bad(faulting), libc::PROT_READ | libc::PROT_WRITE);
    // SAFETY: as above, every page accessible now.
    let e = unsafe { th.run(&mut cpu) };
    if e != Exit::Boundary(end) || cpu.gpr[reg::RCX] != 0 {
        fail.push(format!("resumed: {e:?}, rcx {}", cpu.gpr[reg::RCX]));
    }
    let (lo, v) = want(count);
    if bytes(lo, count * size) != v {
        fail.push("the result".into());
    }
    let outside = if back { lo - 16 } else { lo + count * size };
    if bytes(outside, 16) != vec![0xee; 16] {
        fail.push("a byte outside the region".into());
    }
    drop((th, j));
    unmap(code, 1);
    unmap(dm, 3);
    unmap(sm, 3);
    (!fail.is_empty()).then(|| format!("{what}: {}", fail.join("; ")))
}

#[test]
fn a_fault_leaves_x86_registers_and_resumes() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    fault::install_guest_faults();
    let mut rooms: Vec<u64> = (0..=72).collect();
    rooms.extend([127, 128, 129, 200, 4095, 4096, 4097, 4100, 5000, 8191, 8193]);
    let mut failures = Vec::new();
    for &(op, size, movs) in &OPS {
        for side in [Side::Dst, Side::Src] {
            if side == Side::Src && !movs {
                continue;
            }
            for back in [false, true] {
                for &room in &rooms {
                    // backward, the first element lies above the boundary
                    if back && room < size {
                        continue;
                    }
                    if let Some(f) = fault_case(op, size, movs, side, back, room) {
                        failures.push(f);
                    }
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

const ENGINE: &str = "every,ic,fault_flags,x87_t1,dispatch2,avxq,shuf1,flagx,maddkeep,repchunk";

/// body in a loop of 37 (ECX), under the interpreter and under the JIT (no levers, the
/// engine's; the switch off and on): the same registers, flags and memory.
fn matches_the_interpreter(body: &str) {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let src = format!(
        ".text\n_p:\ncld\nmov $37,%ecx\n1:\n{}\ndec %ecx\njnz 1b\n_e:\n",
        body.replace("; ", "\n")
    );
    let code = testkit::assemble(&src)
        .expect("assemble")
        .func("p")
        .to_vec();
    // three 4 KiB pages (the window's data starts page-aligned), the stack at the end
    let data: Vec<u8> = (0..0x3000u32).map(|k| (k * 13 + 7) as u8).collect();
    let w = testkit::window();
    let mut s = testkit::Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..testkit::Snap::default()
    };
    for (k, v) in s.gpr.iter_mut().enumerate() {
        *v = 0x0101_0101_0101_0101u64.wrapping_mul(k as u64 + 3);
    }
    s.gpr[4] = w.data + 0x2ff0;
    s.gpr[5] = w.data;
    let c = testkit::Case {
        name: "repbulk",
        code: &code,
        data: &data,
        snap: s,
        flag_mask: 0x8d5,
    };
    let want = testkit::run_emulated(&c, Mode::Interp, Config::default()).expect("interp");
    for lv in ["", ENGINE] {
        for sw in [false, true] {
            let mut cfg = Config::default()
                .with_levers(lv)
                .unwrap_or_else(|| panic!("unknown lever in {lv}"));
            cfg.rep_bulk = sw;
            let got = testkit::run_emulated(&c, Mode::Jit, cfg).expect("jit");
            let d = testkit::diff(&want, &got, 0x8d5);
            assert!(d.is_empty(), "levers {lv:?} switch {sw}: {d}\n{body}");
        }
    }
}

/// rep op from src(%rbp) to dst(%rbp) with ECX = (loop counter * mul) % modulo + add, under
/// DF = std, then two result bytes folded into R8.
fn rep_body(op: &str, src: u32, dst: u32, mul: u32, modulo: u32, add: u32, std: bool) -> String {
    format!(
        "push %rcx; imul \x24{mul},%ecx,%eax; xor %edx,%edx; mov \x24{modulo},%ebx; \
         div %ebx; mov %edx,%eax; lea {src}(%rbp),%rsi; lea {dst}(%rbp),%rdi; \
         lea {add}(%rax),%ecx; mov \x240x5a,%eax; {}rep {op}; cld; pop %rcx; \
         movzbl {dst}(%rbp),%eax; add %rax,%r8; movzbl {}(%rbp),%eax; add %rax,%r8",
        if std { "std; " } else { "" },
        dst + 7
    )
}

#[test]
fn forward_copies_match_the_interpreter() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // far apart, alignment pairs, counts 0..300 bytes
    for (op, k) in [("movsb", 1), ("movsw", 2), ("movsl", 4), ("movsq", 8)] {
        for (s, d) in [
            (0x100, 0x600),
            (0x101, 0x607),
            (0x10f, 0x631),
            (0x700, 0x103),
        ] {
            matches_the_interpreter(&rep_body(op, s, d, 41, 300 / k, 0, false));
        }
    }
    // overlapping both ways
    for dist in [
        1u32, 2, 7, 8, 15, 16, 31, 32, 33, 63, 64, 65, 66, 127, 128, 129,
    ] {
        for (op, k) in [("movsb", 1), ("movsl", 4), ("movsq", 8)] {
            matches_the_interpreter(&rep_body(op, 0x300, 0x300 + dist, 23, 400 / k, 1, false));
            matches_the_interpreter(&rep_body(op, 0x300, 0x300 - dist, 23, 400 / k, 1, false));
        }
    }
}

#[test]
fn backward_copies_match_the_interpreter() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // (the region lies below the start: 0x600 down to 0x600 - 600)
    for dist in [1u32, 4, 8, 33, 63, 64, 65, 100, 129, 0x300] {
        for (op, k) in [("movsb", 1), ("movsw", 2), ("movsl", 4), ("movsq", 8)] {
            matches_the_interpreter(&rep_body(op, 0x700, 0x700 + dist, 29, 600 / k, 1, true));
            matches_the_interpreter(&rep_body(op, 0x700, 0x700 - dist, 29, 600 / k, 1, true));
        }
    }
}

#[test]
fn copies_across_pages_match_the_interpreter() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // several segments: forward and backward, 64 bytes to past a page apart either way,
    // misaligned, up to 5 KiB
    for dist in [64u32, 65, 100, 0x3f1, 0x900] {
        for (op, k) in [("movsb", 1), ("movsl", 4), ("movsq", 8)] {
            let n = 0x1400 / k;
            matches_the_interpreter(&rep_body(op, 0x403, 0x403 + dist, 97, n, 1, false));
            matches_the_interpreter(&rep_body(op, 0x1403, 0x1403 - dist, 97, n, 1, false));
            matches_the_interpreter(&rep_body(
                op,
                0x2805,
                0x2805 + dist.min(0x6f0),
                97,
                n,
                1,
                true,
            ));
            matches_the_interpreter(&rep_body(op, 0x2805, 0x2805 - dist, 97, n, 1, true));
        }
    }
    for (op, k) in [("stosb", 1), ("stosw", 2), ("stosl", 4), ("stosq", 8)] {
        matches_the_interpreter(&rep_body(op, 0, 0xff3, 97, 0x1400 / k, 1, false));
        matches_the_interpreter(&rep_body(op, 0, 0x2803, 97, 0x1400 / k, 1, true));
    }
}

#[test]
fn stores_match_the_interpreter() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for (op, k) in [("stosb", 1), ("stosw", 2), ("stosl", 4), ("stosq", 8)] {
        for d in [0x100u32, 0x101, 0x103, 0x107, 0x10f] {
            for std in [false, true] {
                let d = if std { d + 0x600 } else { d };
                matches_the_interpreter(&rep_body(op, 0, d, 37, 600 / k, 0, std));
            }
        }
    }
}

#[test]
fn a_rep_movsb_reaches_its_own_block_midway() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    smc::enable();
    fault::install_guest_faults();
    // as smc_rep_writes: page 0 data the first iterations write, page 1 the code at its start;
    // 40 + 4 bytes (a segment each side of the boundary) and 200 + 4 (64-byte chunks first)
    for lead in [40usize, 200] {
        for v in [7u8, 9] {
            let m = map(2);
            let code = m + ps();
            // rep movsb; mov $1, %eax; add $3, %eax; nop
            let body = [0xf3, 0xa4, 0xb8, 1, 0, 0, 0, 0x83, 0xc0, 0x03, 0x90];
            put(code, &body);
            let end = code + body.len() as u64;
            let src = map(1);
            let mut b = vec![0x5au8; lead];
            b.extend_from_slice(&[0xf3, 0xa4, 0xb8, v]);
            put(src, &b);
            let j = SharedJit::new(bulk());
            j.lock().add_exit(end);
            let mut th = JitThread::new(j.clone());
            let mut cpu = CpuState::new();
            cpu.rip = code;
            cpu.gpr[reg::RDI] = code - lead as u64;
            cpu.gpr[reg::RSI] = src;
            cpu.gpr[reg::RCX] = b.len() as u64;
            // SAFETY: the code and the data lie in our mappings.
            let e = unsafe { th.run(&mut cpu) };
            assert_eq!(e, Exit::Boundary(end), "lead {lead} v {v}");
            assert_eq!(
                cpu.gpr[reg::RAX] & 0xffff_ffff,
                v as u64 + 3,
                "lead {lead} v {v}: stale code gives 4"
            );
            assert_eq!(bytes(code - lead as u64, lead as u64), vec![0x5a; lead]);
            drop((th, j));
            unmap(m, 2);
            unmap(src, 1);
        }
    }
}

/// Not a test: ns per REP under each switch (cargo test --release --test repbulk bench --
/// --ignored --nocapture). Rows as tgap's string class: 64 B and 4 KiB, aligned and unaligned.
#[test]
#[ignore]
fn bench() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    fault::install_guest_faults();
    let iters = 200_000u64;
    let data = map(4);
    let rows: [(&str, &str, u64, u64, u64); 9] = [
        ("rep_movsb_64", "movsb", 64, 0, 0),
        ("rep_stosb_64", "stosb", 64, 0, 0),
        ("rep_movsb_4k", "movsb", 4096, 0, 0),
        ("rep_movsb_4k_unaligned", "movsb", 4096, 1, 3),
        ("rep_movsb_64_unaligned", "movsb", 64, 1, 3),
        ("rep_movsd_4k", "movsl", 1024, 0, 0),
        ("rep_stosd_4k", "stosl", 1024, 0, 0),
        ("rep_movsq_4k", "movsq", 512, 0, 0),
        ("rep_stosb_4k", "stosb", 4096, 0, 0),
    ];
    for (name, op, count, so, d_o) in rows {
        let src = format!(
            ".text\n_p:\nmov \x24{iters},%r9d\n1:\nmov %r10,%rsi\nmov %r11,%rdi\nmov \x24{count},%ecx\nrep {op}\ndec %r9d\njnz 1b\n_e:\n"
        );
        let code_b = testkit::assemble(&src)
            .expect("assemble")
            .func("p")
            .to_vec();
        let code = map(1);
        put(code, &code_b);
        put(code + code_b.len() as u64, &[0x90]);
        let end = code + code_b.len() as u64;
        let mut line = format!("{name:24}");
        for (k, cfg) in [
            ("stock", Config::default()),
            (
                "repchunk",
                Config {
                    rep_chunk: true,
                    ..Config::default()
                },
            ),
            ("repbulk", bulk()),
        ] {
            let j = SharedJit::new(cfg);
            j.lock().add_exit(end);
            let mut th = JitThread::new(j.clone());
            let mut best = f64::MAX;
            for _ in 0..3 {
                let mut cpu = CpuState::new();
                cpu.rip = code;
                cpu.gpr[10] = data + 2 * ps() + so;
                cpu.gpr[11] = data + d_o;
                cpu.gpr[0] = 0;
                let t = std::time::Instant::now();
                // SAFETY: the code and the data lie in our mappings.
                let e = unsafe { th.run(&mut cpu) };
                assert_eq!(e, Exit::Boundary(end));
                best = best.min(t.elapsed().as_nanos() as f64 / iters as f64);
            }
            line += &format!(" {k} {best:8.2}");
        }
        println!("BENCH {line}");
        unmap(code, 1);
    }
    unmap(data, 4);
}
