//! Guest-PC probes (docs/designs/x86-emulator.md "Debugging: guest-PC probes"):
//! `VMMATE_X86_PROBE` lists guest addresses; when execution reaches one, the emulator logs the
//! thread id, every guest integer register, a window of guest memory around one register's value
//! and the first return addresses found on the guest stack.
//!
//! Decided at translation time: a listed address gets an interpreter-helper call in front of its
//! instruction (a zero-length marker [`super::HInst`], [`is_marker`]); nothing else changes in
//! translated code, and with the variable unset nothing is emitted at all. While probes are set the
//! persistent translation cache is off (cached blocks carry no probe) and so are the levers that
//! fold several guest instructions into one translation ([`config`]). A probe fires only in
//! translated code: an instruction the emulator runs some other way (a single step under the trap
//! flag, the interpreter's own steps, an i386 entry a native implementation is bound to) passes
//! it silently.
//!
//! Syntax: entries separated by `;`, each `<pc>[:<reg>[:<before>[:<after>]]]` followed by
//! `:key=value` options:
//! - `reg`: a general register (`rax`..`r15`, or `eax`..`edi` for 32-bit values); the window is
//!   `before` bytes below and `after` bytes from its value (default 32 and 32, at most 4096 each);
//! - `ret=K`: return addresses to list (default 8, at most 64; a scan of up to 512 stack slots for
//!   values that follow a call instruction, not an unwind: a stale one can appear);
//! - `hits=N`: hits logged for this pc (default 64), then it stays silent;
//! - `if=<reg>==<value>`: log only when the register holds the value (e.g. a GetMem size).
//!
//! Example: `0x401000:rcx:32:32:ret=8;0x402000;0x403000:rcx:if=rcx==0x40`. Lines go to stderr, or
//! are appended to `VMMATE_X86_PROBE_LOG=<file>`. Guest memory is read without faulting (an
//! unmapped byte prints as `??`).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

use super::Config;
use crate::CpuState;

const REGS: [&str; 16] = [
    "rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12", "r13",
    "r14", "r15",
];
const REGS32: [&str; 8] = ["eax", "ecx", "edx", "ebx", "esp", "ebp", "esi", "edi"];
const MAX_WINDOW: u32 = 4096;
const MAX_RET: u32 = 64;
const SCAN_SLOTS: u64 = 512;

/// A register named in a probe: its number and whether the 32-bit name was used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reg {
    pub num: u8,
    pub low32: bool,
}

/// One entry of `VMMATE_X86_PROBE`.
#[derive(Debug)]
pub struct Probe {
    pub pc: u64,
    pub reg: Option<Reg>,
    pub before: u32,
    pub after: u32,
    pub ret: u32,
    pub hits: u32,
    pub cond: Option<(Reg, u64)>,
    logged: AtomicU32,
}

impl PartialEq for Probe {
    fn eq(&self, o: &Probe) -> bool {
        (
            self.pc,
            self.reg,
            self.before,
            self.after,
            self.ret,
            self.hits,
            self.cond,
        ) == (o.pc, o.reg, o.before, o.after, o.ret, o.hits, o.cond)
    }
}

fn num(s: &str) -> Option<u64> {
    let s = s.trim();
    match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(h) => u64::from_str_radix(h, 16).ok(),
        None => s.parse().ok(),
    }
}

fn reg(s: &str) -> Option<Reg> {
    let s = s.trim().to_ascii_lowercase();
    if let Some(n) = REGS.iter().position(|r| *r == s) {
        return Some(Reg {
            num: n as u8,
            low32: false,
        });
    }
    REGS32.iter().position(|r| *r == s).map(|n| Reg {
        num: n as u8,
        low32: true,
    })
}

