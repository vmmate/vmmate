//! x64 heap binding (docs/designs/x64-heap-binding.md): x64 code's import calls to HeapAlloc
//! and HeapFree bind to vmmate-heap's leaves. Under the engine's own configuration
//! (vmmate_xtajit::x64_config, every switch the engine reads: the real default set) and its
//! variants (x64 flags across calls on and off, the inline cache's and the table's call forms),
//! the same guest loop runs with the binding off and on, with the leaves hitting and missing,
//! and after its import slot is rewritten: RAX, the flags read after each call, every other
//! register but the volatile R9-R11, XMM6 and RSP must be the same, and the counts show which
//! path served each call. The leaves and the ARM64EC "exports" are this binary's own code (the
//! leaf contract: crates/vmmate-heap/src/tcache/x64.rs), and the leaves poison every register
//! the contract lets them clobber. Its own test binary: the binding is process-wide.

use vmmate_x86::jit::native::{X64_HEAP, X64_HEAP_ABI, X64Heap};
use vmmate_x86::jit::{Config, fault};
use vmmate_x86::state::{fl, reg};
use vmmate_x86::{CpuState, Emulator, Exit, Mode, testkit};

// The ARM64EC exports, entered through their entry thunk (ec_call: x9 = the function, x30 =
// the guest return address), with RBX (x27) = the test's context: [0] the bump pointer, [8]
// the exports' entries. alloc: RAX = the bump pointer, bumped by 0x40; free: RAX = 1. The
// leaves, with x17 = the TEB's slot (the same context): [16] their hits, [24] the heap handle
// a hit needs in RCX (x0). A hit: x10 = 1, x9 = the result, and x3-x5, x11, x12, x16, x17 and
// NZCV poisoned; a miss: x10 = 0 and only x9, x11, x12, x16, x17 and NZCV poisoned.
macro_rules! native_code {
    ($p:literal, $alt_a:literal, $alt_f:literal) => {
        std::arch::global_asm!(
            ".text",
            ".p2align 4",
            concat!($p, "vmm_xhb_thunk:"),
            "9:",
            "stp x29, x30, [sp, #-16]!",
            "blr x9",
            "ldp x29, x30, [sp], #16",
            "ldr x16, [x28, #{resume}]",
            "br x16",
            ".p2align 4",
            ".word 0, 0, 0",
            concat!(".word (9b - ", $p, "vmm_xhb_alloc_ec) + 1"),
            concat!(".globl ", $p, "vmm_xhb_alloc_ec"),
            $alt_a,
            concat!($p, "vmm_xhb_alloc_ec:"),
            "ldr x8, [x27]",
            "add x10, x8, #0x40",
            "str x10, [x27]",
            "ldr x10, [x27, #8]",
            "add x10, x10, #1",
            "str x10, [x27, #8]",
            "ret",
            ".p2align 4",
            ".word 0, 0, 0",
            concat!(".word (9b - ", $p, "vmm_xhb_free_ec) + 1"),
            concat!(".globl ", $p, "vmm_xhb_free_ec"),
            $alt_f,
            concat!($p, "vmm_xhb_free_ec:"),
            "mov x8, #1",
            "ldr x10, [x27, #8]",
            "add x10, x10, #1",
            "str x10, [x27, #8]",
            "ret",
            ".p2align 4",
            concat!(".globl ", $p, "vmm_xhb_alloc_leaf"),
            concat!($p, "vmm_xhb_alloc_leaf:"),
            "cbz x17, 1f",
            "ldr x9, [x17, #24]",
            "cmp x9, x0",
            "b.ne 1f",
            "ldr x9, [x17]",
            "add x10, x9, #0x40",
            "str x10, [x17]",
            "b 2f",
            ".p2align 4",
            concat!(".globl ", $p, "vmm_xhb_free_leaf"),
            concat!($p, "vmm_xhb_free_leaf:"),
            "cbz x17, 1f",
            "ldr x9, [x17, #24]",
            "cmp x9, x0",
            "b.ne 1f",
            "mov x9, #1",
            "2:",
            "ldr x10, [x17, #16]",
            "add x10, x10, #1",
            "str x10, [x17, #16]",
            "mov x10, #1",
            "movz x3, #0xdea3",
            "movz x4, #0xdea4",
            "movz x5, #0xdea5",
            "b 3f",
            "1:",
            "mov x10, #0",
            "movz x9, #0xdea9",
            "3:",
            "movz x11, #0xdeab",
            "movz x12, #0xdeac",
            "movz x16, #0xf000, lsl #16",
            "msr nzcv, x16",
            "movz x16, #0xdeb0",
            "movz x17, #0xdeb1",
            "ret",
            resume = const std::mem::offset_of!(CpuState, resume),
        );
    };
}
#[cfg(target_os = "macos")]
native_code!(
    "_",
    ".alt_entry _vmm_xhb_alloc_ec",
    ".alt_entry _vmm_xhb_free_ec"
);
#[cfg(not(target_os = "macos"))]
native_code!("", "", "");

