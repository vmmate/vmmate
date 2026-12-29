//! x64 heap binding (docs/designs/x64-heap-binding.md): inline-hook safety for the x64 heap
//! binding. Covers all 5 hook scenarios under both the engine's default `x64_config` and a
//! toggled `(x64_flags_calls, ic_calls)` variant, and across `{IAT, hoisted + thunk}` call forms:
//! 1. Mid-run guest inline hook on `alloc_ec` (`.hexpthk` entry) — tested both across a live
//!    self-loop bound block and inside a single uninterrupted `emu.run()` loop -> hook sees EVERY
//!    call after install.
//! 2. Pre-bind inline hook on `alloc_ec` -> binding refused; hook sees every call from #1.
//! 3. `HeapFree` `ff 25` import-thunk inline hook (mid-run & pre-bind) -> hook sees every call.
//! 4. `.hexpthk` fast-forward target `#RtlAllocateHeap` inline hook (mid-run & pre-bind) while
//!    `alloc_ec` itself stays untouched -> hook sees every call.
//! 5. Same-page unrelated write false positive -> SMC fault disarms, retranslation/revive sees
//!    intact bytes and re-arms (leaves hit again), and a subsequent real inline hook still traps.
//!
//! Its own test binary: `X64_HEAP` is process-wide.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use vmmate_x86::jit::native::{
    X64_HEAP, X64_HEAP_ABI, X64_HEAP_CAS_FAILS, X64_HEAP_DISARMS, X64Heap,
    set_x64_heap_pre_publish_hook, x64_heap_disarm_range_for_tests, x64_heap_guard_for_tests,
    x64_heap_is_poison_for_tests,
};
use vmmate_x86::jit::{Config, fault};
use vmmate_x86::state::{fl, reg};
use vmmate_x86::{CpuState, Emulator, Exit, Mode, testkit};

// Mock vmmate-heap leaves matching crates/vmmate-heap/src/tcache/x64.rs:
// x17 = TEB slot = &Ctx:
//   [0]   bump pointer (u64)
//   [8]   export_calls (u64)
//   [16]  alloc_leaf_hits (u64)
//   [24]  free_leaf_hits (u64)
//   [32]  magic heap handle (u64)
//   [40]  active heap handle passed in RCX (u64)
//   [48]  alloc_hook_calls (u64)
//   [56]  free_hook_calls (u64)
//   [64]  patch_addr (u64)
//   [72]  patch_lo4 (u64; low 4 bytes for 5-byte jmp, or u64 value for 8-byte write)
//   [80]  patch_hi1 (u64; 5th byte for 5-byte jmp)
//   [88]  patch_iter (u64; r12d value for in-loop patch)
//   [96]  patch_mode (u64; 0 = 5-byte jmp rel32, 1 = 8-byte write)
macro_rules! leaf_code {
    ($p:literal) => {
        std::arch::global_asm!(
            ".text",
            ".p2align 4",
            concat!(".globl ", $p, "vmm_xhh_alloc_leaf"),
            concat!($p, "vmm_xhh_alloc_leaf:"),
            "cbz x17, 1f",
            "ldr x9, [x17, #32]",
            "cmp x9, x0",
            "b.ne 1f",
            "ldr x9, [x17]",
            "add x10, x9, #0x40",
            "str x10, [x17]",
            "ldr x10, [x17, #16]",
            "add x10, x10, #1",
            "str x10, [x17, #16]",
            "b 2f",
            ".p2align 4",
            concat!(".globl ", $p, "vmm_xhh_free_leaf"),
            concat!($p, "vmm_xhh_free_leaf:"),
            "cbz x17, 1f",
            "ldr x9, [x17, #32]",
            "cmp x9, x0",
            "b.ne 1f",
            "mov x9, #1",
            "ldr x10, [x17, #24]",
            "add x10, x10, #1",
            "str x10, [x17, #24]",
            "2:",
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
        );
    };
}
#[cfg(target_os = "macos")]
leaf_code!("_");
#[cfg(not(target_os = "macos"))]
leaf_code!("");

unsafe extern "C" {
    fn vmm_xhh_alloc_leaf();
    fn vmm_xhh_free_leaf();
}

