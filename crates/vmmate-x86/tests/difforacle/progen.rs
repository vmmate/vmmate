//! The program generator of the differential oracle (docs/designs/x86-difforacle.md): from a
//! seed, a random but valid x86-64 or i386 program with a real control-flow graph, as AT&T
//! source that clang assembles. Every choice comes from the seed, so a seed names its program
//! (with the run-time addresses of the [`Layout`], which are the same for every tier in a run).
//!
//! Shape: `main` and up to [`MAX_HELPERS`] helpers (a call graph without cycles: helper i calls
//! only helpers after it), each a tree of structured constructs: straight-line items, if/else
//! (forward Jcc and JMP), counted loops (a backward Jcc, with a break out of the middle), jump
//! tables (an indirect JMP through table-relative entries), direct and indirect calls (through a
//! register and through memory), arguments on the stack, `ret $n`, tail calls, stack frames. A
//! dynamic budget bounds the instructions a run executes; nothing can loop forever.
//!
//! Registers: RBX holds the data area's address and RSP the stack (in the data area); RBP is
//! written only by frames, R15 only by loop counters (saved round each loop; i386 counts in a
//! stack slot). Every memory operand addresses the data area, the stack, the constant pool, the
//! guard area or the guest JIT buffer through those, through a register loaded just before, or
//! an absolute address (i386), so no random value is ever dereferenced.
//!
//! Flags: the generator tracks which arithmetic flags are architecturally undefined at each point
//! (U), joins it over every path (if/else, loop back edges, breaks, jump-table cases, calls,
//! skipped faulting instructions), never lets an instruction read an undefined flag (it writes
//! them first) and records U at every fault site and at the end, where the harness masks them.
//!
//! Faults: unmapped loads, stores and read-modify-writes, stores, loads and REP STOS that cross
//! into the guard page, divide by zero, divide overflow, INT3, UD2 and misaligned MOVAPS, each
//! between two labels (`Ls<n>`, `Lr<n>`, their offsets in a table at the end of the code): the
//! harness compares the state at every fault and resumes after the instruction, as an SEH
//! handler that skips it (and sets the arithmetic flags) would.

use std::fmt::Write as _;
use vmmate_x86::testkit::{self, Rng};

pub const CF: u64 = 1;
pub const PF: u64 = 4;
pub const AF: u64 = 0x10;
pub const ZF: u64 = 0x40;
pub const SF: u64 = 0x80;
pub const OF: u64 = 0x800;
pub const ALL: u64 = CF | PF | AF | ZF | SF | OF;

/// Bytes of the data area (RBX); the stack starts at [`STACK_TOP`] and grows down.
pub const DATA_LEN: usize = 0x4000;
pub const STACK_TOP: u64 = 0x3f00;
/// Data area offsets: float operands, string buffers, function pointers the code stores and
/// calls through (integer operands are below FLT_AREA).
pub const FLT_AREA: u64 = 0x800;
/// MXCSR saved round an x87 item (above every float operand; zeroed after).
const MXCSR_SLOT: u64 = FLT_AREA + 0x7f8;
const STR_AREA: u64 = 0x1000;
const PTR_AREA: u64 = 0x1800;
/// Bytes before the guard page the harness compares (what a crossing store wrote).
pub const GUARD_TAIL: u64 = 0x100;
/// Bytes of the guest JIT buffer the harness compares.
pub const JITBUF_LEN: u64 = 0x1000;
/// Helpers per program at most.
pub const MAX_HELPERS: usize = 5;

/// Where the program runs: the code and data windows, the guard page (`guard` is its first
/// byte; it is never accessible, and the 64 KiB before it are read-write) and the guest JIT
/// buffer (64 KiB read-write).
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub code: u64,
    pub data: u64,
    pub guard: u64,
    pub jitbuf: u64,
}

/// What the generator may emit.
#[derive(Clone, Copy, Debug)]
pub struct Opts {
    pub bits32: bool,
    /// Items per straight-line run, at most.
    pub items: u32,
    /// Fault sites: one item in `fault_rate` (0: none).
    pub fault_rate: u32,
    pub sse: bool,
    pub avx: bool,
    pub x87: bool,
    /// Guest self-modifying code (stores into the program's own code) and guest JIT (code copied
    /// into the JIT buffer and called, then overwritten by other code and called again).
    pub smc: bool,
    /// TZCNT/LZCNT and SHLD/SHRD items (XPERF-FLAGINL, Config::flag_inline): off in the
    /// fixed seed ranges, so their programs stay what they were.
    pub flag_forms: bool,
    /// Straight-line leaf helpers ending in RET, which CALLINL inlines (Config::call_inline):
    /// off in the fixed seed ranges, so their programs stay what they were.
    pub leaves: bool,
    /// Dynamic instructions the program may cost, about (loops times bodies, calls).
    pub budget: u32,
    /// DEFAULT-ON AUDIT: seed families ([`Opts::family`]); each is off in the fixed
    /// seed ranges, so their programs stay what they were. The family's name (replay lines).
    pub family: &'static str,
    /// A flag producer right before each fault site, read only by the fault, with a block edge
    /// between them in two of three cases (NZCV-CARRIER, FLAGS2 and RMWPEND records at a fault).
    pub edge_faults: bool,
    /// Read-modify-writes that cross into the guard page and 8/16-bit ones at its first byte,
    /// and REP MOVS that run into it (x86 writes none of the faulting element, no flag changes).
    pub split_rmw: bool,
    /// Memory operands that cross a 16- or 64-byte line (LSE2's atomicity granule, the cache
    /// line) in one of two cases.
    pub granule: bool,
    /// 8/16-bit register forms, high bytes, SETcc, CMOVcc, LAHF/SAHF and PUSHF/POPF round trips
    /// (OPT-XLATE-RMW NARROW and FLAGSNZCV).
    pub narrow: bool,
    /// Long REP MOVS/STOS (to 0x300 bytes, counts round the chunk sizes, overlapping by less than
    /// a chunk either way, DF = 1) in one of two string items (REPBULK, REPCHUNK).
    pub rep_heavy: bool,
    /// MMX runs ended by EMMS (MMXV, MMXWB, MMXWARM, MMXR, MMXLAZY).
    pub mmx: bool,
}

impl Opts {
    pub fn new(bits32: bool) -> Opts {
        Opts {
            bits32,
            items: 8,
            fault_rate: 16,
            sse: true,
            avx: true,
            x87: true,
            smc: false,
            flag_forms: false,
            leaves: false,
            budget: 1500,
            family: "",
            edge_faults: false,
            split_rmw: false,
            granule: false,
            narrow: false,
            rep_heavy: false,
            mmx: false,
        }
    }