unsafe extern "C" {
    fn vmm_xhb_alloc_ec();
    fn vmm_xhb_free_ec();
    fn vmm_xhb_alloc_leaf();
    fn vmm_xhb_free_leaf();
}

/// vmmate-heap's descriptor (its glue's struct vmh_x64_abi), enabled.
#[repr(C)]
struct Abi {
    version: u32,
    enabled: u32,
    teb_slot: u64,
    alloc_leaf: u64,
    free_leaf: u64,
}

const TEB_SLOT: u64 = 0x100;
const MAGIC: u64 = 0x5eed_0000_4ea9;
const BUMP: u64 = 0x10_0000;
/// The loop's count (its MOV to R12D in [load]).
const N: u64 = 100;

fn addr(f: unsafe extern "C" fn()) -> u64 {
    f as *const () as usize as u64
}

/// Registers the binding once (the host's process init does it in the engine).
fn bind() -> (u64, u64) {
    static ABI: std::sync::OnceLock<Box<Abi>> = std::sync::OnceLock::new();
    let a = ABI.get_or_init(|| {
        Box::new(Abi {
            version: X64_HEAP_ABI,
            enabled: 1,
            teb_slot: TEB_SLOT,
            alloc_leaf: addr(vmm_xhb_alloc_leaf),
            free_leaf: addr(vmm_xhb_free_leaf),
        })
    });
    let (alloc_ec, free_ec) = (addr(vmm_xhb_alloc_ec), addr(vmm_xhb_free_ec));
    let _ = X64_HEAP.set(X64Heap::new(alloc_ec, free_ec, &**a as *const Abi as u64));
    (alloc_ec, free_ec)
}

/// A run's guest state: the GPRs (R9-R11 zeroed: volatile, a hit leaves the leaf's values),
/// the arithmetic flags and XMM6; then the exports' entries and the leaves' hits.
type Seen = ([u64; 16], u64, [u64; 2], u64, u64);

struct Prog {
    end: u64,
    /// The HeapFree import thunk (a module's own jmp [rip+x], as kernel32's HeapFree is).
    thunk: u64,
    slots: u64,
    alt: u64,
    ctx: u64,
}