/// Parses `VMMATE_X86_PROBE`; an entry it cannot read is an error naming it.
pub fn parse(v: &str) -> Result<Vec<Probe>, String> {
    let mut out = Vec::new();
    for e in v.split(';').map(str::trim).filter(|e| !e.is_empty()) {
        let bad = || format!("bad entry {e:?}");
        let mut fields = e.split(':');
        let pc = fields.next().and_then(num).ok_or_else(bad)?;
        let mut p = Probe {
            pc,
            reg: None,
            before: 0,
            after: 0,
            ret: 8,
            hits: 64,
            cond: None,
            logged: AtomicU32::new(0),
        };
        let mut pos = 0;
        for f in fields {
            if let Some((k, val)) = f.split_once('=') {
                match k.trim() {
                    "ret" => {
                        p.ret = num(val).filter(|&n| n <= MAX_RET as u64).ok_or_else(bad)? as u32
                    }
                    "hits" => {
                        p.hits = num(val).filter(|&n| n <= u32::MAX as u64).ok_or_else(bad)? as u32
                    }
                    "if" => {
                        let (r, x) = val.split_once("==").ok_or_else(bad)?;
                        p.cond = Some((reg(r).ok_or_else(bad)?, num(x).ok_or_else(bad)?));
                    }
                    _ => return Err(bad()),
                }
                continue;
            }
            match pos {
                0 => {
                    p.reg = Some(reg(f).ok_or_else(bad)?);
                    (p.before, p.after) = (32, 32);
                }
                1 => p.before = num(f).filter(|&n| n <= MAX_WINDOW as u64).ok_or_else(bad)? as u32,
                2 => p.after = num(f).filter(|&n| n <= MAX_WINDOW as u64).ok_or_else(bad)? as u32,
                _ => return Err(bad()),
            }
            pos += 1;
        }
        out.push(p);
    }
    Ok(out)
}

static PROBES: OnceLock<Vec<Probe>> = OnceLock::new();
/// Tests: hits are kept here instead of written out.
static CAPTURE: OnceLock<std::sync::Mutex<Vec<String>>> = OnceLock::new();

fn probes() -> &'static [Probe] {
    PROBES.get_or_init(|| {
        let Some(v) = std::env::var_os("VMMATE_X86_PROBE") else {
            return Vec::new();
        };
        match parse(&v.to_string_lossy()) {
            Ok(p) => {
                eprintln!(
                    "vmmate-x86: probes on {} guest pc(s) (VMMATE_X86_PROBE)",
                    p.len()
                );
                p
            }
            Err(e) => {
                eprintln!("vmmate-x86: VMMATE_X86_PROBE: {e}; no probes");
                Vec::new()
            }
        }
    })
}

/// Tests: these probes instead of the variable's (before the first translation), and their hits
/// kept for [`take_captured`]. False when probes were already decided.
#[doc(hidden)]
pub fn install(p: Vec<Probe>) -> bool {
    let _ = CAPTURE.set(Default::default());
    PROBES.set(p).is_ok()
}

/// Tests: the hits logged since the last call.
#[doc(hidden)]
pub fn take_captured() -> Vec<String> {
    CAPTURE
        .get()
        .map(|c| std::mem::take(&mut *c.lock().unwrap()))
        .unwrap_or_default()
}

/// Are any probes set?
pub fn any() -> bool {
    !probes().is_empty()
}

/// Translation: is `pc` a probe address?
pub(crate) fn at(pc: u64) -> bool {
    let p = probes();
    !p.is_empty() && p.iter().any(|p| p.pc == pc)
}

/// The Jit's config while probes are set: no lever that folds guest instructions into another's
/// translation or carries state across them (threaded jumps, deferred NaN checks, x87 runs, tier 2,
/// the 10.47 continuations), so every listed instruction starts its own translation.
pub(crate) fn config(cfg: Config) -> Config {
    if !any() {
        return cfg;
    }
    Config {
        thread_jumps: false,
        nan_defer: false,
        x87_carry: false,
        x87_vcache: false,
        x87_screen_run: false,
        x87_f64: false,
        x87_pc64: false,
        x87_kept: false,
        x87_range: false,
        x87_static: false,
        x87_static_arith: false,
        x87_short: false,
        x87_g1: false,
        x87_neon: false,
        x87_neon_jcc: false,
        x87_neon_zone: false,
        x87_neon_fcomi: false,
        x87_fpcr_free: false,
        x87_window: false,
        x87_count_joins: false,
        x87_zone_links: false,
        ycache_loop: false,
        nzcv_into_jcc: false,
        call_cont: false,
        call_inline: false,
        tier2: 0,
        avxq: cfg.avxq & !super::AVXQ_DEFER,
        ..cfg
    }
}

/// The helper's argument for a probe: a zero-length no-op (decoded instructions are never
/// zero-length).
pub(crate) fn marker() -> crate::decode::Inst {
    use crate::decode::{Inst, Op, Operand, Rep, Seg};
    Inst {
        op: Op::Nop,
        len: 0,
        size: 0,
        ops: [Operand::None; 3],
        cc: 0,
        rep: Rep::None,
        lock: false,
        target: 0,
        vex: 0,
        vreg: 0,
        riprel: false,
        addr_ovr: false,
        seg: Seg::None,
    }
}

