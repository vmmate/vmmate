//! DEFAULT-ON AUDIT: cross-thread visibility under the shipping translator
//! (tests/difforacle/allon.txt), with the RCpc and RCsc orderings the engine uses where the host
//! has no hardware TSO.
//! - A guest thread fills a buffer with REP STOSQ (and copies one with REP MOVSQ: REPBULK's
//!   page-split bulk stores, REPCHUNK's chunks) and then publishes a generation number with a
//!   plain MOV; another thread that reads the generation must find no older word in the buffer
//!   (x86 orders a string operation's stores before a later store).
//! - Two guest threads increment one counter with LOCK ADD, XADD and INC of 1, 2, 4 and 8
//!   bytes, aligned, across a 16-byte granule inside a cache line (not atomic as one LSE2
//!   access) and across a cache line (a split lock): no increment is lost.
//!
//! Its own test binary: the fault handler is process-wide.

#[path = "difforacle/allon.rs"]
mod allon;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use vmmate_x86::jit::{Config, JitThread, SharedJit, Tso, fault};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Exit};

/// A page of our own holding `code`; its address.
fn place(code: &[u8]) -> u64 {
    // SAFETY: a fresh anonymous mapping of our own, kept for the process.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            0x10000,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED);
    // SAFETY: the start of our mapping.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), p as *mut u8, code.len()) };
    p as u64
}

fn asm(body: &str) -> Vec<u8> {
    let o = testkit::assemble(&format!("_p:\n{body}\nnop\n_e:\n"))
        .unwrap_or_else(|e| panic!("assemble: {e}"));
    o.func("p").to_vec()
}

/// Run `code` (at `base`, ending at its last byte) on a new host thread with `gpr`.
fn spawn(
    j: &std::sync::Arc<SharedJit>,
    base: u64,
    end: u64,
    gpr: [u64; 16],
) -> std::thread::JoinHandle<(Exit, [u64; 16])> {
    let j = j.clone();
    std::thread::spawn(move || {
        let mut th = JitThread::new(j);
        let mut cpu = Box::new(CpuState::new());
        cpu.rip = base;
        cpu.gpr = gpr;
        cpu.set_rflags(0x202);
        // SAFETY: the test's code and buffers, alive until the join.
        let e = unsafe { th.run(&mut cpu) };
        fault::forget_cpu(&mut *cpu);
        assert_eq!(e, Exit::Boundary(end));
        (e, cpu.gpr)
    })
}

fn configs() -> Vec<(String, Config)> {
    let mut v = Vec::new();
    for tso in [Tso::Rcpc, Tso::AcqRel] {
        v.push((
            format!("default {tso:?}"),
            Config {
                tso,
                ..Config::default()
            },
        ));
        v.push((
            format!("allon {tso:?}"),
            Config {
                tso,
                ..allon::config()
            },
        ));
    }
    v
}

/// Words of the published buffer.
const WORDS: usize = 4096 + 37;
const GENS: u64 = 3000;