/// hoisted: HeapAlloc through a register loaded from its slot before the loop (call r14; the
/// loop's block starts with it loaded, which predicts the site) and HeapFree through a thunk.
fn load(hoisted: bool) -> Prog {
    // (the hook keeps the flags, as the export does, so the runs compare equal)
    // the import slots at +0x8000 (a page of their own, which no block reads as code); CMP
    // sets CF before each call and ADC reads it after (x64 flags across calls)
    let body = "Lb:\n\
         mov $0x1111,%ebp; mov $0x2222,%esi; mov $0x3333,%edi; \
         mov $0x7777,%eax; movq %rax,%xmm6; mov $100,%r12d; xor %r13d,%r13d; xor %r15d,%r15d; HOIST \
         0: mov 32(%rbx),%rcx; xor %edx,%edx; mov $0x20,%r8d; cmp %rsi,%rbp; \
         ACALL adc $0,%r15; add %rax,%r13; \
         mov 32(%rbx),%rcx; xor %edx,%edx; mov %rax,%r8; cmp %rbp,%rsi; \
         call *(Lb+0x8008)(%rip); adc %rax,%r15; dec %r12d; jnz 0b; \
         cmp %rdi,%r13; nop";
    let (hoist, acall) = if hoisted {
        ("mov (Lb+0x8000)(%rip),%r14; jmp 0f;", "call *%r14;")
    } else {
        ("mov $0x5555,%r14d;", "call *(Lb+0x8000)(%rip);")
    };
    let body = body.replace("HOIST", hoist).replace("ACALL", acall);
    let src = format!(
        "_p:\n{}\n_e:\n_alt:\npushfq\nmov (%rbx),%rax\naddq $0x40,(%rbx)\nincq 8(%rbx)\npopfq\nret\n_ae:\n",
        body.replace("; ", "\n")
    );
    let obj = testkit::assemble(&src).expect("assemble");
    let code = obj.func("p").to_vec();
    let alt = obj.func("alt").to_vec();
    let w = testkit::window();
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(alt.as_ptr(), (w.code + 0x4000) as *mut u8, alt.len());
        // jmp [rip+0x200a]: the thunk at +0x6000, its slot at +0x8010 (the HeapFree export)
        *((w.code + 0x6000) as *mut [u8; 6]) = [0xff, 0x25, 0x0a, 0x20, 0x00, 0x00];
        *((w.code + 0x8010) as *mut u64) = bind().1;
    }
    Prog {
        end: w.code + code.len() as u64 - 1,
        thunk: w.code + 0x6000,
        slots: w.code + 0x8000,
        alt: w.code + 0x4000,
        ctx: w.data + 0x1000,
    }
}

/// The loop from its start with the import slots as given and RCX the leaves' heap handle
/// (hit) or another one; emu keeps its translations across runs.
fn run(emu: &mut Emulator, p: &Prog, slots: [u64; 2], hit: bool) -> Seen {
    let w = testkit::window();
    let gs = w.data + 0x2000;
    let handle = if hit { MAGIC } else { MAGIC + 1 };
    // SAFETY: the window's code and data regions, ours under the testkit lock.
    unsafe {
        *(p.slots as *mut [u64; 2]) = slots;
        *(p.ctx as *mut [u64; 5]) = [BUMP, 0, 0, MAGIC, handle];
        *((gs + TEB_SLOT) as *mut u64) = p.ctx;
    }
    let mut cpu = Box::new(CpuState::new());
    cpu.rip = w.code;
    cpu.gs_base = gs;
    cpu.gpr[reg::RBX] = p.ctx;
    let sp = w.data + 0x8000;
    cpu.gpr[reg::RSP] = sp;
    let (alloc_ec, free_ec) = bind();
    loop {
        // SAFETY: code, data and stack live in the window; the callees are this binary's.
        let exit = unsafe { emu.run(&mut cpu) };
        let rsp = cpu.gpr[reg::RSP];
        match exit {
            Exit::Boundary(a) if a == p.end => break,
            // the host's call (native_call): the export's effect, then the return
            Exit::Boundary(a) if a == alloc_ec || a == free_ec => {
                // SAFETY: the window's stack and data region.
                unsafe {
                    let c = p.ctx as *mut [u64; 2];
                    cpu.gpr[reg::RAX] = if a == alloc_ec { (*c)[0] } else { 1 };
                    if a == alloc_ec {
                        (*c)[0] += 0x40;
                    }
                    (*c)[1] += 1;
                    cpu.rip = *(rsp as *const u64);
                }
                cpu.gpr[reg::RSP] = rsp + 8;
            }
            e => panic!("{e:?} at rip {:#x}, RSP {rsp:#x}", cpu.rip),
        }
    }
    assert_eq!(cpu.gpr[reg::RSP], sp);
    let mut g = cpu.gpr;
    g[reg::R9] = 0;
    g[reg::R10] = 0;
    g[reg::R11] = 0;
    // SAFETY: as above.
    let c = unsafe { *(p.ctx as *const [u64; 3]) };
    (g, cpu.rflags() & fl::ARITH, cpu.xmm[6], c[1], c[2])
}