    /// DEFAULT-ON AUDIT: the seed families (VMMATE_X86_DIFFORACLE_FAMILY), each
    /// steering the generator into the shapes a default-on switch changes: `edge` (faults right
    /// after a producer and after a carried edge), `rmw` (crossing and narrow read-modify-writes,
    /// narrow register forms, SHLD/SHRD), `granule` (line-crossing operands), `rep` (long and
    /// overlapping strings, strings into the guard page), `mmx` and `mix` (all of them).
    /// (Fault rates keep a program's faults under the oracle's MAX_EVENTS, so most reach the end.)
    pub const FAMILIES: [&'static str; 6] = ["edge", "rmw", "granule", "rep", "mmx", "mix"];

    pub fn family(bits32: bool, name: &str) -> Option<Opts> {
        let mut o = Opts::new(bits32);
        o.family = *Opts::FAMILIES.iter().find(|f| **f == name)?;
        match name {
            "edge" => {
                o.edge_faults = true;
                o.fault_rate = 10;
            }
            "rmw" => {
                o.split_rmw = true;
                o.narrow = true;
                o.flag_forms = true;
                o.fault_rate = 12;
            }
            "granule" => {
                o.granule = true;
                o.split_rmw = true;
                o.fault_rate = 12;
            }
            "rep" => {
                o.rep_heavy = true;
                o.fault_rate = 12;
            }
            "mmx" => o.mmx = true,
            _ => {
                o.edge_faults = true;
                o.split_rmw = true;
                o.granule = true;
                o.narrow = true;
                o.rep_heavy = true;
                o.mmx = true;
                o.flag_forms = true;
                o.leaves = true;
                o.fault_rate = 12;
            }
        }
        Some(o)
    }
}

/// A fault site: the faulting instruction at `at` (code offset), resumed at `resume`; `undef`:
/// the flags undefined there.
#[derive(Clone, Debug)]
pub struct Site {
    pub at: usize,
    pub resume: usize,
    pub undef: u64,
    pub what: &'static str,
}

/// A place the host may rewrite between runs (SMC mutations): the imm32 of `mov $imm, %r32` at
/// the offset, or the condition byte of a forward Jcc (flipping its low bit inverts it).
#[derive(Clone, Copy, Debug)]
pub enum Patch {
    Imm32(usize),
    Cond(usize),
}

pub struct Program {
    pub seed: u64,
    pub bits32: bool,
    /// Its seed family (Opts::family; empty: none).
    pub family: &'static str,
    pub src: String,
    pub code: Vec<u8>,
    pub sites: Vec<Site>,
    /// Flags undefined at the end.
    pub end_undef: u64,
    pub patches: Vec<Patch>,
    /// The start state.
    pub data: Vec<u8>,
    pub gpr: [u64; 16],
    pub rflags: u64,
    pub xmm: [[u64; 2]; 16],
    pub ymmh: [[u64; 2]; 16],
    /// Its x87 items save MXCSR before and restore it after (finding F1 cannot show).
    pub x87_fenced: bool,
}

impl Program {
    /// The site whose instruction is at code offset `off` (or ends there: a trap's RIP).
    pub fn site_at(&self, off: usize) -> Option<&Site> {
        self.sites.iter().find(|s| s.at == off)
    }
}

/// One generated helper.
#[derive(Clone)]
struct Func {
    name: String,
    /// The caller writes every flag before the call (the helper reads flags it did not set).
    flags_in: bool,
    /// Arguments pushed by the caller; popped by `ret $n` when `callee_pops`.
    args: u32,
    callee_pops: bool,
    /// Flags undefined when it returns.
    exit_u: u64,
    /// Dynamic cost.
    cost: u32,
    /// `mov $imm, %r32` labels in its body that a guest store may patch (SMC).
    smc_targets: Vec<String>,
}

struct G {
    rng: Rng,
    o: Opts,
    lay: Layout,
    label: u32,
    out: String,
    /// Flags undefined now.
    u: u64,
    /// Fault sites: (id, what, U).
    sites: Vec<(u32, &'static str, u64)>,
    patch_imm: Vec<u32>,
    patch_cond: Vec<u32>,
    funcs: Vec<Func>,
    /// Index of the helper being generated (calls go to later ones only); usize::MAX: main.
    cur: usize,
    /// Locals of the function being generated, when it has a frame.
    frame: Option<u32>,
    loop_depth: u32,
    smc_targets: Vec<String>,
    /// Guest-JIT templates (labels).
    templates: Vec<String>,
    /// x87 items in an MXCSR fence (from the seed, not the stream: 7 in 8 programs with SSE).
    x87_fenced: bool,
}

const R64: [&str; 12] = [
    "ax", "cx", "dx", "si", "di", "8", "9", "10", "11", "12", "13", "14",
];
/// Scratch registers: x64 every one of R64 (never RBX, RSP, RBP, R15), i386 the first five.
const SCR32: usize = 5;

fn rn(name: &str, size: u8) -> String {
    let numbered = name.chars().all(|c| c.is_ascii_digit());
    match (numbered, size) {
        (true, 8) => format!("%r{name}"),
        (true, 4) => format!("%r{name}d"),
        (true, 2) => format!("%r{name}w"),
        (true, _) => format!("%r{name}b"),
        (false, 8) => format!("%r{name}"),
        (false, 4) => format!("%e{name}"),
        (false, 2) => format!("%{name}"),
        (false, _) => match name {
            "si" => "%sil".into(),
            "di" => "%dil".into(),
            _ => format!("%{}l", &name[..1]),
        },
    }
}

fn sfx(size: u8) -> &'static str {
    match size {
        1 => "b",
        2 => "w",
        4 => "l",
        _ => "q",
    }
}

const CONDS: [(&str, u64); 16] = [
    ("o", OF),
    ("no", OF),
    ("b", CF),
    ("ae", CF),
    ("e", ZF),
    ("ne", ZF),
    ("be", CF | ZF),
    ("a", CF | ZF),
    ("s", SF),
    ("ns", SF),
    ("p", PF),
    ("np", PF),
    ("l", SF | OF),
    ("ge", SF | OF),
    ("le", ZF | SF | OF),
    ("g", ZF | SF | OF),
];

impl G {
    fn b32(&self) -> bool {
        self.o.bits32
    }
    fn w(&self) -> u8 {
        if self.b32() { 4 } else { 8 }
    }
    fn chance(&mut self, n: u64) -> bool {
        self.rng.below(n) == 0
    }
    fn new_label(&mut self) -> u32 {
        self.label += 1;
        self.label
    }
    fn emit(&mut self, s: &str) {
        self.out.push_str(s);
        self.out.push('\n');
    }
    /// Emit `s`, which writes the flags `d` and leaves `x` of them undefined.
    fn fx(&mut self, s: &str, d: u64, x: u64) {
        self.emit(s);
        self.u = (self.u & !d) | x;
    }
    /// A scratch register (an index into R64).
    fn scratch(&mut self) -> usize {
        let n = if self.b32() { SCR32 } else { R64.len() };
        self.rng.below(n as u64) as usize
    }
    fn r(&self, i: usize, size: u8) -> String {
        // (i386 has no SIL/DIL: byte operands use AL, CL, DL)
        let i = if self.b32() && size == 1 && i >= 3 {
            i % 3
        } else {
            i
        };
        rn(R64[i], size)
    }
    fn size(&mut self) -> u8 {
        if self.b32() {
            *self.rng.pick(&[1, 2, 4, 4])
        } else {
            *self.rng.pick(&[1, 2, 4, 8, 8])
        }
    }
    fn bx(&self) -> &'static str {
        if self.b32() { "%ebx" } else { "%rbx" }
    }
    fn sp(&self) -> &'static str {
        if self.b32() { "%esp" } else { "%rsp" }
    }
    fn bp(&self) -> &'static str {
        if self.b32() { "%ebp" } else { "%rbp" }
    }
    /// Load the address `a` into register `i` (MOVABS on x64: the areas are above 4 GiB).
    fn load_addr(&mut self, i: usize, a: u64) {
        if self.b32() {
            let r = self.r(i, 4);
            self.emit(&format!("mov ${a:#x},{r}"));
        } else {
            let r = self.r(i, 8);
            self.emit(&format!("movabs ${a:#x},{r}"));
        }
    }
    /// A PC thunk (i386): `call L; L: pop %r`; returns the label.
    fn thunk(&mut self, i: usize) -> u32 {
        let l = self.new_label();
        let r = self.r(i, 4);
        self.emit(&format!("call L{l}"));
        self.emit(&format!("L{l}:"));
        self.emit(&format!("pop {r}"));
        l
    }
    /// Make the flags in `read` defined (a CMP or TEST of random registers).
    fn need(&mut self, read: u64) {
        if self.u & read == 0 {
            return;
        }
        let (a, b) = (self.scratch(), self.scratch());
        let sz = self.size();
        let (ra, rb) = (self.r(a, sz), self.r(b, sz));
        match self.rng.below(3) {
            0 if read & AF == 0 => self.fx(&format!("test{} {ra},{rb}", sfx(sz)), ALL, AF),
            1 => {
                let v = self.rng.below(256) as i64 - 128;
                self.fx(&format!("cmp{} ${v},{ra}", sfx(sz)), ALL, 0)
            }
            _ => self.fx(&format!("cmp{} {ra},{rb}", sfx(sz)), ALL, 0),
        }
    }

    /// A memory operand in the data area's integer part (every addressing mode), aligned to
    /// `align`; may emit an instruction that loads an index or base register first (which
    /// changes no flag).
    fn mem(&mut self, align: u64) -> String {
        let al = align.max(1);
        let bx = self.bx();
        if self.o.granule && al == 1 && self.chance(2) {
            // DEFAULT-ON AUDIT: an operand that crosses a 16- or 64-byte line by 1 to 7 bytes
            let line = *self.rng.pick(&[16u64, 64]);
            let k = 1 + self.rng.below(0x6c0 / line - 1);
            let off = k * line - 1 - self.rng.below(7);
            return format!("{off:#x}({bx})");
        }
        let off = self.rng.below(0x6c0) & !(al - 1);
        match self.rng.below(if self.frame.is_some() { 8 } else { 7 }) {
            0 => format!("({bx})"),
            1 => format!("{:#x}({bx})", off & 0x78),
            2 => format!("{off:#x}({bx})"),
            3 => {
                // base + index * scale + displacement, the index loaded just before
                let i = self.scratch();
                let scale = *self.rng.pick(&[1u64, 2, 4, 8]);
                let k = self.rng.below(32) * al;
                let ri = self.r(i, 4);
                self.emit(&format!("mov ${k},{ri}"));
                let ri = self.r(i, self.w());
                format!("{:#x}({bx},{ri},{scale})", off & !0x3f)
            }
            4 => {
                // a base register of our own, with or without a displacement
                let i = self.scratch();
                let ri = self.r(i, self.w());
                self.emit(&format!("lea {off:#x}({bx}),{ri}"));
                if self.chance(2) {
                    format!("({ri})")
                } else {
                    format!("{}({ri})", self.rng.below(8) * al.max(8))
                }
            }
            5 if self.b32() => {
                // index * scale + disp32 without a base: an absolute address
                let i = self.scratch();
                let ri = self.r(i, 4);
                let k = self.rng.below(16) * al;
                self.emit(&format!("mov ${k},{ri}"));
                let a = self.lay.data + off;
                format!("{a:#x}(,{ri},{})", *self.rng.pick(&[1u64, 2, 4, 8]))
            }
            // (x64: the data area is above 4 GiB; RBX as the index, no base)
            5 => format!("{off:#x}(,%rbx,1)"),
            6 => format!("{:#x}({bx})", off | 0x40),
            _ => {
                let locals = self.frame.unwrap_or(64);
                let k = (self.rng.below((locals / 8) as u64) + 1) * 8;
                format!("-{k:#x}({})", self.bp())
            }
        }
    }

    // ----- straight-line items -----

    fn item(&mut self) {
        if self.o.fault_rate != 0 && self.chance(self.o.fault_rate as u64) {
            return self.fault();
        }
        let mut kinds: Vec<u32> = vec![0, 0, 0, 1, 1, 2, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13];
        if self.o.sse {
            kinds.extend([14, 14, 15]);
        }
        if self.o.avx {
            kinds.push(16);
        }
        if self.o.x87 {
            kinds.extend([17, 17]);
        }
        if self.o.smc {
            kinds.extend([18, 18]);
        }
        if self.o.flag_forms {
            kinds.extend([19, 19, 19]);
        }
        if self.o.narrow {
            kinds.extend([20, 20, 20]);
        }
        if self.o.mmx {
            kinds.extend([21, 21]);
        }
        match *self.rng.pick(&kinds) {
            0 => self.alu(),
            1 => self.unary_shift(),
            2 => self.mov_forms(),
            3 => self.muldiv(),
            4 => self.consumer(),
            5 => self.bitops(),
            6 => self.stack_ops(),
            7 => self.strings(),
            8 => self.partial(),
            9 => self.atomics(),
            10 => self.adc_chain(),
            11 => self.flag_ops(),
            12 => self.pool_load(),
            13 => self.patchable_mov(),
            14 => self.sse(),
            15 => self.sse_flags(),
            16 => self.avx(),
            17 => self.x87(),
            19 => self.flag_forms(),
            20 => self.narrow(),
            21 => self.mmx(),
            _ => self.guest_smc(),
        }
    }

    fn alu(&mut self) {
        let ops: [(&str, u64, u64); 9] = [
            ("add", 0, 0),
            ("sub", 0, 0),
            ("and", 0, AF),
            ("or", 0, AF),
            ("xor", 0, AF),
            ("cmp", 0, 0),
            ("test", 0, AF),
            ("adc", CF, 0),
            ("sbb", CF, 0),
        ];
        let (op, read, x) = *self.rng.pick(&ops);
        let sz = self.size();
        let s = sfx(sz);
        let a = self.scratch();
        let ra = self.r(a, sz);
        let line = match self.rng.below(4) {
            0 => {
                let b = self.scratch();
                let rb = self.r(b, sz);
                format!("{op}{s} {rb},{ra}")
            }
            1 => {
                let v = match sz {
                    1 => self.rng.below(256) as i64 - 128,
                    2 => self.rng.below(65536) as i64 - 32768,
                    _ => self.rng.u64() as i32 as i64,
                };
                format!("{op}{s} ${v},{ra}")
            }
            2 if op != "test" => {
                let m = self.mem(1);
                format!("{op}{s} {m},{ra}")
            }
            _ => {
                let m = self.mem(1);
                format!("{op}{s} {ra},{m}")
            }
        };
        self.need(read);
        self.fx(&line, ALL, x);
    }

    fn unary_shift(&mut self) {
        let sz = self.size();
        let a = self.scratch();
        let dst = if self.chance(4) {
            self.mem(1)
        } else {
            self.r(a, sz)
        };
        let s = sfx(sz);
        match self.rng.below(8) {
            0 => self.fx(&format!("inc{s} {dst}"), ALL & !CF, 0),
            1 => self.fx(&format!("dec{s} {dst}"), ALL & !CF, 0),
            2 => self.fx(&format!("neg{s} {dst}"), ALL, 0),
            3 => self.emit(&format!("not{s} {dst}")),
            k => {
                // shifts and rotates by an immediate or CL: counts 0, 1, the size and beyond
                let op = *self
                    .rng
                    .pick(&["shl", "shr", "sar", "rol", "ror", "rcl", "rcr"]);
                let bits = sz as u64 * 8;
                let raw = *self
                    .rng
                    .pick(&[0u64, 0, 1, 1, 2, 7, bits - 1, bits, bits + 1, 31, 63]);
                let c = raw & if sz == 8 { 63 } else { 31 };
                let rot = op.starts_with('r');
                let read = if op.starts_with("rc") { CF } else { 0 };
                let (d, mut x) = if c == 0 {
                    (0, 0)
                } else if rot {
                    (CF | OF, if c == 1 { 0 } else { OF })
                } else {
                    (ALL, if c == 1 { AF } else { AF | OF })
                };
                // a shift's CF for a count beyond the operand size is undefined
                if !rot && c > bits {
                    x |= CF;
                }
                self.need(read);
                if k == 4 && c != 0 && !dst.contains("cx") && !dst.contains("%cl") {
                    // by CL (RCX's low byte, a scratch register), set just before
                    self.emit(&format!("mov ${raw},%cl"));
                    self.fx(&format!("{op}{s} %cl,{dst}"), d, x);
                } else {
                    self.fx(&format!("{op}{s} ${raw},{dst}"), d, x);
                }
            }
        }
    }

    fn mov_forms(&mut self) {
        let sz = self.size();
        let a = self.scratch();
        let ra = self.r(a, sz);
        let s = sfx(sz);
        match self.rng.below(9) {
            0 => {
                let b = self.scratch();
                let rb = self.r(b, sz);
                self.emit(&format!("mov{s} {rb},{ra}"))
            }
            1 => {
                let m = self.mem(1);
                self.emit(&format!("mov{s} {m},{ra}"))
            }
            2 => {
                let m = self.mem(1);
                self.emit(&format!("mov{s} {ra},{m}"))
            }
            3 => {
                let v = self.rng.u64();
                if sz == 8 && self.chance(2) {
                    self.emit(&format!("movabs ${v:#x},{ra}"))
                } else {
                    let v = match sz {
                        1 => v & 0xff,
                        2 => v & 0xffff,
                        4 => v & 0xffff_ffff,
                        _ => v as i32 as i64 as u64,
                    };
                    self.emit(&format!("mov{s} ${},{ra}", v as i64))
                }
            }
            4 => {
                // MOVZX/MOVSX from memory or a register, every source and destination size
                let dsz = *self.rng.pick(if self.b32() {
                    &[2u8, 4][..]
                } else {
                    &[2u8, 4, 8][..]
                });
                let ssz = if dsz == 2 {
                    1
                } else {
                    *self.rng.pick(&[1u8, 2])
                };
                let rd = self.r(a, dsz);
                let op = if self.chance(2) { "movz" } else { "movs" };
                let src = if self.chance(2) {
                    self.mem(1)
                } else {
                    let b = self.scratch();
                    self.r(b, ssz)
                };
                self.emit(&format!("{op}{}{} {src},{rd}", sfx(ssz), sfx(dsz)))
            }
            5 if !self.b32() => {
                let m = self.mem(1);
                let rd = self.r(a, 8);
                self.emit(&format!("movslq {m},{rd}"))
            }
            6 | 5 => {
                // LEA, every form (no memory access)
                let w = self.w();
                let rd = self.r(a, w);
                let b = self.scratch();
                let rb = self.r(b, w);
                let i = self.scratch();
                let ri = self.r(i, w);
                let d = (self.rng.u64() as i32 as i64) >> self.rng.below(31);
                let sc = *self.rng.pick(&[1, 2, 4, 8]);
                let f = match self.rng.below(4) {
                    0 => format!("{d}({rb})"),
                    1 => format!("{d}({rb},{ri},{sc})"),
                    2 => format!("{d}(,{ri},{sc})"),
                    _ => format!("({rb},{ri})"),
                };
                self.emit(&format!("lea {f},{rd}"))
            }
            7 => {
                if self.chance(2) {
                    let b = self.scratch();
                    let rb = self.r(b, sz);
                    self.emit(&format!("xchg{s} {rb},{ra}"))
                } else {
                    let m = self.mem(sz as u64);
                    self.emit(&format!("xchg{s} {ra},{m}"))
                }
            }
            _ => match self.rng.below(4) {
                0 if !self.b32() => self.emit("cqto"),
                0 => self.emit("cltd"),
                1 => self.emit("cwtl"),
                2 if !self.b32() => self.emit("cltq"),
                _ => {
                    let sz = if !self.b32() && self.chance(2) { 8 } else { 4 };
                    let r = self.r(a, sz);
                    self.emit(&format!("bswap {r}"))
                }
            },
        }
    }

    fn muldiv(&mut self) {
        let sz = *self.rng.pick(if self.b32() {
            &[2u8, 4][..]
        } else {
            &[2u8, 4, 8][..]
        });
        let s = sfx(sz);
        let a = self.scratch();
        let b = self.scratch();
        let (ra, rb) = (self.r(a, sz), self.r(b, sz));
        match self.rng.below(5) {
            0 => self.fx(&format!("imul{s} {rb},{ra}"), ALL, SF | ZF | AF | PF),
            1 => {
                let v = self.rng.below(2000) as i64 - 1000;
                self.fx(&format!("imul{s} ${v},{rb},{ra}"), ALL, SF | ZF | AF | PF)
            }
            2 => {
                let op = if self.chance(2) { "mul" } else { "imul" };
                let src = if self.chance(3) { self.mem(1) } else { rb };
                self.fx(&format!("{op}{s} {src}"), ALL, SF | ZF | AF | PF)
            }
            _ => {
                // DIV/IDIV that cannot fault: a positive nonzero divisor (not RAX/RDX), RDX
                // the zero or sign extension of RAX
                let d = if self.b32() {
                    *self.rng.pick(&[1usize, 3, 4])
                } else {
                    *self.rng.pick(&[1usize, 3, 4, 5, 6, 7, 8, 9, 10, 11])
                };
                let rd = self.r(d, sz);
                let max = if sz == 2 { 0x7fff } else { 0x7fff_ffff };
                self.fx(&format!("and{s} ${max},{rd}"), ALL, AF);
                self.fx(&format!("or{s} $1,{rd}"), ALL, AF);
                if self.chance(2) {
                    let rdx = self.r(2, sz);
                    self.fx(&format!("xor{s} {rdx},{rdx}"), ALL, AF);
                    self.fx(&format!("div{s} {rd}"), ALL, ALL);
                } else {
                    self.emit(match sz {
                        2 => "cwtd",
                        4 => "cltd",
                        _ => "cqto",
                    });
                    self.fx(&format!("idiv{s} {rd}"), ALL, ALL);
                }
            }
        }
    }

    /// Instructions that read flags: SETcc, CMOVcc, PUSHF, LAHF.
    fn consumer(&mut self) {
        let (cc, read) = *self.rng.pick(&CONDS);
        let a = self.scratch();
        match self.rng.below(4) {
            0 => {
                let d = if self.chance(3) {
                    self.mem(1)
                } else {
                    self.r(a, 1)
                };
                self.need(read);
                self.emit(&format!("set{cc} {d}"))
            }
            1 | 2 => {
                let sz = if self.b32() {
                    4
                } else {
                    *self.rng.pick(&[2u8, 4, 8])
                };
                let ra = self.r(a, sz);
                let src = if self.chance(3) {
                    self.mem(1)
                } else {
                    let b = self.scratch();
                    self.r(b, sz)
                };
                self.need(read);
                self.emit(&format!("cmov{cc}{} {src},{ra}", sfx(sz)))
            }
            _ => {
                if self.chance(2) {
                    self.need(ALL);
                    let w = self.w();
                    let ra = self.r(a, w);
                    self.emit(if w == 8 { "pushfq" } else { "pushfl" });
                    self.emit(&format!("pop {ra}"));
                } else {
                    self.need(SF | ZF | AF | PF | CF);
                    self.emit("lahf");
                }
            }
        }
    }

    fn bitops(&mut self) {
        let sz = *self.rng.pick(if self.b32() {
            &[2u8, 4][..]
        } else {
            &[2u8, 4, 8][..]
        });
        let s = sfx(sz);
        let a = self.scratch();
        let b = self.scratch();
        let (ra, rb) = (self.r(a, sz), self.r(b, sz));
        let op = *self.rng.pick(&["bt", "bts", "btr", "btc"]);
        // BT*: CF defined, ZF kept, OF SF AF PF undefined
        let (d, x) = (ALL & !ZF, OF | SF | AF | PF);
        match self.rng.below(3) {
            0 => {
                let k = self.rng.below(sz as u64 * 8);
                let dst = if self.chance(3) { self.mem(1) } else { ra };
                self.fx(&format!("{op}{s} ${k},{dst}"), d, x);
            }
            1 => self.fx(&format!("{op}{s} {rb},{ra}"), d, x),
            _ if a != b => {
                // BSF/BSR of a nonzero source (a zero source leaves the destination undefined)
                let op = if self.chance(2) { "bsf" } else { "bsr" };
                self.fx(&format!("or{s} $0x10,{rb}"), ALL, AF);
                self.fx(&format!("{op}{s} {rb},{ra}"), ALL, ALL & !ZF);
            }
            _ => {}
        }
    }

    /// TZCNT/LZCNT (CF and ZF defined, OF SF AF PF undefined) and SHLD/SHRD by an immediate or
    /// CL (AF undefined, OF for counts above 1), register and memory operands: the forms
    /// Config::flag_inline translates inline (XPERF-FLAGINL).
    fn flag_forms(&mut self) {
        let sz = *self.rng.pick(if self.b32() {
            &[2u8, 4][..]
        } else {
            &[2u8, 4, 8][..]
        });
        let s = sfx(sz);
        let a = self.scratch();
        let b = self.scratch();
        let (ra, rb) = (self.r(a, sz), self.r(b, sz));
        if self.chance(2) {
            let op = if self.chance(2) { "tzcnt" } else { "lzcnt" };
            let src = if self.chance(3) { self.mem(1) } else { rb };
            self.fx(&format!("{op}{s} {src},{ra}"), ALL, OF | SF | AF | PF);
            return;
        }
        let op = if self.chance(2) { "shrd" } else { "shld" };
        let bits = sz as u64 * 8;
        let c = 1 + self.rng.below(bits - 1);
        let x = if c == 1 { AF } else { AF | OF };
        let dst = if self.chance(3) { self.mem(1) } else { ra };
        if self.chance(3) && !dst.contains("cx") && !rb.contains("cx") && !rb.contains("%cl") {
            // by CL (RCX's low byte, a scratch register), set just before
            self.emit(&format!("mov ${c},%cl"));
            self.fx(&format!("{op}{s} %cl,{rb},{dst}"), ALL, x);
        } else {
            self.fx(&format!("{op}{s} ${c},{rb},{dst}"), ALL, x);
        }
    }

    /// PUSH/POP pairs (registers, memory, immediates) and a POPF of a value with only the
    /// arithmetic flags changed.
    fn stack_ops(&mut self) {
        let w = self.w();
        let a = self.scratch();
        let ra = self.r(a, w);
        match self.rng.below(4) {
            0 => {
                let b = self.scratch();
                let rb = self.r(b, w);
                self.emit(&format!("push {ra}"));
                self.emit(&format!("pop {rb}"));
            }
            1 => {
                let m = self.mem(1);
                self.emit(&format!("push{} {m}", sfx(w)));
                let m2 = self.mem(1);
                self.emit(&format!("pop{} {m2}", sfx(w)));
            }
            2 => {
                let v = self.rng.u64() as i32;
                self.emit(&format!("push{} ${v}", sfx(w)));
                self.emit(&format!("pop {ra}"));
            }
            _ => {
                self.need(ALL);
                let v = self.rng.u64() & ALL;
                self.emit(if w == 8 { "pushfq" } else { "pushfl" });
                self.emit(&format!("pop {ra}"));
                let r32 = self.r(a, 4);
                self.emit(&format!("and ${:#x},{r32}", !ALL as u32));
                self.emit(&format!("or ${v:#x},{r32}"));
                self.emit(&format!("push {ra}"));
                self.fx(if w == 8 { "popfq" } else { "popfl" }, ALL, 0);
            }
        }
    }

    /// REP MOVS/STOS, LODS, REPE CMPS, REPNE SCAS, both directions.
    fn strings(&mut self) {
        if self.o.rep_heavy && self.chance(2) {
            return self.strings_heavy();
        }
        let w = self.w();
        let sz = *self.rng.pick(if w == 8 {
            &[1u8, 2, 4, 8][..]
        } else {
            &[1u8, 2, 4][..]
        });
        let n = 1 + self.rng.below(24);
        let back = self.chance(3);
        let bx = self.bx();
        let (si, di, cx) = (self.r(3, w), self.r(4, w), self.r(1, 4));
        let span = n * sz as u64;
        let (mut s0, mut d0) = (
            STR_AREA + self.rng.below(0x100),
            STR_AREA + 0x200 + self.rng.below(0x100),
        );
        if back {
            s0 += span - sz as u64;
            d0 += span - sz as u64;
        }
        self.emit(&format!("lea {s0:#x}({bx}),{si}"));
        self.emit(&format!("lea {d0:#x}({bx}),{di}"));
        self.emit(&format!("mov ${n},{cx}"));
        self.emit(if back { "std" } else { "cld" });
        let s = sfx(sz);
        match self.rng.below(6) {
            0 | 1 => self.emit(&format!("rep movs{s}")),
            2 => self.emit(&format!("rep stos{s}")),
            3 => self.fx(&format!("repe cmps{s}"), ALL, 0),
            4 => self.emit(&format!("lods{s}")),
            _ => self.fx(&format!("repne scas{s}"), ALL, 0),
        }
        self.emit("cld");
    }

    /// Partial register writes: AH/CH/DH, 8/16-bit writes that keep the upper bits.
    fn partial(&mut self) {
        let hi = ["%ah", "%ch", "%dh"];
        let lo = ["%al", "%cl", "%dl"];
        match self.rng.below(3) {
            0 => {
                let (a, b) = (*self.rng.pick(&hi), *self.rng.pick(&lo));
                if self.chance(2) {
                    self.emit(&format!("mov {a},{b}"))
                } else {
                    self.emit(&format!("mov {b},{a}"))
                }
            }
            1 => {
                let a = *self.rng.pick(&hi);
                let v = self.rng.below(256);
                self.fx(&format!("addb ${v},{a}"), ALL, 0)
            }
            _ => {
                let a = self.scratch();
                let r16 = self.r(a, 2);
                let v = self.rng.below(65536);
                self.emit(&format!("movw ${v},{r16}"))
            }
        }
    }

    /// DEFAULT-ON AUDIT (Opts::narrow; OPT-XLATE-RMW NARROW and FLAGSNZCV): 8- and 16-bit
    /// register forms between low and high bytes, whose merges NARROW drops when dead, SETcc and
    /// CMOVcc on them, and LAHF/SAHF and PUSHF/POPF round trips of the flags.
    fn narrow(&mut self) {
        const B8: [&str; 6] = ["%al", "%cl", "%dl", "%ah", "%ch", "%dh"];
        let ops: [(&str, u64, u64); 8] = [
            ("add", 0, 0),
            ("sub", 0, 0),
            ("adc", CF, 0),
            ("sbb", CF, 0),
            ("and", 0, AF),
            ("or", 0, AF),
            ("xor", 0, AF),
            ("cmp", 0, 0),
        ];
        match self.rng.below(7) {
            0 => {
                let (op, read, x) = *self.rng.pick(&ops);
                let (a, b) = (*self.rng.pick(&B8), *self.rng.pick(&B8));
                self.need(read);
                self.fx(&format!("{op}b {b},{a}"), ALL, x)
            }
            1 => {
                let (op, read, x) = *self.rng.pick(&ops);
                let (a, b) = (self.scratch(), self.scratch());
                let (ra, rb) = (self.r(a, 2), self.r(b, 2));
                self.need(read);
                self.fx(&format!("{op}w {rb},{ra}"), ALL, x)
            }
            2 => {
                let wide = self.chance(2);
                let dst = if wide {
                    let a = self.scratch();
                    self.r(a, 2)
                } else {
                    self.rng.pick(&B8).to_string()
                };
                let s = if wide { "w" } else { "b" };
                match self.rng.below(5) {
                    0 => self.fx(&format!("inc{s} {dst}"), ALL & !CF, 0),
                    1 => self.fx(&format!("dec{s} {dst}"), ALL & !CF, 0),
                    2 => self.fx(&format!("neg{s} {dst}"), ALL, 0),
                    3 => self.emit(&format!("not{s} {dst}")),
                    _ => {
                        let bits = if wide { 16 } else { 8 };
                        let c = 1 + self.rng.below(bits - 1);
                        let op = *self.rng.pick(&["shl", "shr", "sar", "rol", "ror"]);
                        let (d, x) = if op.starts_with('r') {
                            (CF | OF, if c == 1 { 0 } else { OF })
                        } else {
                            (ALL, if c == 1 { AF } else { AF | OF })
                        };
                        self.fx(&format!("{op}{s} ${c},{dst}"), d, x)
                    }
                }
            }
            3 => {
                let (cc, read) = *self.rng.pick(&CONDS);
                let a = *self.rng.pick(&B8);
                self.need(read);
                self.emit(&format!("set{cc} {a}"));
            }
            4 => {
                let (cc, read) = *self.rng.pick(&CONDS);
                let (a, b) = (self.scratch(), self.scratch());
                let (ra, rb) = (self.r(a, 2), self.r(b, 2));
                self.need(read);
                self.emit(&format!("cmov{cc}w {rb},{ra}"));
            }
            5 => {
                self.need(SF | ZF | AF | PF | CF);
                self.emit("lahf");
                let v = self.rng.below(256);
                self.fx(&format!("xorb ${v},%ah"), ALL, AF);
                self.fx("sahf", SF | ZF | AF | PF | CF, 0);
            }
            _ => {
                // the arithmetic flags flipped through the stack (never TF, IF or DF)
                self.need(ALL);
                let v = self.rng.below(0x1000) & ALL;
                self.emit("pushf");
                self.emit(&format!("xorl ${v:#x},({})", self.sp()));
                self.fx("popf", ALL, 0);
            }
        }
    }

    /// DEFAULT-ON AUDIT (Opts::mmx; OPT-X64 MMXV, MMXWB, MMXWARM, MMXR and XPERF-MMXLAZY): a
    /// run of 2 to 6 MMX instructions (register and memory forms, shifts, MOVD/MOVQ to and from
    /// the integer registers) ended by EMMS, so the x87 items after it find an empty stack.
    fn mmx(&mut self) {
        const OPS: [&str; 22] = [
            "paddb",
            "paddw",
            "paddd",
            "paddq",
            "psubb",
            "psubw",
            "psubd",
            "paddusb",
            "psubsw",
            "pmullw",
            "pmulhw",
            "pmaddwd",
            "pand",
            "pandn",
            "por",
            "pxor",
            "pcmpeqb",
            "pcmpgtw",
            "punpcklbw",
            "punpckhwd",
            "packuswb",
            "packssdw",
        ];
        let n = 2 + self.rng.below(5);
        for _ in 0..n {
            let (a, b) = (self.rng.below(8), self.rng.below(8));
            match self.rng.below(7) {
                0 => {
                    let m = self.mem(8);
                    self.emit(&format!("movq {m},%mm{a}"))
                }
                1 => {
                    let m = self.mem(8);
                    self.emit(&format!("movq %mm{a},{m}"))
                }
                2 | 3 => {
                    let op = *self.rng.pick(&OPS);
                    if self.chance(3) {
                        let m = self.mem(8);
                        self.emit(&format!("{op} {m},%mm{a}"))
                    } else {
                        self.emit(&format!("{op} %mm{b},%mm{a}"))
                    }
                }
                4 => {
                    let op = *self.rng.pick(&[
                        "psllw", "psrlw", "psraw", "pslld", "psrld", "psrad", "psllq", "psrlq",
                    ]);
                    let c = *self.rng.pick(&[0u64, 1, 7, 15, 16, 31, 32, 63, 64]);
                    self.emit(&format!("{op} ${c},%mm{a}"))
                }
                5 => {
                    let r = self.scratch();
                    if !self.b32() && self.chance(2) {
                        let r = self.r(r, 8);
                        self.emit(&format!("movq {r},%mm{a}"))
                    } else {
                        let r = self.r(r, 4);
                        self.emit(&format!("movd {r},%mm{a}"))
                    }
                }
                _ => {
                    let r = self.scratch();
                    let r = self.r(r, 4);
                    self.emit(&format!("movd %mm{a},{r}"))
                }
            }
        }
        self.emit("emms");
    }

    /// DEFAULT-ON AUDIT (Opts::rep_heavy; OPT-REPSTR REPBULK, OPT-X64 REPCHUNK): REP MOVS/STOS of
    /// up to 0x300 bytes, counts round the chunk sizes (0 included), forward and backward, the
    /// destination up to 64 bytes before or after the source (overlapping copies).
    fn strings_heavy(&mut self) {
        let w = self.w();
        let sz = *self.rng.pick(if w == 8 {
            &[1u8, 2, 4, 8][..]
        } else {
            &[1u8, 2, 4][..]
        });
        let max = 0x300 / sz as u64;
        let n = if self.chance(2) {
            (*self.rng.pick(&[
                0u64, 1, 2, 3, 7, 8, 15, 16, 17, 31, 32, 33, 63, 64, 65, 127, 128, 129,
            ]))
            .min(max)
        } else {
            1 + self.rng.below(max)
        };
        let back = self.chance(3);
        let bx = self.bx();
        let (si, di, cx) = (self.r(3, w), self.r(4, w), self.r(1, 4));
        let mut s0 = STR_AREA + 0x100 + self.rng.below(0x40);
        let mut d0 = s0 + self.rng.below(129) - 64;
        if back && n > 0 {
            s0 += n * sz as u64 - sz as u64;
            d0 += n * sz as u64 - sz as u64;
        }
        self.emit(&format!("lea {s0:#x}({bx}),{si}"));
        self.emit(&format!("lea {d0:#x}({bx}),{di}"));
        self.emit(&format!("mov ${n},{cx}"));
        self.emit(if back { "std" } else { "cld" });
        let s = sfx(sz);
        if self.chance(3) {
            self.emit(&format!("rep stos{s}"));
        } else {
            self.emit(&format!("rep movs{s}"));
        }
        self.emit("cld");
    }

    /// LOCK forms, CMPXCHG, XADD (naturally aligned: no split locks).
    fn atomics(&mut self) {
        let sz = *self.rng.pick(if self.b32() {
            &[1u8, 2, 4][..]
        } else {
            &[1u8, 2, 4, 8][..]
        });
        let s = sfx(sz);
        let a = self.scratch();
        let ra = self.r(a, sz);
        let m = self.mem(sz as u64);
        match self.rng.below(4) {
            0 => {
                let op = *self.rng.pick(&["add", "sub", "and", "or", "xor"]);
                let x = if matches!(op, "and" | "or" | "xor") {
                    AF
                } else {
                    0
                };
                self.fx(&format!("lock {op}{s} {ra},{m}"), ALL, x)
            }
            1 => self.fx(&format!("lock xadd{s} {ra},{m}"), ALL, 0),
            2 if a != 0 => self.fx(&format!("lock cmpxchg{s} {ra},{m}"), ALL, 0),
            _ => self.fx(&format!("lock inc{s} {m}"), ALL & !CF, 0),
        }
    }

    /// A multiword add or subtract: ADD then ADC (or SUB then SBB) over memory words, with CF
    /// carried through MOVs and INC (which keeps it).
    fn adc_chain(&mut self) {
        let w = self.w();
        let s = sfx(w);
        let a = self.scratch();
        let ra = self.r(a, w);
        let bx = self.bx();
        let (x, y) = (self.rng.below(0x50) * 8, 0x300 + self.rng.below(0x50) * 8);
        let (first, rest) = if self.chance(2) {
            ("add", "adc")
        } else {
            ("sub", "sbb")
        };
        let n = 2 + self.rng.below(3);
        for k in 0..n {
            self.emit(&format!("mov{s} {:#x}({bx}),{ra}", x + k * w as u64));
            let op = if k == 0 { first } else { rest };
            self.fx(
                &format!("{op}{s} {:#x}({bx}),{ra}", y + k * w as u64),
                ALL,
                0,
            );
            let b = self.scratch();
            if b != a && self.chance(3) {
                let rb = self.r(b, w);
                self.fx(&format!("inc {rb}"), ALL & !CF, 0);
            }
            self.emit(&format!("mov{s} {ra},{:#x}({bx})", x + k * w as u64));
        }
        if self.chance(2) {
            let r1 = self.r(a, 1);
            self.emit(&format!("setc {r1}"));
        }
    }

    /// CLC/STC/CMC, SAHF, shifts by zero followed by a reader of the older flags.
    fn flag_ops(&mut self) {
        match self.rng.below(4) {
            0 => {
                let op = *self.rng.pick(&["clc", "stc", "cmc"]);
                if op == "cmc" {
                    self.need(CF);
                }
                self.fx(op, CF, 0)
            }
            1 => {
                let v = self.rng.below(256);
                self.emit(&format!("mov ${v},%ah"));
                self.fx("sahf", SF | ZF | AF | PF | CF, 0)
            }
            _ => {
                // a shift by 0 (immediate or CL) changes no flag: the reader sees the older ones
                let a = 1 + self.scratch() % 4;
                let ra = self.r(if a == 1 { 0 } else { a }, 4);
                let r8 = self.r(if a == 1 { 0 } else { a }, 1);
                if self.chance(2) {
                    self.need(ALL);
                    self.emit(&format!("shl $0,{ra}"));
                } else {
                    self.fx("xor %ecx,%ecx", ALL, AF);
                    self.need(ALL);
                    self.emit(&format!("sar %cl,{ra}"));
                }
                let (cc, read) = *self.rng.pick(&CONDS);
                self.need(read);
                self.emit(&format!("set{cc} {r8}"));
            }
        }
    }

    /// A load from the constant pool: RIP-relative on x64, through a PC thunk on i386.
    fn pool_load(&mut self) {
        let k = self.rng.below(16) * 4;
        let a = self.scratch();
        if self.b32() {
            let l = self.thunk(a);
            let ra = self.r(a, 4);
            let b = self.scratch();
            let rb = self.r(b, 4);
            self.emit(&format!("mov Lpool+{k}-L{l}({ra}),{rb}"));
        } else {
            let sz = *self.rng.pick(&[4u8, 8]);
            let ra = self.r(a, sz);
            self.emit(&format!("mov{} Lpool+{k}(%rip),{ra}", sfx(sz)));
        }
    }

    /// `mov $imm32, %e?x` (EAX..EDI: no REX prefix, the immediate at +1) with labels: `_m<n>`
    /// for the harness (host mutations) and `Lm<n>` for guest stores into it.
    fn patchable_mov(&mut self) {
        let r = *self.rng.pick(&["%eax", "%ecx", "%edx", "%esi", "%edi"]);
        let l = self.new_label();
        let v = self.rng.u64() as u32;
        self.emit(&format!("Lm{l}:"));
        self.emit(&format!("movl ${v:#x},{r}"));
        self.patch_imm.push(l);
        if self.cur != usize::MAX {
            self.smc_targets.push(format!("Lm{l}"));
        }
    }

    // ----- vector and x87 items -----

    fn xr(&mut self) -> String {
        format!("%xmm{}", self.rng.below(if self.b32() { 8 } else { 16 }))
    }
    fn yr(&mut self) -> String {
        format!("%ymm{}", self.rng.below(if self.b32() { 8 } else { 16 }))
    }
    /// An operand in the float area aligned to `align`.
    fn fmem(&mut self, align: u64) -> String {
        let off = FLT_AREA + (self.rng.below(0x700) & !(align - 1));
        format!("{off:#x}({})", self.bx())
    }

    fn sse(&mut self) {
        let ops = [
            "addps",
            "subps",
            "mulps",
            "divps",
            "minps",
            "maxps",
            "addsd",
            "mulsd",
            "subsd",
            "divsd",
            "sqrtps",
            "sqrtsd",
            "andps",
            "orps",
            "xorps",
            "andnps",
            "unpcklps",
            "unpckhpd",
            "paddd",
            "psubq",
            "pmullw",
            "pmuludq",
            "pand",
            "pxor",
            "por",
            "pcmpeqd",
            "pcmpgtb",
            "paddusb",
            "psadbw",
            "punpcklbw",
            "packsswb",
            "pmaddwd",
            "pavgb",
            "pshufb",
            "pminsd",
            "pmulld",
            "cvtps2pd",
            "cvtpd2ps",
            "cvtdq2ps",
            "cvttps2dq",
            "maxsd",
            "minss",
            "haddps",
            "addsubpd",
        ];
        let (a, b) = (self.xr(), self.xr());
        match self.rng.below(7) {
            0..=2 => {
                let op = *self.rng.pick(&ops);
                let src = if self.chance(3) { self.fmem(16) } else { b };
                self.emit(&format!("{op} {src},{a}"))
            }
            3 => {
                let op = *self
                    .rng
                    .pick(&["pshufd", "shufps", "palignr", "pblendw", "roundps"]);
                let imm = self.rng.below(if op == "roundps" { 16 } else { 256 });
                self.emit(&format!("{op} ${imm},{b},{a}"))
            }
            4 => {
                let op = *self
                    .rng
                    .pick(&["psllq", "psrld", "psraw", "pslldq", "psrldq"]);
                let imm = self.rng.below(20);
                self.emit(&format!("{op} ${imm},{a}"))
            }
            5 => match self.rng.below(5) {
                0 => {
                    let m = self.fmem(16);
                    self.emit(&format!("movaps {m},{a}"))
                }
                1 => {
                    let m = self.fmem(16);
                    self.emit(&format!("movaps {a},{m}"))
                }
                2 => {
                    let m = self.mem(1);
                    self.emit(&format!("movdqu {m},{a}"))
                }
                3 => {
                    let m = self.mem(1);
                    self.emit(&format!("movq {a},{m}"))
                }
                _ => {
                    let m = self.fmem(4);
                    self.emit(&format!("movss {m},{a}"))
                }
            },
            _ => {
                // to and from general registers
                let g = self.scratch();
                let r = self.r(g, self.w());
                let r32 = self.r(g, 4);
                match self.rng.below(6) {
                    0 => self.emit(&format!("movd {a},{r32}")),
                    1 => self.emit(&format!("movd {r32},{a}")),
                    2 => self.emit(&format!("pmovmskb {a},{r32}")),
                    3 => self.emit(&format!("cvttsd2si {a},{r}")),
                    4 => self.emit(&format!("cvtsi2sd {r},{a}")),
                    _ => self.emit(&format!("pextrw $3,{a},{r32}")),
                }
            }
        }
    }

    /// SSE instructions that write RFLAGS, then a reader.
    fn sse_flags(&mut self) {
        let (a, b) = (self.xr(), self.xr());
        let op = *self
            .rng
            .pick(&["ucomisd", "comisd", "ucomiss", "comiss", "ptest"]);
        self.fx(&format!("{op} {b},{a}"), ALL, 0);
        let (cc, read) = *self.rng.pick(&CONDS);
        self.need(read);
        let g = self.scratch();
        let r8 = self.r(g, 1);
        self.emit(&format!("set{cc} {r8}"));
    }

    fn avx(&mut self) {
        let (a, b, c) = (self.yr(), self.yr(), self.yr());
        let (xa, xb, xc) = (
            a.replace("ymm", "xmm"),
            b.replace("ymm", "xmm"),
            c.replace("ymm", "xmm"),
        );
        match self.rng.below(9) {
            0..=2 => {
                let op = *self.rng.pick(&[
                    "vaddps",
                    "vmulps",
                    "vsubpd",
                    "vandps",
                    "vxorps",
                    "vmaxps",
                    "vminpd",
                    "vpaddd",
                    "vpsubw",
                    "vpxor",
                    "vpand",
                    "vpcmpeqb",
                    "vpmullw",
                    "vpshufb",
                    "vunpcklps",
                    "vpmaxsw",
                ]);
                if self.chance(3) {
                    self.emit(&format!("{op} {xc},{xb},{xa}"))
                } else {
                    self.emit(&format!("{op} {c},{b},{a}"))
                }
            }
            3 => {
                let op = *self
                    .rng
                    .pick(&["vfmadd231ps", "vfmadd213pd", "vfnmadd231ps"]);
                self.emit(&format!("{op} {c},{b},{a}"))
            }
            4 => {
                let imm = self.rng.below(256);
                let op = *self
                    .rng
                    .pick(&["vshufps", "vperm2f128", "vblendps", "vpermilps"]);
                if op == "vpermilps" {
                    self.emit(&format!("{op} ${imm},{b},{a}"))
                } else {
                    self.emit(&format!("{op} ${imm},{c},{b},{a}"))
                }
            }
            5 => {
                let m = self.fmem(32);
                match self.rng.below(4) {
                    0 => self.emit(&format!("vmovups {m},{a}")),
                    1 => self.emit(&format!("vmovaps {a},{m}")),
                    2 => self.emit(&format!("vbroadcastss {m},{a}")),
                    _ => self.emit(&format!("vmovdqu {m},{xa}")),
                }
            }
            6 => {
                let i = self.rng.below(2);
                if self.chance(2) {
                    self.emit(&format!("vextractf128 ${i},{a},{xb}"))
                } else {
                    self.emit(&format!("vinsertf128 ${i},{xc},{b},{a}"))
                }
            }
            // a legacy SSE write keeps the upper half, a VEX.128 write clears it
            7 => self.emit(&format!("addps {xb},{xa}")),
            _ => {
                if self.chance(4) {
                    self.emit("vzeroupper")
                } else {
                    let k = self.rng.below(70);
                    self.emit(&format!("vpsrlq ${k},{b},{a}"))
                }
            }
        }
    }

    /// A balanced x87 sequence (the stack is as empty after as before), in an MXCSR fence when
    /// `x87_fenced`.
    fn x87(&mut self) {
        let slot = format!("{MXCSR_SLOT:#x}({})", self.bx());
        if self.x87_fenced {
            self.emit(&format!("stmxcsr {slot}"));
        }
        self.x87_item();
        if self.x87_fenced {
            self.emit(&format!("ldmxcsr {slot}"));
            self.emit(&format!("movl $0,{slot}"));
        }
    }

    fn x87_item(&mut self) {
        let m = |g: &mut G| {
            let off = FLT_AREA + g.rng.below(0xe0) * 8;
            format!("{off:#x}({})", g.bx())
        };
        let (m1, m2, m3) = (m(self), m(self), m(self));
        match self.rng.below(7) {
            0 => {
                let op = *self
                    .rng
                    .pick(&["faddp", "fmulp", "fsubp", "fsubrp", "fdivp", "fdivrp"]);
                self.emit(&format!("fldl {m1}"));
                self.emit(&format!("fldl {m2}"));
                self.emit(op);
                self.emit(&format!("fstpl {m3}"));
            }
            1 => {
                self.emit(&format!("fildl {m1}"));
                self.emit(&format!("fmull {m2}"));
                self.emit(&format!("fistpl {m3}"));
            }
            2 => {
                let k = *self
                    .rng
                    .pick(&["fld1", "fldpi", "fldz", "fldl2e", "fldln2"]);
                self.emit(k);
                self.emit(&format!("fldl {m1}"));
                let op = *self.rng.pick(&["fsqrt", "fabs", "fchs", "frndint", "fxch"]);
                self.emit(op);
                self.emit("faddp");
                self.emit(&format!("fstps {m3}"));
            }
            3 => {
                self.emit(&format!("fldl {m1}"));
                self.emit(&format!("fldl {m2}"));
                let op = *self.rng.pick(&["fcomip", "fucomip"]);
                self.fx(&format!("{op} %st(1),%st"), ALL, 0);
                self.emit("fstp %st(0)");
            }
            4 => {
                self.emit(&format!("fldt {m1}"));
                self.emit(&format!("fstpt {m3}"));
            }
            5 => {
                self.emit(&format!("fldl {m1}"));
                self.emit(&format!("fldl {m2}"));
                self.emit("fxch %st(1)");
                self.emit("fsubp");
                self.emit("fnstsw %ax");
                self.emit(&format!("fstpl {m3}"));
            }
            _ => {
                // precision and rounding control (every exception masked), then back
                let cw = *self
                    .rng
                    .pick(&[0x37fu16, 0x77f, 0xb7f, 0xf7f, 0x27f, 0x07f]);
                self.emit(&format!("movw ${cw:#x},{m1}"));
                self.emit(&format!("fldcw {m1}"));
                self.emit(&format!("fldl {m2}"));
                self.emit(&format!("fistpll {m3}"));
                self.emit(&format!("movw $0x37f,{m1}"));
                self.emit(&format!("fldcw {m1}"));
            }
        }
    }

    /// Guest self-modifying code: a store into the immediate of a `mov $imm` the program runs
    /// later (in this block or in a helper it may call).
    fn guest_smc(&mut self) {
        let g = self.scratch();
        let r32 = self.r(g, 4);
        let target = if !self.funcs.is_empty() && self.chance(2) {
            let f = self.rng.below(self.funcs.len() as u64) as usize;
            self.funcs[f].smc_targets.first().cloned()
        } else {
            None
        };
        let local = target.is_none();
        let target = target.unwrap_or_else(|| {
            let l = self.new_label();
            format!("Lm{l}")
        });
        if self.b32() {
            let t = if g == 0 { 1 } else { 0 };
            let l = self.thunk(t);
            let rt = self.r(t, 4);
            self.emit(&format!("movl {r32},{target}+1-L{l}({rt})"));
        } else {
            self.emit(&format!("movl {r32},{target}+1(%rip)"));
        }
        if local {
            if self.chance(2) {
                self.alu();
            }
            let r = *self.rng.pick(&["%eax", "%ecx", "%edx", "%esi", "%edi"]);
            let v = self.rng.u64() as u32;
            self.emit(&format!("{target}:"));
            self.emit(&format!("movl ${v:#x},{r}"));
        }
    }

    /// Guest JIT: copy a template into the JIT buffer (REP MOVSB from the code), then call it.
    fn guest_jit(&mut self) {
        if self.templates.is_empty() {
            return;
        }
        let t = self.rng.pick(&self.templates).clone();
        let w = self.w();
        let (si, cx) = (self.r(3, w), self.r(1, 4));
        let at = self.lay.jitbuf + self.rng.below(4) * 0x400;
        if self.b32() {
            let l = self.thunk(3);
            self.emit(&format!("lea {t}-L{l}({si}),{si}"));
        } else {
            self.emit(&format!("lea {t}(%rip),{si}"));
        }
        self.load_addr(4, at);
        self.emit(&format!("mov ${t}_end-{t},{cx}"));
        self.emit("cld");
        self.emit("rep movsb");
        self.load_addr(0, at);
        let ra = self.r(0, w);
        self.emit(&format!("call *{ra}"));
        self.u = ALL;
    }

    // ----- faults -----

    fn fault(&mut self) {
        let id = self.new_label();
        let w = self.w();
        let g = self.scratch();
        let rg = self.r(g, w);
        let guard = self.lay.guard;
        let b = self.scratch();
        let sz = self.size();
        let rb = self.r(b, sz);
        let s = sfx(sz);
        // (the flags each would write, undefined ones: unused since the handler sets them all)
        let kinds = if self.o.split_rmw { 14 } else { 11 };
        let (what, line, _d, _x): (&'static str, String, u64, u64) = match self.rng.below(kinds) {
            0 => {
                let a = guard + self.rng.below(0x100);
                self.load_addr(g, a);
                ("load", format!("mov{s} ({rg}),{rb}"), 0, 0)
            }
            1 => {
                let a = guard + self.rng.below(0x100);
                self.load_addr(g, a);
                ("store", format!("mov{s} {rb},({rg})"), 0, 0)
            }
            2 => {
                self.load_addr(g, guard);
                ("rmw", format!("add{s} {rb},({rg})"), ALL, 0)
            }
            3 => {
                // a store that crosses into the guard page: x86 writes none of it
                let k = 1 + self.rng.below(w as u64 - 1);
                self.load_addr(g, guard - k);
                let rb = self.r(b, w);
                ("split-store", format!("mov {rb},({rg})"), 0, 0)
            }
            4 => {
                // REP STOSB that runs into the guard page: RCX/RDI at the faulting iteration
                let n = 8 + self.rng.below(40);
                let k = 1 + self.rng.below(n - 1);
                self.load_addr(4, guard - k);
                self.emit(&format!("mov ${n},%ecx"));
                self.emit("cld");
                ("rep-stos", "rep stosb".to_string(), 0, 0)
            }
            5 => {
                self.load_addr(g, guard - 8);
                let r = self.xr();
                ("split-load", format!("movdqu ({rg}),{r}"), 0, 0)
            }
            6 => {
                let dv = self.r(if self.b32() { 4 } else { 5 }, 4);
                self.fx(&format!("xor {dv},{dv}"), ALL, AF);
                ("div0", format!("divl {dv}"), ALL, ALL)
            }
            7 => {
                let dv = self.r(3, 4);
                self.emit("mov $0x80000000,%eax");
                self.emit("cltd");
                self.emit(&format!("mov $-1,{dv}"));
                ("idiv-overflow", format!("idivl {dv}"), ALL, ALL)
            }
            8 => ("int3", "int3".to_string(), 0, 0),
            9 => ("ud2", "ud2".to_string(), 0, 0),
            11 => {
                // DEFAULT-ON AUDIT: a read-modify-write that crosses into the guard page: x86
                // writes none of it and changes no flag
                let sz = *self.rng.pick(if self.b32() {
                    &[2u8, 4][..]
                } else {
                    &[2u8, 4, 8][..]
                });
                let k = 1 + self.rng.below(sz as u64 - 1);
                self.load_addr(g, guard - k);
                let s = sfx(sz);
                let line = if self.chance(3) {
                    let op = *self.rng.pick(&["inc", "dec", "neg", "not", "shl", "ror"]);
                    if matches!(op, "shl" | "ror") {
                        format!("{op}{s} $1,({rg})")
                    } else {
                        format!("{op}{s} ({rg})")
                    }
                } else {
                    let op = *self
                        .rng
                        .pick(&["add", "sub", "adc", "sbb", "and", "or", "xor", "xchg"]);
                    if matches!(op, "adc" | "sbb") {
                        self.need(CF);
                    }
                    format!("{op}{s} {},({rg})", self.r(b, sz))
                };
                ("split-rmw", line, ALL, 0)
            }
            12 => {
                // DEFAULT-ON AUDIT: an 8- or 16-bit read-modify-write at the guard page's first
                // byte (a word one byte before it: split), high-byte sources where they encode
                let sz = *self.rng.pick(&[1u8, 2]);
                let at = if sz == 2 && self.chance(2) {
                    guard - 1
                } else {
                    guard
                };
                self.load_addr(g, at);
                let s = sfx(sz);
                let op = *self
                    .rng
                    .pick(&["add", "sub", "adc", "sbb", "and", "or", "xor", "inc", "neg"]);
                if matches!(op, "adc" | "sbb") {
                    self.need(CF);
                }
                let line = if matches!(op, "inc" | "neg") {
                    format!("{op}{s} ({rg})")
                } else if sz == 1 && (g < 5 || self.b32()) && self.chance(2) {
                    format!("{op}b {},({rg})", *self.rng.pick(&["%ah", "%ch", "%dh"]))
                } else {
                    format!("{op}{s} {},({rg})", self.r(b, sz))
                };
                ("narrow-rmw", line, ALL, 0)
            }
            13 => {
                // DEFAULT-ON AUDIT: REP MOVS whose source or destination runs into the guard
                // page (REPBULK's page-split segments): RSI/RDI/RCX at the faulting element
                let sz = *self.rng.pick(if self.b32() {
                    &[1u8, 2, 4][..]
                } else {
                    &[1u8, 2, 4, 8][..]
                });
                let n = 8 + self.rng.below(40);
                let k = 1 + self.rng.below(n * sz as u64 - 1);
                let other = format!("{:#x}({})", STR_AREA + 0x200, self.bx());
                if self.chance(2) {
                    self.load_addr(3, guard - k);
                    let rdi = self.r(4, w);
                    self.emit(&format!("lea {other},{rdi}"));
                } else {
                    self.load_addr(4, guard - k);
                    let rsi = self.r(3, w);
                    self.emit(&format!("lea {other},{rsi}"));
                }
                self.emit(&format!("mov ${n},%ecx"));
                self.emit("cld");
                ("rep-movs", format!("rep movs{}", sfx(sz)), 0, 0)
            }
            _ => {
                let off = FLT_AREA + 8 + self.rng.below(0x40) * 16;
                let r = self.xr();
                (
                    "movaps-misaligned",
                    format!("movaps {off:#x}({}),{r}", self.bx()),
                    0,
                    0,
                )
            }
        };
        if self.o.edge_faults {
            self.edge_tail(&[g, b]);
        }
        self.emit(&format!("Ls{id}:"));
        self.sites.push((id, what, self.u));
        self.emit(&line);
        // every site faults whenever it runs, and the harness's handler sets the arithmetic
        // flags when it resumes after it (oracle.rs run): a tier whose flags at a fault are not
        // the instruction's (no Config::fault_flags) would otherwise take other paths after it
        self.u = 0;
        self.emit(&format!("Lr{id}:"));
        if what == "rep-stos" || what == "rep-movs" {
            self.emit("cld");
        }
        if self.o.edge_faults && self.chance(2) {
            // the producer's flags are dead past the site (only the fault reads them)
            let (a, c) = (self.scratch(), self.scratch());
            let sz = self.size();
            let (ra, rc) = (self.r(a, sz), self.r(c, sz));
            self.fx(&format!("cmp{} {ra},{rc}", sfx(sz)), ALL, 0);
        }
    }

    /// DEFAULT-ON AUDIT (Opts::edge_faults): a flag producer right before a fault site, then
    /// nothing, a JMP or a Jcc to the next instruction, so the fault is the first instruction of
    /// a block whose flags arrive in the carrier from a producer a translator may elide. It
    /// writes no register the site's set-up loaded (`keep`, and RAX..RDI, which the set-ups
    /// use): x64 producers write R9..R14, i386 ones only compare.
    fn edge_tail(&mut self, keep: &[usize]) {
        let sz = self.size();
        let s = sfx(sz);
        let free: Vec<usize> = (6..R64.len()).filter(|i| !keep.contains(i)).collect();
        let (a, c) = (self.scratch(), self.scratch());
        let (ra, rc) = (self.r(a, sz), self.r(c, sz));
        if self.b32() || free.is_empty() || self.chance(4) {
            match self.rng.below(3) {
                0 => self.fx(&format!("cmp{s} {ra},{rc}"), ALL, 0),
                1 => self.fx(&format!("test{s} {ra},{rc}"), ALL, AF),
                _ => {
                    let bits = if sz == 1 { 8 } else { sz as u64 * 8 };
                    let ra = self.r(a, sz.max(2));
                    let k = self.rng.below(bits);
                    self.fx(
                        &format!("bt{} ${k},{ra}", sfx(sz.max(2))),
                        CF | OF | SF | AF | PF,
                        OF | SF | AF | PF,
                    )
                }
            }
        } else {
            let di = *self.rng.pick(&free);
            let d = self.r(di, sz);
            match self.rng.below(5) {
                0 => {
                    let (op, read) =
                        *self
                            .rng
                            .pick(&[("add", 0), ("sub", 0), ("adc", CF), ("sbb", CF)]);
                    self.need(read);
                    self.fx(&format!("{op}{s} {rc},{d}"), ALL, 0)
                }
                1 => {
                    let op = *self.rng.pick(&["and", "or", "xor"]);
                    self.fx(&format!("{op}{s} {rc},{d}"), ALL, AF)
                }
                2 => {
                    let op = *self.rng.pick(&["inc", "dec"]);
                    self.fx(&format!("{op}{s} {d}"), ALL & !CF, 0)
                }
                3 => self.fx(&format!("neg{s} {d}"), ALL, 0),
                _ => {
                    let c = 1 + self.rng.below(sz as u64 * 8 - 1);
                    let op = *self.rng.pick(&["shl", "shr", "sar"]);
                    self.fx(
                        &format!("{op}{s} ${c},{d}"),
                        ALL,
                        if c == 1 { AF } else { AF | OF },
                    )
                }
            }
        }
        match self.rng.below(3) {
            0 => {}
            1 => {
                let l = self.new_label();
                self.emit(&format!("jmp L{l}"));
                self.emit(&format!("L{l}:"));
            }
            _ => {
                let defined: Vec<(&str, u64)> = CONDS
                    .iter()
                    .copied()
                    .filter(|c| c.1 & self.u == 0)
                    .collect();
                let l = self.new_label();
                if defined.is_empty() {
                    self.emit(&format!("jmp L{l}"));
                } else {
                    let (cc, _) = *self.rng.pick(&defined);
                    self.emit(&format!("j{cc} L{l}"));
                }
                self.emit(&format!("L{l}:"));
            }
        }
    }

    // ----- control flow -----

    /// A sequence of constructs costing at most about `budget` dynamic instructions; returns
    /// its cost.
    fn block(&mut self, budget: u32, depth: u32) -> u32 {
        let mut cost = 0;
        let n = 1 + self.rng.below(4);
        for _ in 0..n {
            if cost + 8 > budget {
                break;
            }
            let left = budget - cost;
            cost += match self.rng.below(if depth >= 3 { 2 } else { 9 }) {
                2 => self.if_else(left, depth),
                3 | 4 => self.lp(left, depth),
                5 => self.switch(left, depth),
                6 | 7 => self.call(left),
                8 if self.o.smc && self.cur == usize::MAX && !self.templates.is_empty() => {
                    self.guest_jit();
                    60
                }
                _ => self.straight(),
            };
        }
        cost
    }

    fn straight(&mut self) -> u32 {
        let n = 1 + self.rng.below(self.o.items as u64) as u32;
        for _ in 0..n {
            self.item();
        }
        n * 3
    }

    fn if_else(&mut self, budget: u32, depth: u32) -> u32 {
        let (cc, read) = *self.rng.pick(&CONDS);
        self.need(read);
        let (le, lj, j) = (self.new_label(), self.new_label(), self.new_label());
        self.emit(&format!("Lj{j}:"));
        self.patch_cond.push(j);
        self.emit(&format!("j{cc} L{le}"));
        let u0 = self.u;
        let c1 = self.block(budget / 2, depth + 1);
        let u1 = self.u;
        let has_else = self.chance(2);
        if has_else {
            self.emit(&format!("jmp L{lj}"));
        }
        self.emit(&format!("L{le}:"));
        self.u = u0;
        let c2 = if has_else {
            self.block(budget / 2, depth + 1)
        } else {
            0
        };
        self.emit(&format!("L{lj}:"));
        self.u |= u1;
        c1.max(c2) + 2
    }

    /// A counted loop (1..12 iterations; 1..4 nested), the count in R15 (saved round it) or in a
    /// stack slot, with a conditional break out of the middle sometimes.
    fn lp(&mut self, budget: u32, depth: u32) -> u32 {
        if self.loop_depth >= 2 || budget < 60 {
            return self.straight();
        }
        let n = 1 + self.rng.below(if self.loop_depth == 0 { 12 } else { 4 }) as u32;
        let (lh, lb) = (self.new_label(), self.new_label());
        let reg_counter = !self.b32() && self.chance(2);
        if reg_counter {
            self.emit("push %r15");
            self.emit(&format!("mov ${n},%r15d"));
        } else {
            self.emit(&format!("push{} ${n}", sfx(self.w())));
        }
        self.emit(&format!("L{lh}:"));
        // the head is reached from the entry and the back edge (after DEC, which keeps CF)
        self.u |= CF;
        self.loop_depth += 1;
        let body = (budget / n).saturating_sub(4);
        let c1 = self.block(body / 2, depth + 1);
        let mut brk_u = None;
        if self.chance(3) {
            let (cc, read) = *self.rng.pick(&CONDS);
            self.need(read);
            self.emit(&format!("j{cc} L{lb}"));
            brk_u = Some(self.u);
        }
        let c2 = self.block(body / 2, depth + 1);
        self.loop_depth -= 1;
        if reg_counter {
            self.fx("dec %r15d", ALL & !CF, 0);
        } else {
            let s = format!("dec{} ({})", sfx(self.w()), self.sp());
            self.fx(&s, ALL & !CF, 0);
        }
        self.emit(&format!("jnz L{lh}"));
        self.emit(&format!("L{lb}:"));
        if let Some(b) = brk_u {
            self.u |= b;
        }
        if reg_counter {
            self.emit("pop %r15");
        } else {
            let s = format!("lea {}({}),{}", self.w(), self.sp(), self.sp());
            self.emit(&s);
        }
        n * (c1 + c2 + 2) + 4
    }

    /// A jump table: four cases, entries relative to the table (found PC-relative on x64,
    /// through a PC thunk on i386), then an indirect JMP.
    fn switch(&mut self, budget: u32, depth: u32) -> u32 {
        let w = self.w();
        let a = self.scratch();
        let t = if a == 1 { 2 } else { 1 };
        let (ra, rt, ra32) = (self.r(a, w), self.r(t, w), self.r(a, 4));
        let (lt, lj) = (self.new_label(), self.new_label());
        let cases: Vec<u32> = (0..4).map(|_| self.new_label()).collect();
        self.fx(&format!("and $3,{ra32}"), ALL, AF);
        if self.b32() {
            let l = self.thunk(t);
            self.emit(&format!("lea L{lt}-L{l}({rt}),{rt}"));
            self.emit(&format!("mov ({rt},{ra},4),{ra}"));
        } else {
            self.emit(&format!("lea L{lt}(%rip),{rt}"));
            self.emit(&format!("movslq ({rt},{ra},4),{ra}"));
        }
        self.fx(&format!("add {rt},{ra}"), ALL, 0);
        self.emit(&format!("jmp *{ra}"));
        self.emit(".p2align 2");
        self.emit(&format!("L{lt}:"));
        for c in &cases {
            self.emit(&format!(".long L{c}-L{lt}"));
        }
        let u0 = self.u;
        let (mut uj, mut cost) = (0, 0);
        for (k, c) in cases.iter().enumerate() {
            self.emit(&format!("L{c}:"));
            self.u = u0;
            cost = cost.max(self.block(budget / 3, depth + 1));
            uj |= self.u;
            if k != 3 {
                self.emit(&format!("jmp L{lj}"));
            }
        }
        self.emit(&format!("L{lj}:"));
        self.u = uj;
        cost + 6
    }

    /// A call to a later helper: direct, through a register or through memory, with its
    /// arguments pushed.
    fn call(&mut self, budget: u32) -> u32 {
        let first = if self.cur == usize::MAX {
            0
        } else {
            self.cur + 1
        };
        let cands: Vec<usize> = (first..self.funcs.len())
            .filter(|&k| self.funcs[k].cost + 10 <= budget)
            .collect();
        if cands.is_empty() {
            return self.straight();
        }
        let f = self.funcs[*self.rng.pick(&cands)].clone();
        let w = self.w();
        for _ in 0..f.args {
            if self.chance(2) {
                let v = self.rng.u64() as i32;
                self.emit(&format!("push{} ${v}", sfx(w)));
            } else {
                let a = self.scratch();
                let ra = self.r(a, w);
                self.emit(&format!("push {ra}"));
            }
        }
        let via = self.rng.below(4);
        let ra = self.r(0, w);
        let bx = self.bx();
        let slot = PTR_AREA + self.rng.below(32) * 8;
        let name = &f.name;
        if via < 2 {
            if self.b32() {
                let l = self.thunk(0);
                self.emit(&format!("lea {name}-L{l}({ra}),{ra}"));
            } else {
                self.emit(&format!("lea {name}(%rip),{ra}"));
            }
            if via == 1 {
                self.emit(&format!("mov {ra},{slot:#x}({bx})"));
            }
        }
        if f.flags_in {
            self.need(ALL);
        }
        match via {
            0 => self.emit(&format!("call *{ra}")),
            1 => self.emit(&format!("call *{slot:#x}({bx})")),
            _ => self.emit(&format!("call {name}")),
        }
        self.u = f.exit_u;
        if f.args != 0 && !f.callee_pops {
            let s = format!("lea {}({}),{}", f.args * w as u32, self.sp(), self.sp());
            self.emit(&s);
        }
        f.cost + 4 + f.args
    }

    /// Helper `idx` (it calls only helpers after it, which exist already).
    fn helper(&mut self, idx: usize) -> (String, Func) {
        if self.o.leaves && self.chance(2) {
            return self.leaf(idx);
        }
        let name = format!("Lh{idx}");
        let flags_in = self.chance(3);
        let args = if self.chance(2) {
            self.rng.below(3) as u32
        } else {
            0
        };
        let callee_pops = args != 0 && self.chance(2);
        let framed = args != 0 || self.chance(2);
        self.out.clear();
        self.cur = idx;
        self.smc_targets.clear();
        self.u = if flags_in { 0 } else { ALL };
        let w = self.w();
        self.emit(&format!("{name}:"));
        self.frame = None;
        if framed {
            let locals = 16 * (1 + self.rng.below(6) as u32);
            let (sp, bp) = (self.sp(), self.bp());
            self.emit(&format!("push {bp}"));
            self.emit(&format!("mov {sp},{bp}"));
            self.emit(&format!("sub ${locals},{sp}"));
            self.frame = Some(locals);
            for k in 0..args {
                let a = self.scratch();
                let ra = self.r(a, w);
                self.emit(&format!("mov {}({bp}),{ra}", (2 + k) * w as u32));
            }
        }
        if self.chance(2) {
            self.patchable_mov();
        }
        let mut cost = self.block(self.o.budget / 3, 1) + 6;
        if framed {
            self.emit("leave");
        }
        self.frame = None;
        // a tail call to a later helper that takes no arguments
        let tails: Vec<usize> = (idx + 1..self.funcs.len())
            .filter(|&k| self.funcs[k].args == 0 && self.funcs[k].cost + cost <= self.o.budget)
            .collect();
        let exit_u;
        if args == 0 && !tails.is_empty() && self.chance(3) {
            let t = self.funcs[*self.rng.pick(&tails)].clone();
            if t.flags_in {
                self.need(ALL);
            }
            self.emit(&format!("jmp {}", t.name));
            exit_u = t.exit_u;
            cost += t.cost;
        } else {
            if callee_pops {
                self.emit(&format!("ret ${}", args * w as u32));
            } else {
                self.emit("ret");
            }
            exit_u = self.u;
        }
        let f = Func {
            name,
            flags_in,
            args,
            callee_pops,
            exit_u,
            cost,
            smc_targets: self.smc_targets.clone(),
        };
        (std::mem::take(&mut self.out), f)
    }

    /// Helper `idx` as a leaf (`Opts::leaves`): register and memory items (faults among them),
    /// no branch, no frame, no arguments, then `ret`; it may read the flags its caller left.
    fn leaf(&mut self, idx: usize) -> (String, Func) {
        let name = format!("Lh{idx}");
        let flags_in = self.chance(3);
        self.out.clear();
        self.cur = idx;
        self.smc_targets.clear();
        self.u = if flags_in { 0 } else { ALL };
        self.frame = None;
        self.emit(&format!("{name}:"));
        let n = 1 + self.rng.below(6) as u32;
        for _ in 0..n {
            match self.rng.below(4) {
                0 => self.alu(),
                1 => self.unary_shift(),
                2 => self.mov_forms(),
                _ => self.consumer(),
            }
        }
        self.emit("ret");
        let f = Func {
            name,
            flags_in,
            args: 0,
            callee_pops: false,
            exit_u: self.u,
            cost: 2 * n + 2,
            smc_targets: Vec::new(),
        };
        (std::mem::take(&mut self.out), f)
    }

    /// Guest-JIT template `k`: position-independent straight-line code ending in RET.
    fn template(&mut self, k: usize) -> String {
        self.out.clear();
        let name = format!("Lt{k}");
        self.emit(&format!("{name}:"));
        self.u = ALL;
        self.frame = None;
        for _ in 0..2 + self.rng.below(8) {
            match self.rng.below(5) {
                0 => self.alu(),
                1 => self.unary_shift(),
                2 => self.mov_forms(),
                3 => self.consumer(),
                _ => self.muldiv(),
            }
        }
        self.emit("ret");
        self.emit(&format!("{name}_end:"));
        self.templates.push(name);
        std::mem::take(&mut self.out)
    }
}