#[repr(C)]
struct Abi {
    version: u32,
    enabled: u32,
    teb_slot: u64,
    alloc_leaf: u64,
    free_leaf: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Ctx {
    bump: u64,
    export_calls: u64,
    alloc_leaf_hits: u64,
    free_leaf_hits: u64,
    magic: u64,
    handle: u64,
    alloc_hook_calls: u64,
    free_hook_calls: u64,
    patch_addr: u64,
    patch_lo4: u64,
    patch_hi1: u64,
    patch_iter: u64,
    patch_mode: u64,
}

const TEB_SLOT: u64 = 0x100;
const MAGIC: u64 = 0x5eed_0000_4ea9;
const BUMP: u64 = 0x10_0000;

// Separate 16 KiB host pages within testkit::window().code (1 MiB region).
const PATCHER_OFF: u64 = 0x02000; // inside first 16 KiB code page
const HOOKS_OFF: u64 = 0x04000;
const SLOTS_OFF: u64 = 0x08000;
const ALLOC_EC_OFF: u64 = 0x10100;
const ALLOC_SCRATCH_OFF: u64 = 0x11000; // same 16 KiB page as ALLOC_EC_OFF, outside [-8, +16)
const ALLOC_FFWD_OFF: u64 = 0x20100;
const FREE_EC_OFF: u64 = 0x30100;
const FREE_THUNK_OFF: u64 = 0x40100;

fn addr(f: unsafe extern "C" fn()) -> u64 {
    f as *const () as usize as u64
}

fn jmp_rel32_bytes(from: u64, to: u64) -> [u8; 5] {
    let rel = to.wrapping_sub(from + 5) as i32;
    let r = rel.to_le_bytes();
    [0xe9, r[0], r[1], r[2], r[3]]
}

fn split_jmp5(b: [u8; 5]) -> (u64, u64) {
    let lo4 = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as u64;
    (lo4, b[4] as u64)
}

struct Layout {
    alloc_ec: u64,
    alloc_scratch: u64,
    alloc_ffwd: u64,
    free_ec: u64,
    free_thunk: u64,
    slots: u64,
    alloc_hook: u64,
    free_hook: u64,
    patcher: u64,
    patcher_end: u64,
    ctx: u64,
    clean_alloc_ffwd: Vec<u8>,
    clean_free_ec: Vec<u8>,
}

/// Assemble the mock x64 bodies (alloc_ffwd, free_ec, alloc_hook, free_hook, guest patcher) and
/// lay out the clean pages, then register `X64_HEAP` once so `EntryWatch` snapshots clean bytes.
fn setup_layout() -> &'static Layout {
    static L: std::sync::OnceLock<Layout> = std::sync::OnceLock::new();
    L.get_or_init(|| {
        let src = "\
_alloc_ffwd:
    pushfq
    clflush (%rbx)
    mov (%rbx), %rax
    addq $0x40, (%rbx)
    incq 8(%rbx)
    popfq
    ret
_free_ec:
    pushfq
    clflush (%rbx)
    mov $1, %eax
    incq 8(%rbx)
    popfq
    ret
_alloc_hook:
    pushfq
    mov (%rbx), %rax
    addq $0x40, (%rbx)
    incq 48(%rbx)
    popfq
    ret
_free_hook:
    pushfq
    mov $1, %eax
    incq 56(%rbx)
    popfq
    ret
_patcher:
    mov 64(%rbx), %rax
    cmpq $0, 96(%rbx)
    jne 1f
    mov 72(%rbx), %ecx
    mov %ecx, (%rax)
    mov 80(%rbx), %cl
    mov %cl, 4(%rax)
    jmp 2f
1:
    mov 72(%rbx), %rcx
    mov %rcx, (%rax)
2:
    nop
_patcher_end:
";
        let obj = testkit::assemble(src).expect("assemble mock exports, hooks, and patcher");
        let clean_alloc_ffwd = obj.func("alloc_ffwd").to_vec();
        let clean_free_ec = obj.func("free_ec").to_vec();
        let alloc_hook_bytes = obj.func("alloc_hook").to_vec();
        let free_hook_bytes = obj.func("free_hook").to_vec();
        let patcher_bytes = obj.func("patcher").to_vec();

        let w = testkit::window();
        let alloc_ec = w.code + ALLOC_EC_OFF;
        let alloc_scratch = w.code + ALLOC_SCRATCH_OFF;
        let alloc_ffwd = w.code + ALLOC_FFWD_OFF;
        let free_ec = w.code + FREE_EC_OFF;
        let free_thunk = w.code + FREE_THUNK_OFF;
        let slots = w.code + SLOTS_OFF;
        let alloc_hook = w.code + HOOKS_OFF;
        let free_hook = w.code + HOOKS_OFF + 0x100;
        let patcher = w.code + PATCHER_OFF;
        let patcher_end = patcher + patcher_bytes.len() as u64 - 1;

        // SAFETY: testkit window is mapped RW for the process; caller holds testkit::lock().
        unsafe {
            std::ptr::copy_nonoverlapping(
                alloc_hook_bytes.as_ptr(),
                alloc_hook as *mut u8,
                alloc_hook_bytes.len(),
            );
            std::ptr::copy_nonoverlapping(
                free_hook_bytes.as_ptr(),
                free_hook as *mut u8,
                free_hook_bytes.len(),
            );
            std::ptr::copy_nonoverlapping(
                patcher_bytes.as_ptr(),
                patcher as *mut u8,
                patcher_bytes.len(),
            );
        }

        let layout = Layout {
            alloc_ec,
            alloc_scratch,
            alloc_ffwd,
            free_ec,
            free_thunk,
            slots,
            alloc_hook,
            free_hook,
            patcher,
            patcher_end,
            ctx: w.data + 0x1000,
            clean_alloc_ffwd,
            clean_free_ec,
        };
        restore_clean(&layout);

        static ABI: std::sync::OnceLock<Box<Abi>> = std::sync::OnceLock::new();
        let a = ABI.get_or_init(|| {
            Box::new(Abi {
                version: X64_HEAP_ABI,
                enabled: 1,
                teb_slot: TEB_SLOT,
                alloc_leaf: addr(vmm_xhh_alloc_leaf),
                free_leaf: addr(vmm_xhh_free_leaf),
            })
        });
        let _ = X64_HEAP.set(X64Heap::new(alloc_ec, free_ec, &**a as *const Abi as u64));
        let h = X64_HEAP.get().expect("X64_HEAP registered");
        assert!(h.alloc_watch.valid, "alloc_ec watch must be valid");
        assert_eq!(
            h.alloc_watch.ffwd_addr, alloc_ffwd,
            ".hexpthk fast-forward sequence must decode to alloc_ffwd"
        );
        assert!(h.alloc_watch.ffwd_valid, "alloc_ffwd watch must be valid");
        assert!(h.free_watch.valid, "free_ec watch must be valid");
        layout
    })
}