#[test]
fn string_stores_are_visible_before_the_next_store() {
    fault::install_guest_faults();
    // R9 the buffer, R10 its words, R11 the generation word, RAX the generation, R12 the last;
    // REP STOSQ fills a staging buffer (R13), REP MOVSQ copies it to the published one (whole
    // aligned words: x86 lets a reader see a REP MOVSB's bytes of one word torn)
    let code = asm("
1:
    mov %r13,%rdi
    mov %r10,%rcx
    rep stosq
    mov %r13,%rsi
    mov %r9,%rdi
    mov %r10,%rcx
    rep movsq
    mov %rax,(%r11)
    inc %rax
    cmp %r12,%rax
    jbe 1b");
    for (what, cfg) in configs() {
        let base = place(&code);
        let end = base + code.len() as u64 - 1;
        let buf: &'static [AtomicU64] = Box::leak(
            (0..WORDS)
                .map(|_| AtomicU64::new(0))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let stage: &'static [AtomicU64] = Box::leak(
            (0..WORDS)
                .map(|_| AtomicU64::new(0))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let gen_word: &'static AtomicU64 = Box::leak(Box::new(AtomicU64::new(0)));
        let j = SharedJit::new(cfg);
        j.lock().add_exit(end);
        let mut gpr = [0u64; 16];
        gpr[0] = 1;
        gpr[9] = buf.as_ptr() as u64;
        gpr[10] = WORDS as u64;
        gpr[11] = gen_word as *const AtomicU64 as u64;
        gpr[12] = GENS;
        gpr[13] = stage.as_ptr() as u64;
        let done: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
        let reader = std::thread::spawn(move || {
            let (mut checks, mut stale) = (0u64, Vec::new());
            while !done.load(Ordering::Acquire) {
                let g = gen_word.load(Ordering::Acquire);
                if g == 0 {
                    continue;
                }
                checks += 1;
                for (i, w) in buf.iter().enumerate() {
                    let v = w.load(Ordering::Relaxed);
                    if v < g && stale.len() < 8 {
                        stale.push((g, i, v));
                    }
                }
            }
            (checks, stale)
        });
        let writer = spawn(&j, base, end, gpr);
        writer.join().expect("the writer");
        done.store(true, Ordering::Release);
        let (checks, stale) = reader.join().expect("the reader");
        eprintln!("{what}: {checks} checks");
        assert!(
            stale.is_empty(),
            "{what}: words older than the generation read before them (generation, word, value): {stale:?}"
        );
        assert_eq!(gen_word.load(Ordering::Relaxed), GENS);
    }
}

#[test]
fn locked_increments_across_granules_are_not_lost() {
    fault::install_guest_faults();
    const N: u64 = 50_000;
    // (form, size): RDI the counter, RCX the iterations
    let forms: [(&str, u64); 9] = [
        ("lock addb $1,(%rdi)", 1),
        ("lock incw (%rdi)", 2),
        ("lock addw $1,(%rdi)", 2),
        ("mov $1,%eax; lock xaddw %ax,(%rdi)", 2),
        ("lock addl $1,(%rdi)", 4),
        ("mov $1,%eax; lock xaddl %eax,(%rdi)", 4),
        ("lock incl (%rdi)", 4),
        ("lock addq $1,(%rdi)", 8),
        ("mov $1,%eax; lock xaddq %rax,(%rdi)", 8),
    ];
    let line: &'static mut [u8] = Box::leak(vec![0u8; 512].into_boxed_slice());
    let line_at = (line.as_ptr() as u64).next_multiple_of(128);
    let mut bad = Vec::new();
    for (what, cfg) in configs() {
        for (form, size) in forms {
            let body = format!("1:\n{}\ndec %rcx\njnz 1b", form.replace("; ", "\n"));
            let code = asm(&body);
            let base = place(&code);
            let end = base + code.len() as u64 - 1;
            // aligned, across a 16-byte granule, across the 64-byte line
            let mut offs = vec![64u64];
            if size > 1 {
                offs.push(64 + 16 - size / 2);
                offs.push(128 - size / 2);
            }
            for off in offs {
                let at = line_at + off;
                // SAFETY: inside the leaked buffer (128-byte aligned, 512 bytes).
                unsafe { std::ptr::write_bytes(at as *mut u8, 0, 8) };
                let j = SharedJit::new(cfg);
                j.lock().add_exit(end);
                let mut gpr = [0u64; 16];
                gpr[1] = N;
                gpr[7] = at;
                let ts: Vec<_> = (0..2).map(|_| spawn(&j, base, end, gpr)).collect();
                for t in ts {
                    t.join().expect("a counting thread");
                }
                let mut v = [0u8; 8];
                // SAFETY: as above; the threads are gone.
                unsafe { std::ptr::copy_nonoverlapping(at as *const u8, v.as_mut_ptr(), 8) };
                let got = u64::from_le_bytes(v)
                    & if size == 8 {
                        u64::MAX
                    } else {
                        (1 << (8 * size)) - 1
                    };
                let want = (2 * N)
                    & if size == 8 {
                        u64::MAX
                    } else {
                        (1 << (8 * size)) - 1
                    };
                if got != want {
                    bad.push(format!(
                        "{what}: {form} at line offset {off}: {got:#x}, want {want:#x}"
                    ));
                }
            }
        }
    }
    assert!(bad.is_empty(), "lost increments:\n{}", bad.join("\n"));
}