/// Generate the program of `seed` for `lay` and assemble it.
pub fn generate(seed: u64, o: Opts, lay: Layout) -> Program {
    let mut g = G {
        rng: Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1),
        o,
        lay,
        label: 0,
        out: String::new(),
        u: 0,
        sites: Vec::new(),
        patch_imm: Vec::new(),
        patch_cond: Vec::new(),
        funcs: Vec::new(),
        cur: usize::MAX,
        frame: None,
        loop_depth: 0,
        smc_targets: Vec::new(),
        templates: Vec::new(),
        x87_fenced: o.sse && !seed.is_multiple_of(8),
    };
    let nh = g.rng.below(MAX_HELPERS as u64 + 1) as usize;
    // helpers last to first, each seeing the summaries of those it may call (placeholders
    // with an unpayable cost before them)
    g.funcs = vec![
        Func {
            name: String::new(),
            flags_in: false,
            args: 0,
            callee_pops: false,
            exit_u: ALL,
            cost: u32::MAX / 4,
            smc_targets: Vec::new(),
        };
        nh
    ];
    let mut texts = vec![String::new(); nh];
    for idx in (0..nh).rev() {
        let (t, f) = g.helper(idx);
        texts[idx] = t;
        g.funcs[idx] = f;
    }
    // guest-JIT templates (with the generator's fault sites and SMC items off)
    let mut templates = Vec::new();
    if o.smc {
        g.o.fault_rate = 0;
        g.o.smc = false;
        let saved = g.patch_imm.len();
        templates = (0..3).map(|k| g.template(k)).collect();
        g.patch_imm.truncate(saved);
        g.o = o;
    }
    // main, in a frame of 0x80 bytes; every flag is defined at the start
    g.cur = usize::MAX;
    g.out.clear();
    g.u = 0;
    g.smc_targets.clear();
    let (sp, bp) = (g.sp(), g.bp());
    g.emit(&format!("push {bp}"));
    g.emit(&format!("mov {sp},{bp}"));
    g.emit(&format!("sub $0x80,{sp}"));
    g.frame = Some(0x80);
    let mut cost = 0;
    while cost < o.budget / 2 {
        cost += g.block(o.budget - cost, 0).max(10);
    }
    g.emit("leave");
    g.frame = None;
    let end_undef = g.u;
    g.emit("jmp Lend");
    let mut src = String::new();
    if o.bits32 {
        src.push_str(".code32\n");
    }
    src.push_str("_p:\nLstart:\n");
    src.push_str(&g.out);
    for t in texts.iter().chain(&templates) {
        src.push_str(t);
    }
    src.push_str(".p2align 4\nLpool:\n");
    for _ in 0..8 {
        let _ = writeln!(src, ".quad {:#x}", g.rng.u64());
    }
    // the label offsets the harness needs, as a table at the end of the code (never run): a
    // Mach-O assembler emits relocations for references across a non-temporary symbol, so the
    // code holds none between _p and _e
    for &(id, ..) in &g.sites {
        let _ = writeln!(src, ".long Ls{id}-Lstart, Lr{id}-Lstart");
    }
    for &l in &g.patch_imm {
        let _ = writeln!(src, ".long Lm{l}-Lstart");
    }
    for &j in &g.patch_cond {
        let _ = writeln!(src, ".long Lj{j}-Lstart");
    }
    src.push_str("Lend:\n_e:\n");
    let obj = testkit::assemble(&src).unwrap_or_else(|e| panic!("seed {seed}: {e}\n{src}"));
    let (p, e) = (obj.sym("p"), obj.sym("e"));
    let code = obj.text[p..e].to_vec();
    let n = 2 * g.sites.len() + g.patch_imm.len() + g.patch_cond.len();
    let mut tab = code[code.len() - 4 * n..]
        .chunks(4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
    let mut next = || tab.next().unwrap_or_default();
    let sites = g
        .sites
        .iter()
        .map(|&(_, what, undef)| Site {
            at: next(),
            resume: next(),
            undef,
            what,
        })
        .collect();
    let mut patches: Vec<Patch> = g
        .patch_imm
        .iter()
        .map(|_| Patch::Imm32(next() + 1))
        .collect();
    for _ in &g.patch_cond {
        let at = next();
        patches.push(Patch::Cond(if code[at] == 0x0f { at + 1 } else { at }));
    }
    // the start state
    let mut rng = Rng(seed ^ 0x5bd1_e995_0000_0001);
    let mut data = vec![0u8; DATA_LEN];
    for b in data.chunks_mut(8) {
        b.copy_from_slice(&rng.u64().to_le_bytes()[..b.len()]);
    }
    // float operands: ordinary values mostly, special ones and random bits sometimes
    for k in 0..(0x800 / 8) {
        let v: f64 = match rng.below(10) {
            0 => f64::from_bits(rng.u64()),
            1 => *rng.pick(&[0.0, -0.0, f64::INFINITY, f64::NAN, 1e-310, -1.5, 2.0e300]),
            _ => (rng.u64() % 2_000_000) as f64 / 1000.0 - 1000.0,
        };
        let off = FLT_AREA as usize + 8 * k;
        data[off..off + 8].copy_from_slice(&v.to_bits().to_le_bytes());
    }
    let mut gpr = [0u64; 16];
    for r in gpr.iter_mut() {
        *r = match rng.below(4) {
            0 => rng.below(256),
            1 => rng.u64() as u32 as u64,
            _ => rng.u64(),
        };
    }
    let mut xmm = [[0u64; 2]; 16];
    let mut ymmh = [[0u64; 2]; 16];
    for k in 0..16 {
        xmm[k] = [rng.u64(), rng.u64()];
        ymmh[k] = [rng.u64(), rng.u64()];
        if rng.below(2) == 0 {
            // ordinary floats in the low lanes
            let mut f = || (rng.below(20000) as f32 / 100.0 - 100.0).to_bits() as u64;
            xmm[k][0] = f() | f() << 32;
        }
    }
    let rflags = 0x202 | (rng.u64() & ALL);
    Program {
        seed,
        bits32: o.bits32,
        family: o.family,
        src,
        code,
        sites,
        end_undef,
        patches,
        data,
        gpr,
        rflags,
        xmm,
        ymmh,
        x87_fenced: g.x87_fenced,
    }
}