/// Is `i` the [`marker`]?
pub(crate) fn is_marker(i: &crate::decode::Inst) -> bool {
    i.len == 0 && i.op == crate::decode::Op::Nop
}

/// Copies guest memory at `addr` into `buf` without faulting; false where it is not readable.
fn read(addr: u64, buf: &mut [u8]) -> bool {
    if buf.is_empty() {
        return true;
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            static mach_task_self_: u32;
            fn mach_vm_read_overwrite(t: u32, a: u64, n: u64, d: u64, out: *mut u64) -> i32;
        }
        let mut got = 0u64;
        // SAFETY: the kernel copies into our buffer or fails; nothing is dereferenced here.
        let kr = unsafe {
            mach_vm_read_overwrite(
                mach_task_self_,
                addr,
                buf.len() as u64,
                buf.as_mut_ptr() as u64,
                &mut got,
            )
        };
        kr == 0 && got == buf.len() as u64
    }
    #[cfg(not(target_os = "macos"))]
    {
        let Some(end) = addr.checked_add(buf.len() as u64 - 1) else {
            return false;
        };
        if !(addr >> 12..=end >> 12).all(|pg| super::host::maps::readable(pg << 12)) {
            return false;
        }
        // SAFETY: every page of the range was readable just now (a concurrent unmap is the
        // diagnostic's own risk off macOS, where this is only used by tests).
        unsafe { std::ptr::copy_nonoverlapping(addr as *const u8, buf.as_mut_ptr(), buf.len()) };
        true
    }
}

/// Reads byte by byte where a whole read fails (a window across an unmapped page).
fn read_bytes(addr: u64, n: usize) -> Vec<Option<u8>> {
    let mut b = vec![0u8; n];
    if read(addr, &mut b) {
        return b.into_iter().map(Some).collect();
    }
    (0..n as u64)
        .map(|k| {
            let mut x = [0u8];
            read(addr.wrapping_add(k), &mut x).then_some(x[0])
        })
        .collect()
}

/// Does a call instruction end right before `ret` (E8 rel32, or FF /2 in any of its forms: a
/// register, `[reg]`, a SIB, disp8, disp32 or RIP-relative operand)?
fn after_call(ret: u64) -> bool {
    let mut b = [0u8; 7];
    if ret < 7 || !read(ret - 7, &mut b) {
        return false;
    }
    if b[2] == 0xe8 {
        return true;
    }
    // FF /2 of `len` bytes ending at `ret`: the length its ModRM (and SIB) give must match
    (2..=7).any(|len| {
        let o = 7 - len;
        let m = b[o + 1];
        if b[o] != 0xff || m & 0x38 != 0x10 {
            return false;
        }
        let (md, rm) = (m >> 6, m & 7);
        let sib = md != 3 && rm == 4;
        let sib_disp32 = sib && b.get(o + 2).is_some_and(|s| s & 7 == 5);
        let disp = match md {
            1 => 1,
            2 => 4,
            0 if rm == 5 || sib_disp32 => 4,
            _ => 0,
        };
        2 + usize::from(sib) + disp == len
    })
}

fn value(c: &CpuState, r: Reg) -> u64 {
    let v = c.gpr[r.num as usize];
    if r.low32 || c.bits32 != 0 {
        v & 0xffff_ffff
    } else {
        v
    }
}