/// Restore clean bytes on `alloc_ec` (`.hexpthk` FFS), `alloc_ffwd`, `free_ec`, and `free_thunk`.
/// Must be called when no live Emulator owns those pages (after dropping the previous Emulator).
fn restore_clean(l: &Layout) {
    // Authentic 14-byte ARM64EC `.hexpthk` fast-forward sequence:
    // mov rax, rsp; mov [rax+0x20], rbx; push rbp; pop rbp; jmp alloc_ffwd
    let rel = l.alloc_ffwd.wrapping_sub(l.alloc_ec + 14) as i32;
    let r = rel.to_le_bytes();
    let ffs: [u8; 14] = [
        0x48, 0x8b, 0xc4, 0x48, 0x89, 0x58, 0x20, 0x55, 0x5d, 0xe9, r[0], r[1], r[2], r[3],
    ];
    // `jmp [rip + disp32]` targeting IAT slot `l.slots + 0x10` (holds `l.free_ec`).
    let t_rel = (l.slots + 0x10).wrapping_sub(l.free_thunk + 6) as i32;
    let tr = t_rel.to_le_bytes();
    let thunk: [u8; 6] = [0xff, 0x25, tr[0], tr[1], tr[2], tr[3]];

    // SAFETY: testkit window pages owned under testkit::lock(), writable once prior Emulator dropped.
    unsafe {
        std::ptr::write_bytes((l.alloc_ec - 8) as *mut u8, 0x90, 32);
        std::ptr::copy_nonoverlapping(ffs.as_ptr(), l.alloc_ec as *mut u8, ffs.len());
        *(l.alloc_scratch as *mut u64) = 0;

        std::ptr::write_bytes((l.alloc_ffwd - 8) as *mut u8, 0x90, 64);
        std::ptr::copy_nonoverlapping(
            l.clean_alloc_ffwd.as_ptr(),
            l.alloc_ffwd as *mut u8,
            l.clean_alloc_ffwd.len(),
        );

        std::ptr::write_bytes((l.free_ec - 8) as *mut u8, 0x90, 64);
        std::ptr::copy_nonoverlapping(
            l.clean_free_ec.as_ptr(),
            l.free_ec as *mut u8,
            l.clean_free_ec.len(),
        );

        std::ptr::write_bytes((l.free_thunk - 8) as *mut u8, 0x90, 32);
        std::ptr::copy_nonoverlapping(thunk.as_ptr(), l.free_thunk as *mut u8, thunk.len());

        *((l.slots + 0x10) as *mut u64) = l.free_ec;
    }
}

fn write_jmp_hook(target: u64, hook: u64) {
    let b = jmp_rel32_bytes(target, hook);
    // SAFETY: target is inside testkit::window() under testkit::lock().
    unsafe {
        std::ptr::copy_nonoverlapping(b.as_ptr(), target as *mut u8, b.len());
    }
}

/// Load a tight self-loop guest program (modeled on `x64_heap_bind.rs`: no internal branch so
/// `0: ... dec %r12d; jnz 0b` compiles as a single self-loop block) at `w.code`.
fn load_self_loop(hoisted: bool, iters: u32) -> u64 {
    let body = format!(
        "Lb:\n\
         mov $0x1111, %ebp; mov $0x2222, %esi; mov $0x3333, %edi; \
         mov $0x7777, %eax; movq %rax, %xmm6; mov ${iters}, %r12d; \
         xor %r13d, %r13d; xor %r15d, %r15d; HOIST \
         0: mov 40(%rbx), %rcx; xor %edx, %edx; mov $0x20, %r8d; cmp %rsi, %rbp; \
         ACALL adc $0, %r15; add %rax, %r13; \
         mov 40(%rbx), %rcx; xor %edx, %edx; mov %rax, %r8; cmp %rbp, %rsi; \
         call *(Lb+0x8008)(%rip); adc %rax, %r15; dec %r12d; jnz 0b; \
         cmp %rdi, %r13; nop"
    );
    let (hoist, acall) = if hoisted {
        ("mov (Lb+0x8000)(%rip), %r14; jmp 0f;", "call *%r14;")
    } else {
        ("mov $0x5555, %r14d;", "call *(Lb+0x8000)(%rip);")
    };
    let body = body.replace("HOIST", hoist).replace("ACALL", acall);
    let src = format!("_p:\n{}\n_e:\n", body.replace("; ", "\n"));
    let obj = testkit::assemble(&src).expect("assemble self-loop");
    let code = obj.func("p").to_vec();
    let w = testkit::window();
    // Only touch [w.code, w.code + PATCHER_OFF); preserves patcher, hooks, slots, and exports.
    // SAFETY: under testkit::lock().
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, PATCHER_OFF as usize);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    w.code + code.len() as u64 - 1
}

/// Load a guest loop that installs an inline hook mid-loop inside a single uninterrupted
/// `emu.run()` call (at `r12d == patch_iter`, kept below `tier2_heat` so the write executes
/// inside Tier-1 JIT-compiled code rather than a Tier-2 interpreter profile).
fn load_in_loop_patch(hoisted: bool, iters: u32) -> u64 {
    let body = format!(
        "Lb:\n\
         mov $0x1111, %ebp; mov $0x2222, %esi; mov $0x3333, %edi; \
         mov $0x7777, %eax; movq %rax, %xmm6; mov ${iters}, %r12d; \
         xor %r13d, %r13d; xor %r15d, %r15d; HOIST \
         0: cmp 88(%rbx), %r12; jne 1f; \
         mov 64(%rbx), %rax; mov 72(%rbx), %ecx; mov %ecx, (%rax); \
         mov 80(%rbx), %cl; mov %cl, 4(%rax); \
         1: mov 40(%rbx), %rcx; xor %edx, %edx; mov $0x20, %r8d; cmp %rsi, %rbp; \
         ACALL adc $0, %r15; add %rax, %r13; \
         mov 40(%rbx), %rcx; xor %edx, %edx; mov %rax, %r8; cmp %rbp, %rsi; \
         call *(Lb+0x8008)(%rip); adc %rax, %r15; dec %r12d; jnz 0b; \
         cmp %rdi, %r13; nop"
    );
    let (hoist, acall) = if hoisted {
        ("mov (Lb+0x8000)(%rip), %r14; jmp 0f;", "call *%r14;")
    } else {
        ("mov $0x5555, %r14d;", "call *(Lb+0x8000)(%rip);")
    };
    let body = body.replace("HOIST", hoist).replace("ACALL", acall);
    let src = format!("_p:\n{}\n_e:\n", body.replace("; ", "\n"));
    let obj = testkit::assemble(&src).expect("assemble in-loop patch");
    let code = obj.func("p").to_vec();
    let w = testkit::window();
    // SAFETY: under testkit::lock().
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, PATCHER_OFF as usize);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    w.code + code.len() as u64 - 1
}