#[test]
fn x64_heap_calls_bind_to_the_leaves_and_keep_guest_state() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let (alloc_ec, free_ec) = bind();
    let (pa, pf) = (alloc_ec >> 12, free_ec >> 12);
    // the EC code map (bit (a >> 12) & 7 of byte a >> 15): the exports' pages
    let len = (1usize << 48) >> 15;
    // SAFETY: a fresh anonymous mapping, unmapped below.
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANON | libc::MAP_PRIVATE | libc::MAP_NORESERVE,
            -1,
            0,
        )
    };
    assert_ne!(map, libc::MAP_FAILED);
    for f in [alloc_ec, free_ec] {
        // SAFETY: inside the mapping.
        unsafe { *(map as *mut u8).add((f >> 15) as usize) |= 1 << ((f >> 12) & 7) };
    }
    for hoisted in [false, true] {
        let p = load(hoisted);
        let engine = vmmate_xtajit::x64_config();
        assert!(
            engine.inline_ec && engine.x64_heap,
            "the engine's default set has inline ARM64EC calls and the binding"
        );
        let sum: u64 = (0..N).map(|k| BUMP + 0x40 * k).sum();
        for flags_calls in [engine.x64_flags_calls, !engine.x64_flags_calls] {
            for ic in [engine.ic_calls, !engine.ic_calls] {
                let what = format!(
                    "hoisted alloc and free thunk {hoisted}, x64_flags_calls {flags_calls}, ic_calls {ic}"
                );
                let mk = |on: bool| {
                    let mut e = Emulator::with_config(
                        Mode::Jit,
                        Config {
                            x64_flags_calls: flags_calls,
                            ic_calls: ic,
                            x64_heap: on,
                            ..engine
                        },
                    );
                    e.add_exit(p.end);
                    e.set_ec_bitmap(map as u64);
                    e.set_native_check(move |a| a >> 12 == pa || a >> 12 == pf);
                    e
                };
                let mut off = mk(false);
                let mut on = mk(true);
                let exports = [alloc_ec, if hoisted { p.thunk } else { free_ec }];
                let r_off = run(&mut off, &p, exports, true);
                let r_hit = run(&mut on, &p, exports, true);
                let r_miss = run(&mut on, &p, exports, false);
                let g = r_off.0;
                assert_eq!(
                    (r_off.3, r_off.4, g[reg::R13], g[reg::RAX], g[reg::R15]),
                    (2 * N, 0, sum, 1, 2 * N),
                    "{what}: binding off"
                );
                // (hoisted: the first pass's alloc runs in the entry block, translated before the
                // register held the import, so it takes the ordinary call once)
                let first = u64::from(hoisted);
                assert_eq!((r_hit.3, r_hit.4), (first, 2 * N - first), "{what}: hits");
                assert_eq!((r_miss.3, r_miss.4), (2 * N, 0), "{what}: misses");
                assert_eq!(r_hit.0, g, "{what}: hit GPRs");
                // (RCX is the other handle in the miss run: its reference is the off run with it)
                let r_off2 = run(&mut off, &p, exports, false);
                assert_eq!(r_miss.0, r_off2.0, "{what}: miss GPRs");
                assert_eq!(
                    (r_hit.1, r_hit.2),
                    (r_off.1, r_off.2),
                    "{what}: hit flags, XMM6"
                );
                assert_eq!(
                    (r_miss.1, r_miss.2),
                    (r_off2.1, r_off2.2),
                    "{what}: miss flags, XMM6"
                );
                // the alloc slot rewritten after translation (an x64 hook doing the same): the
                // bound site takes the ordinary call to the new target; free still hits
                let r_hook = run(&mut on, &p, [p.alt, exports[1]], true);
                assert_eq!((r_hook.3, r_hook.4), (N, N), "{what}: hooked slot");
                // (hoisted: R14 holds the slot's value, the hook's address now)
                let mut hg = r_hook.0;
                if hoisted {
                    assert_eq!(hg[reg::R14], p.alt, "{what}: hooked slot R14");
                    hg[reg::R14] = g[reg::R14];
                }
                assert_eq!(hg, g, "{what}: hooked slot GPRs");
                assert_eq!(
                    (r_hook.1, r_hook.2),
                    (r_off.1, r_off.2),
                    "{what}: hooked flags"
                );
                println!("{what}: off, hit, miss and hooked runs agree");
            }
        }
    }
    // SAFETY: the mapping made above, which the emulators no longer read.
    unsafe { libc::munmap(map, len) };
}
