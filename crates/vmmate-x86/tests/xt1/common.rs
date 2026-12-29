//! Shared by the XT1 tests (ahead-of-time translation, x86-emulator.md 10.49): a PE32+ image with
//! a real section table, .pdata with unwind info and an export directory, and a corpus of small
//! functions shaped like a .NET start-up's cold code (prologue, a call, a test and a branch,
//! epilogue), each called once.
#![allow(dead_code, reason = "each test binary uses a part of it")]

use vmmate_x86::jit::{Config, smc};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

pub const SIZE: u64 = 0x40000;
pub const TEXT: u32 = 0x1000;
pub const TEXT_END: u32 = 0x31000;
pub const RDATA: u32 = 0x31000;
pub const PDATA: u32 = 0x31000;
pub const UNWIND: u32 = 0x37000;
pub const EXPORTS: u32 = 0x3b000;
/// The base relocation directory (`image_with`'s relocs).
pub const RELOC: u32 = 0x3c000;
pub const WTEXT: u32 = 0x3d000;
/// The exit every function returns to.
pub const EXIT: u32 = 0x30ff0;
/// A trigger function outside .pdata: running it queues the image (first miss) without
/// translating any staged function on the guest thread.
pub const TRIGGER: u32 = 0x30f00;
/// Bytes per corpus function.
pub const SLOT: u32 = 64;

#[derive(Clone, Copy, PartialEq)]
pub enum Unwind {
    Primary,
    Chained,
    None,
}

pub struct Fun {
    pub rva: u32,
    pub code: Vec<u8>,
    pub unwind: Unwind,
}

/// The process-wide settings of every XT1 test binary (`mode`: VMMATE_X86_TC), once.
pub fn setup(mode: &str) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let root = std::env::temp_dir().join(format!("vmm-xt1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // SAFETY: set before any Jit reads them (the first test of the binary; the others
        // wait on SERIAL).
        unsafe {
            std::env::set_var("VMMATE_X86_TC", mode);
            std::env::set_var("VMMATE_X86_TC_KEY", "5eed".repeat(16));
            std::env::set_var("VMMATE_X86_TC_CHECKPOINT_S", "0");
            std::env::set_var("VMMATE_X86_TC_DIR", &root);
        }
        smc::enable();
        vmmate_x86::jit::fault::install();
    });
}

/// The tests of a binary run one at a time (the cache and the worker are process-wide).
pub fn serial() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// A new process as far as the cache and the worker know (nothing staged, nothing loaded).
pub fn fresh(ahead: bool, eager: bool) {
    vmmate_x86::jit::tc_test_reset();
    vmmate_x86::jit::ahead::test_force(Some(ahead));
    vmmate_x86::jit::ahead::test_eager(Some(eager));
}

/// The value function `i` of the corpus returns on its own.
pub fn k(i: usize) -> u32 {
    0x100 + i as u32
}

/// `n` functions in call chains of `group`: function i calls i+1 unless it ends its group;
/// called with ecx = 1, a chain head returns the sum of the chain's K plus one per call.
pub fn corpus(n: usize, group: usize) -> Vec<Fun> {
    (0..n)
        .map(|i| {
            let rva = TEXT + SLOT * i as u32;
            let mut c = Vec::new();
            if (i + 1) % group == 0 {
                c.push(0xb8);
                c.extend(k(i).to_le_bytes());
                c.push(0xc3);
            } else {
                c.push(0x53); // push rbx
                c.push(0xbb); // mov ebx, K
                c.extend(k(i).to_le_bytes());
                let rel = (rva + SLOT) as i64 - (rva + 11) as i64;
                c.push(0xe8); // call next
                c.extend((rel as i32).to_le_bytes());
                c.extend([0x01, 0xd8]); // add eax, ebx
                c.extend([0x85, 0xc9]); // test ecx, ecx
                c.extend([0x74, 0x03]); // jz +3
                c.extend([0x83, 0xc0, 0x01]); // add eax, 1
                c.push(0x5b); // pop rbx
                c.push(0xc3); // ret
            }
            Fun {
                rva,
                code: c,
                unwind: Unwind::Primary,
            }
        })
        .collect()
}

/// A chain head's result with ecx = 1.
pub fn expect(head: usize, group: usize) -> u64 {
    let s: u32 = (head..head + group).map(k).sum();
    (s + group as u32 - 1) as u64
}

pub fn head_rva(head: usize) -> u32 {
    TEXT + SLOT * head as u32
}

fn put(p: *mut u8, at: u32, b: &[u8]) {
    // SAFETY: inside the image mapping (callers' offsets are below SIZE).
    unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), p.add(at as usize), b.len()) };
}