struct RunOut {
    gpr: [u64; 16],
    flags: u64,
    xmm6: [u64; 2],
    ctx: Ctx,
}

fn run_at(
    emu: &mut Emulator,
    l: &Layout,
    entry: u64,
    end: u64,
    slots: [u64; 2],
    init_ctx: Ctx,
) -> RunOut {
    let w = testkit::window();
    let gs = w.data + 0x2000;
    // SAFETY: testkit window data/slots pages owned under testkit::lock().
    unsafe {
        *(l.slots as *mut [u64; 2]) = slots;
        *(l.ctx as *mut Ctx) = init_ctx;
        *((gs + TEB_SLOT) as *mut u64) = l.ctx;
    }
    let mut cpu = Box::new(CpuState::new());
    cpu.rip = entry;
    cpu.gs_base = gs;
    cpu.gpr[reg::RBX] = l.ctx;
    let sp = w.data + 0x8000;
    cpu.gpr[reg::RSP] = sp;
    // SAFETY: code, data and stack live in testkit::window().
    let exit = unsafe { emu.run(&mut cpu) };
    assert!(
        matches!(exit, Exit::Boundary(a) if a == end),
        "unexpected exit {exit:?} at rip {:#x}, expected end {end:#x}",
        cpu.rip
    );
    assert_eq!(cpu.gpr[reg::RSP], sp, "RSP unbalanced");
    let mut gpr = cpu.gpr;
    gpr[reg::R9] = 0;
    gpr[reg::R10] = 0;
    gpr[reg::R11] = 0;
    // SAFETY: ctx lives in testkit::window().data.
    let ctx = unsafe { *(l.ctx as *const Ctx) };
    RunOut {
        gpr,
        flags: cpu.rflags() & fl::ARITH,
        xmm6: cpu.xmm[6],
        ctx,
    }
}

/// Run the guest patcher block inside `emu` so the write executes as guest JIT code and faults
/// through SMC on this `Emulator`.
fn guest_patch_jmp(emu: &mut Emulator, l: &Layout, slots: [u64; 2], target: u64, hook: u64) {
    let (lo4, hi1) = split_jmp5(jmp_rel32_bytes(target, hook));
    let mut ctx = base_ctx();
    ctx.patch_addr = target;
    ctx.patch_lo4 = lo4;
    ctx.patch_hi1 = hi1;
    ctx.patch_mode = 0;
    run_at(emu, l, l.patcher, l.patcher_end, slots, ctx);
}

fn guest_patch_u64(emu: &mut Emulator, l: &Layout, slots: [u64; 2], target: u64, val: u64) {
    let mut ctx = base_ctx();
    ctx.patch_addr = target;
    ctx.patch_lo4 = val;
    ctx.patch_mode = 1;
    run_at(emu, l, l.patcher, l.patcher_end, slots, ctx);
}

fn make_emu(cfg: Config, end: u64, l: &Layout) -> Emulator {
    let mut e = Emulator::with_config(Mode::Jit, cfg);
    e.add_exit(end);
    e.add_exit(l.patcher_end);
    e
}

fn base_ctx() -> Ctx {
    Ctx {
        bump: BUMP,
        magic: MAGIC,
        handle: MAGIC,
        ..Ctx::default()
    }
}

fn expected_sum(n: u64) -> u64 {
    (0..n).map(|k| BUMP + 0x40 * k).sum()
}