/// Formats one hit of `p` (state `c` at the probe pc), or None when its condition fails or its
/// hits are used up.
pub(crate) fn report(c: &CpuState, p: &Probe) -> Option<String> {
    use std::fmt::Write as _;
    if let Some((r, v)) = p.cond
        && value(c, r) != v
    {
        return None;
    }
    let n = p.logged.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    if n > p.hits {
        p.logged.store(p.hits, Ordering::Relaxed);
        return None;
    }
    let w = if c.bits32 != 0 { 4u64 } else { 8 };
    let tid = {
        // x64: TEB.ClientId.UniqueThread at gs:0x48; i386: TEB32's at fs:0x24
        let (teb, off) = if c.bits32 != 0 {
            (c.fs_base, 0x24)
        } else {
            (c.gs_base, 0x48)
        };
        let mut b = [0u8; 8];
        if teb != 0 && read(teb.wrapping_add(off), &mut b[..w as usize]) {
            format!("{:#x}", u64::from_le_bytes(b))
        } else {
            "?".into()
        }
    };
    let pre = format!("vmmate-x86: probe {:#x}", p.pc);
    let mut s = format!("{pre} hit {n}/{} tid {tid}:", p.hits);
    let names: &[&str] = if c.bits32 != 0 { &REGS32 } else { &REGS };
    for (k, name) in names.iter().enumerate() {
        let _ = write!(
            s,
            " {name}={:#x}",
            value(
                c,
                Reg {
                    num: k as u8,
                    low32: false
                }
            )
        );
    }
    let _ = writeln!(s, " rflags={:#x}", c.rflags());
    if let Some(r) = p.reg {
        let base = value(c, r);
        let start = base.wrapping_sub(p.before as u64);
        let names: &[&str] = if r.low32 { &REGS32 } else { &REGS };
        let _ = writeln!(
            s,
            "{pre} [{}-{:#x}, +{:#x}) = [{start:#x}, {:#x}):",
            names[r.num as usize],
            p.before,
            p.after,
            base.wrapping_add(p.after as u64)
        );
        let bytes = read_bytes(start, (p.before + p.after) as usize);
        for (k, line) in bytes.chunks(16).enumerate() {
            let at = start.wrapping_add(16 * k as u64);
            let _ = write!(s, "{pre}   {at:#x}{}", if at == base { " >" } else { "  " });
            for b in line {
                match b {
                    Some(b) => {
                        let _ = write!(s, " {b:02x}");
                    }
                    None => s.push_str(" ??"),
                }
            }
            s.push('\n');
        }
    }
    if p.ret > 0 {
        let _ = write!(s, "{pre} ret:");
        let sp = value(
            c,
            Reg {
                num: 4,
                low32: false,
            },
        );
        let mut found = 0;
        for k in 0..SCAN_SLOTS {
            let mut b = [0u8; 8];
            if found == p.ret || !read(sp.wrapping_add(k * w), &mut b[..w as usize]) {
                break;
            }
            let v = u64::from_le_bytes(b);
            if v >= 0x10000 && after_call(v) {
                let _ = write!(s, " {v:#x}@sp+{:#x}", k * w);
                found += 1;
            }
        }
        s.push('\n');
    }
    Some(s)
}

/// The helper for a marker at `pc`: log the hit of each probe there.
pub(crate) fn hit(c: &CpuState, pc: u64) {
    for p in probes().iter().filter(|p| p.pc == pc) {
        let Some(s) = report(c, p) else { continue };
        if let Some(cap) = CAPTURE.get() {
            cap.lock().unwrap().push(s);
            continue;
        }
        emit(&s);
    }
}