/// Map the image (stamp `stamp`; `funs` placed at their rvas, .pdata for those with unwind
/// data, `exports` as its export table, `entry` its entry point), read-only; its base.
pub fn image(stamp: u32, funs: &[Fun], exports: &[u32], entry: u32) -> u64 {
    image_with(stamp, funs, exports, entry, false, &[], None)
}

/// [`image`] as PE32 (`pe32`: no .pdata, 32-bit pointers) or PE32+, with `relocs`: (site rva,
/// target rva) pointer words written at their sites with HIGHLOW (PE32) or DIR64 entries in a
/// base relocation directory. `at`: mapped at that 64 KiB aligned address (the i386 tests'
/// low 4 GiB, where the window below 4 GiB can be mapped, on macOS in the signed runner)
/// instead of anywhere.
pub fn image_with(
    stamp: u32,
    funs: &[Fun],
    exports: &[u32],
    entry: u32,
    pe32: bool,
    relocs: &[(u32, u32)],
    at: Option<u64>,
) -> u64 {
    let base = match at {
        Some(a) => map_at(a, SIZE),
        None => {
            // SAFETY: a fresh anonymous mapping, trimmed to a 64 KiB aligned image below.
            let m = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    (SIZE + 0x10000) as usize,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                )
            } as u64;
            assert_ne!(m, libc::MAP_FAILED as u64);
            (m + 0xffff) & !0xffff
        }
    };
    let p = base as *mut u8;
    // SAFETY: inside the mapping.
    unsafe {
        std::ptr::write_bytes(p.add(TEXT as usize), 0xcc, (TEXT_END - TEXT) as usize);
        std::ptr::write_bytes(p.add(WTEXT as usize), 0xcc, 0x1000);
    }
    put(p, 0, b"MZ");
    put(p, 60, &0x80u32.to_le_bytes());
    let pe = 0x80u32;
    put(p, pe, b"PE\0\0");
    let (machine, optsz, magic, dirs) = if pe32 {
        (0x14cu16, 0xe0u32, 0x10bu16, 96u32)
    } else {
        (0x8664, 0xf0, 0x20b, 112)
    };
    put(p, pe + 4, &machine.to_le_bytes());
    put(p, pe + 6, &3u16.to_le_bytes());
    put(p, pe + 8, &stamp.to_le_bytes());
    put(p, pe + 20, &(optsz as u16).to_le_bytes());
    let opt = pe + 24;
    put(p, opt, &magic.to_le_bytes());
    put(p, opt + 16, &entry.to_le_bytes());
    if pe32 {
        put(p, opt + 28, &(base as u32).to_le_bytes());
    } else {
        put(p, opt + 24, &base.to_le_bytes());
    }
    put(p, opt + 56, &(SIZE as u32).to_le_bytes());
    put(p, opt + 60, &0x400u32.to_le_bytes());
    put(p, opt + dirs - 4, &16u32.to_le_bytes());
    // sections: .text (code, execute, read), .rdata (read), .wtext (code, execute, read, write)
    let sec = opt + optsz;
    for (k, (name, rva, size, ch)) in [
        (b".text\0\0\0", TEXT, TEXT_END - TEXT, 0x6000_0020u32),
        (b".rdata\0\0", RDATA, WTEXT - RDATA, 0x4000_0040),
        (b".wtext\0\0", WTEXT, 0x1000, 0xe000_0020),
    ]
    .iter()
    .enumerate()
    {
        let s = sec + 40 * k as u32;
        put(p, s, *name);
        put(p, s + 8, &size.to_le_bytes());
        put(p, s + 12, &rva.to_le_bytes());
        put(p, s + 36, &ch.to_le_bytes());
    }
    for f in funs {
        put(p, f.rva, &f.code);
    }
    // .pdata, sorted by start; one unwind info per entry (PE32 has none)
    let mut pd: Vec<&Fun> = funs
        .iter()
        .filter(|f| f.unwind != Unwind::None && !pe32)
        .collect();
    pd.sort_by_key(|f| f.rva);
    // (2,048 entries: .pdata and the unwind infos fill their areas)
    assert!(PDATA + 12 * pd.len() as u32 <= UNWIND && UNWIND + 8 * pd.len() as u32 <= EXPORTS);
    for (k, f) in pd.iter().enumerate() {
        let u = UNWIND + 8 * k as u32;
        let flags: u8 = if f.unwind == Unwind::Chained { 4 } else { 0 };
        put(p, u, &[1 | flags << 3]);
        let e = PDATA + 12 * k as u32;
        put(p, e, &f.rva.to_le_bytes());
        put(p, e + 4, &(f.rva + f.code.len() as u32).to_le_bytes());
        put(p, e + 8, &u.to_le_bytes());
    }
    if !pe32 {
        put(p, opt + 112 + 24, &PDATA.to_le_bytes());
        put(p, opt + 116 + 24, &(12 * pd.len() as u32).to_le_bytes());
    }
    if !relocs.is_empty() {
        let mut sites: Vec<(u32, u32)> = relocs.to_vec();
        sites.sort();
        let mut dir = Vec::new();
        for page in sites.chunk_by(|a, b| a.0 >> 12 == b.0 >> 12) {
            let mut es: Vec<u16> = page
                .iter()
                .map(|&(s, _)| ((if pe32 { 3u16 } else { 10 }) << 12) | (s & 0xfff) as u16)
                .collect();
            if es.len() % 2 == 1 {
                es.push(0);
            }
            dir.extend((page[0].0 & !0xfff).to_le_bytes());
            dir.extend((8 + 2 * es.len() as u32).to_le_bytes());
            for e in es {
                dir.extend(e.to_le_bytes());
            }
        }
        assert!(RELOC + dir.len() as u32 <= WTEXT);
        put(p, RELOC, &dir);
        put(p, opt + dirs + 40, &RELOC.to_le_bytes());
        put(p, opt + dirs + 44, &(dir.len() as u32).to_le_bytes());
        for &(s, t) in &sites {
            if pe32 {
                put(p, s, &(base as u32).wrapping_add(t).to_le_bytes());
            } else {
                put(p, s, &(base + t as u64).to_le_bytes());
            }
        }
    }
    if !exports.is_empty() {
        let at = EXPORTS + 0x100;
        put(p, EXPORTS + 20, &(exports.len() as u32).to_le_bytes());
        put(p, EXPORTS + 28, &at.to_le_bytes());
        for (k, r) in exports.iter().enumerate() {
            put(p, at + 4 * k as u32, &r.to_le_bytes());
        }
        put(p, opt + dirs, &EXPORTS.to_le_bytes());
        put(p, opt + dirs + 4, &0x100u32.to_le_bytes());
    }
    // the trigger: mov eax, 1; ret
    put(p, TRIGGER, &[0xb8, 1, 0, 0, 0, 0xc3]);
    protect(base, SIZE, libc::PROT_READ);
    base
}