#[test]
fn x64_heap_inline_hook_safety() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let l = setup_layout();
    let w = testkit::window();
    let engine = vmmate_xtajit::x64_config();
    assert!(
        engine.inline_ec && engine.x64_heap,
        "engine default config must have inline_ec and x64_heap enabled"
    );

    let configs = [
        ("engine", engine),
        (
            "toggled_flags_ic",
            Config {
                x64_flags_calls: !engine.x64_flags_calls,
                ic_calls: !engine.ic_calls,
                ..engine
            },
        ),
    ];

    for (cname, cfg) in configs {
        for hoisted in [false, true] {
            let slots = [l.alloc_ec, if hoisted { l.free_thunk } else { l.free_ec }];
            let first = u64::from(hoisted);
            let tag = format!("{cname} hoisted={hoisted}");

            // Reference run with binding OFF (30 iterations) for GPR/flags/XMM6 comparison.
            restore_clean(l);
            let end30 = load_self_loop(hoisted, 30);
            let ref30 = {
                let mut emu = make_emu(
                    Config {
                        x64_heap: false,
                        ..cfg
                    },
                    end30,
                    l,
                );
                run_at(&mut emu, l, w.code, end30, slots, base_ctx())
            };
            assert_eq!(ref30.gpr[reg::R13], expected_sum(30), "{tag}: ref sum");
            assert_eq!(ref30.gpr[reg::R15], 60, "{tag}: ref flags carry");

            // ---- Scenario 1a: mid-run guest inline hook on alloc_ec (live self-loop block) ----
            {
                restore_clean(l);
                let end = load_self_loop(hoisted, 30);
                let mut emu = make_emu(cfg, end, l);
                // Phase 1: warm & run 30 iterations bound to leaves (at most 1 iteration probes
                // tier 2 before giving up at alloc_ffwd's stop instruction, mirroring real
                // ARM64EC `#RtlAllocateHeap`'s native exit).
                let p1 = run_at(&mut emu, l, w.code, end, slots, base_ctx());
                assert!(
                    p1.ctx.alloc_leaf_hits >= 29 - first,
                    "{tag} S1a p1 alloc hits: {}",
                    p1.ctx.alloc_leaf_hits
                );
                assert_eq!(p1.ctx.free_leaf_hits, 30, "{tag} S1a p1 free hits");
                assert_eq!(p1.ctx.alloc_hook_calls, 0, "{tag} S1a p1 hook calls");

                // Guest writes inline hook onto alloc_ec while the bound self-loop is live.
                let disarms_before = X64_HEAP_DISARMS.load(Ordering::Relaxed);
                guest_patch_jmp(&mut emu, l, slots, l.alloc_ec, l.alloc_hook);
                assert!(
                    X64_HEAP_DISARMS.load(Ordering::Relaxed) > disarms_before,
                    "{tag} S1a: mid-run alloc_ec hook must disarm"
                );

                // Phase 2: re-enter the same loop; hook MUST see EVERY alloc call.
                let p2 = run_at(&mut emu, l, w.code, end, slots, base_ctx());
                assert_eq!(
                    p2.ctx.alloc_hook_calls, 30,
                    "{tag} S1a p2: hook must see EVERY alloc call after install"
                );
                assert_eq!(
                    p2.ctx.alloc_leaf_hits, 0,
                    "{tag} S1a p2: no alloc leaf hits"
                );
                assert_eq!(
                    p2.ctx.free_leaf_hits, 30,
                    "{tag} S1a p2: HeapFree leaf stays armed when only alloc_ec is hooked"
                );
                assert_eq!(p2.gpr[reg::R13], ref30.gpr[reg::R13], "{tag} S1a: R13 sum");
                assert_eq!(
                    p2.gpr[reg::R15],
                    ref30.gpr[reg::R15],
                    "{tag} S1a: R15 flags"
                );
                assert_eq!(
                    (p2.flags, p2.xmm6),
                    (ref30.flags, ref30.xmm6),
                    "{tag} S1a: flags/XMM6"
                );
            }

            // ---- Scenario 1b: single uninterrupted emu.run() installing hook inside the loop ----
            {
                restore_clean(l);
                let end = load_in_loop_patch(hoisted, 12);
                let (lo4, hi1) = split_jmp5(jmp_rel32_bytes(l.alloc_ec, l.alloc_hook));
                let mut ctx = base_ctx();
                ctx.patch_addr = l.alloc_ec;
                ctx.patch_lo4 = lo4;
                ctx.patch_hi1 = hi1;
                ctx.patch_iter = 6; // first 6 iters (r12=12..7) hit leaf, last 6 (r12=6..1) hit hook

                let disarms_before = X64_HEAP_DISARMS.load(Ordering::Relaxed);
                let mut emu = make_emu(cfg, end, l);
                let out = run_at(&mut emu, l, w.code, end, slots, ctx);
                assert!(
                    X64_HEAP_DISARMS.load(Ordering::Relaxed) > disarms_before,
                    "{tag} S1b: in-loop alloc_ec hook must disarm"
                );
                assert_eq!(
                    out.ctx.alloc_hook_calls, 6,
                    "{tag} S1b: in-loop hook must see EVERY alloc call after install"
                );
                assert!(
                    out.ctx.alloc_leaf_hits >= 6 - first && out.ctx.alloc_leaf_hits <= 6,
                    "{tag} S1b: pre-hook calls hit leaf in Tier 1 (got {})",
                    out.ctx.alloc_leaf_hits
                );
                assert!(
                    out.ctx.free_leaf_hits >= 11,
                    "{tag} S1b: HeapFree stays armed (got {})",
                    out.ctx.free_leaf_hits
                );
                assert_eq!(out.gpr[reg::R13], expected_sum(12), "{tag} S1b: R13 sum");
                assert_eq!(out.gpr[reg::R15], 24, "{tag} S1b: R15 flags");
            }

            // ---- Scenario 2: pre-bind inline hook on alloc_ec ----
            {
                restore_clean(l);
                write_jmp_hook(l.alloc_ec, l.alloc_hook);
                let end = load_self_loop(hoisted, 30);
                let mut emu = make_emu(cfg, end, l);
                let out = run_at(&mut emu, l, w.code, end, slots, base_ctx());
                assert_eq!(
                    out.ctx.alloc_hook_calls, 30,
                    "{tag} S2: pre-bind hook must see ALL 30 alloc calls"
                );
                assert_eq!(
                    out.ctx.alloc_leaf_hits, 0,
                    "{tag} S2: pre-bind hooked alloc_ec must never hit leaf"
                );
                assert!(
                    out.ctx.free_leaf_hits >= 29,
                    "{tag} S2: unhooked free_ec/free_thunk must still hit leaf (got {})",
                    out.ctx.free_leaf_hits
                );
                assert_eq!(out.gpr[reg::R13], ref30.gpr[reg::R13], "{tag} S2: R13 sum");
                assert_eq!(
                    out.gpr[reg::R15],
                    ref30.gpr[reg::R15],
                    "{tag} S2: R15 flags"
                );
            }

            // ---- Scenario 3: HeapFree ff 25 thunk inline hook (mid-run & pre-bind) ----
            if hoisted {
                // 3a: mid-run inline hook on free_thunk
                restore_clean(l);
                let end = load_self_loop(true, 30);
                let mut emu = make_emu(cfg, end, l);
                let p1 = run_at(&mut emu, l, w.code, end, slots, base_ctx());
                assert_eq!(p1.ctx.free_leaf_hits, 30, "{tag} S3a p1 free hits");

                let disarms_before = X64_HEAP_DISARMS.load(Ordering::Relaxed);
                guest_patch_jmp(&mut emu, l, slots, l.free_thunk, l.free_hook);
                assert!(
                    X64_HEAP_DISARMS.load(Ordering::Relaxed) > disarms_before,
                    "{tag} S3a: mid-run free_thunk hook must disarm"
                );

                let p2 = run_at(&mut emu, l, w.code, end, slots, base_ctx());
                assert_eq!(
                    p2.ctx.free_hook_calls, 30,
                    "{tag} S3a p2: thunk hook must see EVERY HeapFree call after install"
                );
                assert_eq!(p2.ctx.free_leaf_hits, 0, "{tag} S3a p2: no free leaf hits");
                assert!(
                    p2.ctx.alloc_leaf_hits >= 29 - first,
                    "{tag} S3a p2: HeapAlloc leaf stays armed when only free_thunk is hooked (got {})",
                    p2.ctx.alloc_leaf_hits
                );
                assert_eq!(p2.gpr[reg::R13], ref30.gpr[reg::R13], "{tag} S3a: R13 sum");
                assert_eq!(
                    (p2.flags, p2.xmm6),
                    (ref30.flags, ref30.xmm6),
                    "{tag} S3a: flags/XMM6"
                );

                // 3b: pre-bind inline hook on free_thunk
                restore_clean(l);
                write_jmp_hook(l.free_thunk, l.free_hook);
                let end = load_self_loop(true, 30);
                let mut emu = make_emu(cfg, end, l);
                let out = run_at(&mut emu, l, w.code, end, slots, base_ctx());
                assert_eq!(
                    out.ctx.free_hook_calls, 30,
                    "{tag} S3b: pre-bind thunk hook must see ALL 30 HeapFree calls"
                );
                assert_eq!(
                    out.ctx.free_leaf_hits, 0,
                    "{tag} S3b: pre-bind hooked free_thunk must never hit leaf"
                );
                assert!(
                    out.ctx.alloc_leaf_hits >= 29 - first,
                    "{tag} S3b: unhooked HeapAlloc must still hit leaf (got {})",
                    out.ctx.alloc_leaf_hits
                );
            }

            // ---- Scenario 4: .hexpthk fast-forward target (#RtlAllocateHeap) inline hook ----
            {
                // 4a: mid-run inline hook on alloc_ffwd while alloc_ec itself is untouched
                restore_clean(l);
                let end = load_self_loop(hoisted, 30);
                let mut emu = make_emu(cfg, end, l);
                let p1 = run_at(&mut emu, l, w.code, end, slots, base_ctx());
                assert!(
                    p1.ctx.alloc_leaf_hits >= 29 - first,
                    "{tag} S4a p1 alloc hits: {}",
                    p1.ctx.alloc_leaf_hits
                );

                let disarms_before = X64_HEAP_DISARMS.load(Ordering::Relaxed);
                guest_patch_jmp(&mut emu, l, slots, l.alloc_ffwd, l.alloc_hook);
                assert!(
                    X64_HEAP_DISARMS.load(Ordering::Relaxed) > disarms_before,
                    "{tag} S4a: mid-run .hexpthk target hook must disarm"
                );

                let p2 = run_at(&mut emu, l, w.code, end, slots, base_ctx());
                assert_eq!(
                    p2.ctx.alloc_hook_calls, 30,
                    "{tag} S4a p2: .hexpthk target hook must see EVERY alloc call after install"
                );
                assert_eq!(
                    p2.ctx.alloc_leaf_hits, 0,
                    "{tag} S4a p2: no alloc leaf hits"
                );
                assert_eq!(
                    p2.ctx.free_leaf_hits, 30,
                    "{tag} S4a p2: HeapFree stays armed"
                );
                assert_eq!(p2.gpr[reg::R13], ref30.gpr[reg::R13], "{tag} S4a: R13 sum");
                assert_eq!(
                    (p2.flags, p2.xmm6),
                    (ref30.flags, ref30.xmm6),
                    "{tag} S4a: flags/XMM6"
                );

                // 4b: pre-bind inline hook on alloc_ffwd while alloc_ec itself is untouched
                restore_clean(l);
                write_jmp_hook(l.alloc_ffwd, l.alloc_hook);
                let end = load_self_loop(hoisted, 30);
                let mut emu = make_emu(cfg, end, l);
                let out = run_at(&mut emu, l, w.code, end, slots, base_ctx());
                assert_eq!(
                    out.ctx.alloc_hook_calls, 30,
                    "{tag} S4b: pre-bind .hexpthk target hook must see ALL 30 alloc calls"
                );
                assert_eq!(
                    out.ctx.alloc_leaf_hits, 0,
                    "{tag} S4b: pre-bind hooked .hexpthk target must never hit leaf"
                );
            }

            // ---- Scenario 5: same-page unrelated write false positive -> re-arm -> later real hook ----
            {
                restore_clean(l);
                let end = load_self_loop(hoisted, 30);
                let mut emu = make_emu(cfg, end, l);

                // Phase 1: warm and hit leaves.
                let p1 = run_at(&mut emu, l, w.code, end, slots, base_ctx());
                assert!(
                    p1.ctx.alloc_leaf_hits >= 29 - first,
                    "{tag} S5 p1 alloc hits: {}",
                    p1.ctx.alloc_leaf_hits
                );

                // Unrelated write on alloc_ec's 16 KiB page (outside [-8, +16)): must fault and
                // disarm, dropping/parking the loop block.
                let disarms_before = X64_HEAP_DISARMS.load(Ordering::Relaxed);
                guest_patch_u64(&mut emu, l, slots, l.alloc_scratch, 0x1234_5678_9abc_def0);
                // SAFETY: scratch word in testkit::window().code.
                let scratch = unsafe { *(l.alloc_scratch as *const u64) };
                assert_eq!(
                    scratch, 0x1234_5678_9abc_def0,
                    "{tag} S5: unrelated write landed"
                );
                let disarms_mid = X64_HEAP_DISARMS.load(Ordering::Relaxed);
                assert!(
                    disarms_mid > disarms_before,
                    "{tag} S5: same-page unrelated write must disarm"
                );

                // Phase 2: re-enter loop -> retranslation/revive sees alloc_ec intact -> re-arms!
                let p2 = run_at(&mut emu, l, w.code, end, slots, base_ctx());
                assert!(
                    p2.ctx.alloc_leaf_hits >= 29 - first,
                    "{tag} S5 p2: re-armed binding must hit alloc leaf again (got {})",
                    p2.ctx.alloc_leaf_hits
                );
                assert_eq!(p2.ctx.free_leaf_hits, 30, "{tag} S5 p2: free hits");
                assert_eq!(p2.ctx.alloc_hook_calls, 0, "{tag} S5 p2: no hook calls");

                // Phase 3: install a REAL inline hook on alloc_ec -> re-armed page must still trap!
                guest_patch_jmp(&mut emu, l, slots, l.alloc_ec, l.alloc_hook);
                assert!(
                    X64_HEAP_DISARMS.load(Ordering::Relaxed) > disarms_mid,
                    "{tag} S5 p3: real hook after re-arm must disarm again"
                );
                let p3 = run_at(&mut emu, l, w.code, end, slots, base_ctx());
                assert_eq!(
                    p3.ctx.alloc_hook_calls, 30,
                    "{tag} S5 p3: real hook after re-arm must see EVERY alloc call"
                );
                assert_eq!(p3.ctx.alloc_leaf_hits, 0, "{tag} S5 p3: no alloc leaf hits");
                assert_eq!(
                    p3.gpr[reg::R13],
                    ref30.gpr[reg::R13],
                    "{tag} S5 p3: R13 sum"
                );
                assert_eq!(
                    (p3.flags, p3.xmm6),
                    (ref30.flags, ref30.xmm6),
                    "{tag} S5 p3: flags/XMM6"
                );
            }

            // ---- Scenario 6: disarmed guard (generation-tagged poison) must NOT match zeroed IAT ----
            {
                restore_clean(l);
                let end = load_self_loop(hoisted, 5);
                let mut emu = make_emu(cfg, end, l);

                // Phase 1: warm and compile the bound call site.
                let p1 = run_at(&mut emu, l, w.code, end, slots, base_ctx());
                assert!(
                    p1.ctx.alloc_leaf_hits >= 4 - first,
                    "{tag} S6 p1 alloc hits: {}",
                    p1.ctx.alloc_leaf_hits
                );

                // Disarm alloc_ec via inline hook so its live guard slot holds a fresh poison tag.
                guest_patch_jmp(&mut emu, l, slots, l.alloc_ec, l.alloc_hook);
                assert!(
                    x64_heap_is_poison_for_tests(x64_heap_guard_for_tests(true, false)),
                    "{tag} S6: disarmed alloc guard must be in poison range"
                );

                // Phase 2: zero the alloc IAT slot (`X16 == 0` at the bound call site). Because
                // every poison tag is in `[0xffff_ffff_0000_0000, u64::MAX]`, `guard ^ 0 != 0`
                // takes the ordinary call and faults at address 0 instead of running the leaf.
                let gs = w.data + 0x2000;
                // SAFETY: testkit window pages owned under testkit::lock().
                unsafe {
                    *(l.slots as *mut [u64; 2]) = [0, slots[1]];
                    *(l.ctx as *mut Ctx) = base_ctx();
                    *((gs + TEB_SLOT) as *mut u64) = l.ctx;
                }
                let mut cpu = Box::new(CpuState::new());
                cpu.rip = w.code;
                cpu.gs_base = gs;
                cpu.gpr[reg::RBX] = l.ctx;
                cpu.gpr[reg::RSP] = w.data + 0x8000;
                // SAFETY: code, data and stack live in testkit::window().
                let exit = unsafe { emu.run(&mut cpu) };
                // SAFETY: ctx lives in testkit::window().data.
                let ctx_after = unsafe { *(l.ctx as *const Ctx) };
                assert!(
                    matches!(exit, Exit::Fault(_)) && cpu.rip == 0,
                    "{tag} S6: zeroed IAT after disarm must fault at 0, got {exit:?} rip={:#x}",
                    cpu.rip
                );
                assert_eq!(
                    ctx_after.alloc_leaf_hits, 0,
                    "{tag} S6: zeroed IAT after disarm must never enter alloc leaf"
                );
            }

            // ---- Scenario 7: deterministic pre-publish vs disarm interleaving (zero residual window) ----
            {
                static TARGET: AtomicU64 = AtomicU64::new(0);
                static HOOK_FN: AtomicU64 = AtomicU64::new(0);
                static FIRED: AtomicBool = AtomicBool::new(false);
                static GUARD_AT_DISARM: AtomicU64 = AtomicU64::new(0);
                static IS_THUNK: AtomicBool = AtomicBool::new(false);

                fn inject_disarm_and_hook(arm_addr: u64) {
                    let target = TARGET.load(Ordering::SeqCst);
                    if arm_addr != target {
                        return;
                    }
                    set_x64_heap_pre_publish_hook(None);
                    // Simulate `smc::release_written`: disarm_range mints a fresh poison word,
                    // `mprotect` grants write access, then the guest hook bytes land in memory.
                    x64_heap_disarm_range_for_tests(target, target + 1);
                    let is_thunk = IS_THUNK.load(Ordering::SeqCst);
                    GUARD_AT_DISARM.store(
                        x64_heap_guard_for_tests(!is_thunk, is_thunk),
                        Ordering::SeqCst,
                    );
                    // SAFETY: `target` is on a 16 KiB host page in `testkit::window().code`.
                    unsafe {
                        let ps = libc::sysconf(libc::_SC_PAGESIZE) as u64;
                        let page = target & !(ps - 1);
                        assert_eq!(
                            libc::mprotect(
                                page as *mut libc::c_void,
                                ps as usize,
                                libc::PROT_READ | libc::PROT_WRITE,
                            ),
                            0,
                            "mprotect RW for simulated release_written"
                        );
                    }
                    write_jmp_hook(target, HOOK_FN.load(Ordering::SeqCst));
                    FIRED.store(true, Ordering::SeqCst);
                }

                // 7a: disarm + hook write between pre-check and CAS publish on `alloc_ec`.
                // Proves the CAS rejects stale `v0` without publishing `l.alloc_ec`, the guard
                // stays poisoned, and every alloc call reaches `alloc_hook`.
                {
                    restore_clean(l);
                    x64_heap_disarm_range_for_tests(l.alloc_ec, l.alloc_ec + 1);
                    let g_before = x64_heap_guard_for_tests(true, false);
                    assert!(x64_heap_is_poison_for_tests(g_before));

                    TARGET.store(l.alloc_ec, Ordering::SeqCst);
                    HOOK_FN.store(l.alloc_hook, Ordering::SeqCst);
                    IS_THUNK.store(false, Ordering::SeqCst);
                    FIRED.store(false, Ordering::SeqCst);
                    GUARD_AT_DISARM.store(0, Ordering::SeqCst);
                    let cas_fails_before = X64_HEAP_CAS_FAILS.load(Ordering::Relaxed);
                    set_x64_heap_pre_publish_hook(Some(inject_disarm_and_hook));

                    let end = load_self_loop(hoisted, 30);
                    let mut emu = make_emu(cfg, end, l);
                    let out = run_at(&mut emu, l, w.code, end, slots, base_ctx());
                    set_x64_heap_pre_publish_hook(None);

                    assert!(FIRED.load(Ordering::SeqCst), "{tag} S7a: hook must fire");
                    assert!(
                        X64_HEAP_CAS_FAILS.load(Ordering::Relaxed) > cas_fails_before,
                        "{tag} S7a: CAS publish must reject stale v0 without publishing"
                    );
                    let g_disarm = GUARD_AT_DISARM.load(Ordering::SeqCst);
                    let g_after = x64_heap_guard_for_tests(true, false);
                    assert!(x64_heap_is_poison_for_tests(g_disarm));
                    assert!(x64_heap_is_poison_for_tests(g_after));
                    assert_ne!(
                        g_disarm, g_before,
                        "{tag} S7a: disarm on already-poisoned slot must advance poison generation"
                    );
                    assert_ne!(g_after, l.alloc_ec);
                    assert_eq!(
                        out.ctx.alloc_hook_calls, 30,
                        "{tag} S7a: hook must see EVERY alloc call (leaf_hits={}, export_calls={}, free_leaf_hits={})",
                        out.ctx.alloc_leaf_hits, out.ctx.export_calls, out.ctx.free_leaf_hits,
                    );
                    assert_eq!(
                        out.ctx.alloc_leaf_hits, 0,
                        "{tag} S7a: zero alloc leaf hits"
                    );
                }

                // 7b: same interleaving on `free_thunk` (when hoisted).
                if hoisted {
                    restore_clean(l);
                    x64_heap_disarm_range_for_tests(l.free_thunk, l.free_thunk + 1);
                    let g_before = x64_heap_guard_for_tests(false, true);
                    assert!(x64_heap_is_poison_for_tests(g_before));

                    TARGET.store(l.free_thunk, Ordering::SeqCst);
                    HOOK_FN.store(l.free_hook, Ordering::SeqCst);
                    IS_THUNK.store(true, Ordering::SeqCst);
                    FIRED.store(false, Ordering::SeqCst);
                    GUARD_AT_DISARM.store(0, Ordering::SeqCst);
                    let cas_fails_before = X64_HEAP_CAS_FAILS.load(Ordering::Relaxed);
                    set_x64_heap_pre_publish_hook(Some(inject_disarm_and_hook));

                    let end = load_self_loop(true, 30);
                    let mut emu = make_emu(cfg, end, l);
                    let out = run_at(&mut emu, l, w.code, end, slots, base_ctx());
                    set_x64_heap_pre_publish_hook(None);

                    assert!(FIRED.load(Ordering::SeqCst), "{tag} S7b: hook must fire");
                    assert!(
                        X64_HEAP_CAS_FAILS.load(Ordering::Relaxed) > cas_fails_before,
                        "{tag} S7b: thunk CAS publish must reject stale v0 without publishing"
                    );
                    let g_disarm = GUARD_AT_DISARM.load(Ordering::SeqCst);
                    let g_after = x64_heap_guard_for_tests(false, true);
                    assert!(x64_heap_is_poison_for_tests(g_disarm));
                    assert!(x64_heap_is_poison_for_tests(g_after));
                    assert_ne!(g_disarm, g_before);
                    assert_ne!(g_after, l.free_thunk);
                    assert_eq!(
                        out.ctx.free_hook_calls, 30,
                        "{tag} S7b: thunk hook must see EVERY free call"
                    );
                    assert_eq!(out.ctx.free_leaf_hits, 0, "{tag} S7b: zero free leaf hits");
                }

                // 7c: opposite order — arm publishes first, then disarm after publish poisons it
                // to a fresh tag and every subsequent call reaches the hook.
                {
                    restore_clean(l);
                    let end = load_self_loop(hoisted, 10);
                    let mut emu = make_emu(cfg, end, l);
                    let p1 = run_at(&mut emu, l, w.code, end, slots, base_ctx());
                    assert!(p1.ctx.alloc_leaf_hits >= 9 - first);
                    assert_eq!(
                        x64_heap_guard_for_tests(true, false),
                        l.alloc_ec,
                        "{tag} S7c: guard must be published before disarm"
                    );
                    guest_patch_jmp(&mut emu, l, slots, l.alloc_ec, l.alloc_hook);
                    let g_after = x64_heap_guard_for_tests(true, false);
                    assert!(
                        x64_heap_is_poison_for_tests(g_after),
                        "{tag} S7c: disarm after publish must poison guard"
                    );
                    let p2 = run_at(&mut emu, l, w.code, end, slots, base_ctx());
                    assert_eq!(
                        p2.ctx.alloc_hook_calls, 10,
                        "{tag} S7c: hook sees all calls"
                    );
                    assert_eq!(p2.ctx.alloc_leaf_hits, 0, "{tag} S7c: zero leaf hits");
                }
            }

            println!("{tag}: scenarios 1-7 passed");
        }
    }
}