/// One report, in one `write` where it fits, taking no lock (a guest thread can be suspended
/// in the middle: NtSuspendThread). The log file is opened owner-only and not through a symlink.
fn emit(s: &str) {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    static LOG: OnceLock<Option<std::fs::File>> = OnceLock::new();
    let log = LOG.get_or_init(|| {
        let path = std::env::var_os("VMMATE_X86_PROBE_LOG")?;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .ok()
    });
    let _ = match log {
        Some(f) => {
            let mut f = f;
            f.write_all(s.as_bytes())
        }
        None => {
            // SAFETY: fd 2 stays open for the life of the process; a borrowed File never closes
            let mut e = std::mem::ManuallyDrop::new(unsafe {
                <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(2)
            });
            e.write_all(s.as_bytes())
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_operators_entries() {
        let p =
            parse("0x407F20:rcx:32:32:ret=8; 0x409551 ;0x407b50:rcx:if=rcx==0x40:hits=5").unwrap();
        assert_eq!(p.len(), 3);
        assert_eq!(
            (p[0].pc, p[0].reg, p[0].before, p[0].after, p[0].ret),
            (
                0x407f20,
                Some(Reg {
                    num: 1,
                    low32: false
                }),
                32,
                32,
                8
            )
        );
        assert_eq!(
            (
                p[1].pc,
                p[1].reg,
                p[1].before,
                p[1].after,
                p[1].ret,
                p[1].hits
            ),
            (0x409551, None, 0, 0, 8, 64)
        );
        assert_eq!(
            (p[2].reg, p[2].before, p[2].hits),
            (
                Some(Reg {
                    num: 1,
                    low32: false
                }),
                32,
                5
            )
        );
        assert_eq!(
            p[2].cond,
            Some((
                Reg {
                    num: 1,
                    low32: false
                },
                0x40
            ))
        );
        let q = parse("4096:esi:0:16:ret=0").unwrap();
        assert_eq!(
            (q[0].pc, q[0].reg, q[0].before, q[0].after, q[0].ret),
            (
                4096,
                Some(Reg {
                    num: 6,
                    low32: true
                }),
                0,
                16,
                0
            )
        );
        assert_eq!(parse("").unwrap().len(), 0);
    }

    #[test]
    fn rejects_what_it_cannot_read() {
        for bad in [
            "zz",
            "0x10:rqx",
            "0x10:rcx:5000",
            "0x10:rcx:1:2:3",
            "0x10:ret=65",
            "0x10:if=rcx=1",
            "0x10:foo=1",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn report_reads_the_window_and_stops_at_its_limit() {
        let mut data = [0u8; 64];
        for (k, b) in data.iter_mut().enumerate() {
            *b = k as u8;
        }
        let mut c = CpuState::new();
        c.gpr[1] = data.as_ptr() as u64 + 32;
        c.gpr[4] = data.as_ptr() as u64;
        let p = &parse("0x1000:rcx:4:4:ret=0:hits=2").unwrap()[0];
        let s = report(&c, p).unwrap();
        assert!(s.contains("probe 0x1000 hit 1/2"), "{s}");
        assert!(s.contains(" 1c 1d 1e 1f 20 21 22 23"), "{s}");
        assert!(report(&c, p).is_some());
        assert!(report(&c, p).is_none());
        let q = &parse("0x1000:if=rcx==5").unwrap()[0];
        assert!(report(&c, q).is_none());
        c.gpr[1] = 5;
        assert!(report(&c, q).is_some());
    }

    #[test]
    fn unmapped_memory_prints_without_faulting() {
        let mut c = CpuState::new();
        c.gpr[1] = 0x10; // page zero: never mapped
        c.gpr[4] = 0x20;
        let s = report(&c, &parse("0x1000:rcx:16:16:ret=8").unwrap()[0]).unwrap();
        assert!(s.contains(" ?? ??"), "{s}");
        assert!(s.contains("ret:\n"), "{s}");
    }

    #[test]
    fn after_call_knows_every_call_form() {
        let cases: [(&[u8], bool); 14] = [
            (&[0xe8, 1, 2, 3, 4], true),             // call rel32
            (&[0xff, 0xd0], true),                   // call *%rax
            (&[0x41, 0xff, 0xd0], true),             // call *%r8
            (&[0xff, 0x16], true),                   // call *(%rsi)
            (&[0xff, 0x14, 0x24], true),             // call *(%rsp)
            (&[0xff, 0x50, 0x08], true),             // call *8(%rax)
            (&[0xff, 0x54, 0x24, 0x08], true),       // call *8(%rsp)
            (&[0xff, 0x90, 0, 1, 0, 0], true),       // call *0x100(%rax)
            (&[0xff, 0x94, 0x24, 0, 1, 0, 0], true), // call *0x100(%rsp)
            (&[0xff, 0x15, 0, 1, 0, 0], true),       // call *0x100(%rip)
            (&[0xff, 0x14, 0x25, 0, 1, 0, 0], true), // call *0x100
            (&[0xff, 0xe0], false),                  // jmp *%rax
            (&[0xff, 0x10, 0x00], false),            // a call one byte earlier
            (&[0x90, 0x90, 0x90], false),
        ];
        for (code, want) in cases {
            let mut b = [0x90u8; 16];
            b[16 - code.len()..].copy_from_slice(code);
            let ret = b.as_ptr() as u64 + 16;
            assert_eq!(after_call(ret), want, "{code:02x?}");
        }
    }

    #[test]
    fn unset_probes_change_no_config() {
        if std::env::var_os("VMMATE_X86_PROBE").is_some() {
            return;
        }
        assert!(!any());
        let on = Config {
            thread_jumps: true,
            nzcv_into_jcc: true,
            call_cont: true,
            tier2: 64,
            ..Config::default()
        };
        for c in [Config::default(), on] {
            assert_eq!(format!("{:?}", config(c)), format!("{c:?}"));
        }
    }
}