/// `len` bytes mapped read/write at `a` exactly, never over another mapping.
pub fn map_at(a: u64, len: u64) -> u64 {
    vmmate_x86::testkit::map_fixed(a, len as usize).unwrap_or_else(|| panic!("{a:#x} is taken"))
}

pub fn protect(a: u64, len: u64, prot: i32) {
    assert_eq!(
        // SAFETY: our own mapping.
        unsafe { libc::mprotect(a as *mut libc::c_void, len as usize, prot) },
        0
    );
}

/// Write guest code (the page made writable for the moment, as a loader would).
pub fn write_code(at: u64, bytes: &[u8]) {
    let page = at & !0x3fff;
    protect(page, 0x4000, libc::PROT_READ | libc::PROT_WRITE);
    // SAFETY: our own image page, writable for the moment.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len()) };
    protect(page, 0x4000, libc::PROT_READ);
}

/// An emulator for the image at `base` (its exit registered).
pub fn emulator(base: u64) -> Emulator {
    let mut e = Emulator::with_config(Mode::Jit, Config::default());
    e.add_exit(base + EXIT as u64);
    e
}

/// Call the function at `rva` with ecx = `rcx`; its eax.
pub fn call(emu: &mut Emulator, base: u64, rva: u32, rcx: u64) -> u64 {
    let mut stack = vec![0u64; 1024];
    let sp = stack.len() - 8;
    stack[sp] = base + EXIT as u64;
    let mut cpu = CpuState::new();
    cpu.rip = base + rva as u64;
    cpu.gpr[1] = rcx;
    cpu.gpr[4] = &stack[sp] as *const u64 as u64;
    // SAFETY: code and stack are ours.
    let e = unsafe { emu.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(base + EXIT as u64));
    cpu.gpr[0] & 0xffff_ffff
}

/// Queue the image (its first miss) and wait for the worker.
pub fn stage(emu: &mut Emulator, base: u64) {
    assert_eq!(call(emu, base, TRIGGER, 0), 1);
    assert!(
        vmmate_x86::jit::ahead::test_idle(std::time::Duration::from_secs(300)),
        "the worker did not finish"
    );
}

pub fn compiled(emu: &Emulator) -> u64 {
    emu.jit_stats().expect("a JIT").compiled
}
