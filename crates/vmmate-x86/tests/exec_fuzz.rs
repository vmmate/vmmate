//! Differential execution fuzz: random short x86-64 sequences
//! over a random register/flag/MXCSR/x87/YMM/memory state, run under Rosetta (the oracle, tests
//! only) and in the emulator (interpreter, JIT, JIT with exact DE);
//! the full final state must match.
//!
//! Complements tests/random.rs (plain ALU/SSE streams over random bits) with the classes it does
//! not reach: BMI1/BMI2/LZCNT/POPCNT/MOVBE/CRC32, BT*/BSF/BSR/MUL/DIV, shifts and rotates by
//! 0/1/size/large counts at every size (CL and imm8), REP string ops in both directions,
//! LOCK forms and CMPXCHG8B/16B, SSE/SSE4.1 float ops over special values (NaN payloads, SNaNs,
//! denormals, infinities) under random MXCSR rounding/FTZ/DAZ, SSE integer, AVX/AVX2/FMA/F16C
//! on full YMM state, and x87 (stack ops, conversions, compares, FCMOV/FCOMI, control/status
//! words, FNSTENV/FLDENV and FNSAVE/FRSTOR in the 32- and 16-bit image formats).
//!
//! Extra state goes through the data area (both sides compare it byte for byte): the prologue
//! loads YMM0-15 and the x87 stack from it, the epilogue stores YMM0-15 and an FNSAVE image.
//! Flags Intel leaves undefined are tracked per item and masked at the end (as random.rs).
//! Bytes the emulator does not model (FIP/FCS/FOP/FDP/FDS in environment images) are masked.
//!
//! Knobs: `VMMATE_X86_XFUZZ=<cases>` (default 2000), `VMMATE_X86_XFUZZ_SEED=<n>`,
//! `VMMATE_X86_XFUZZ_CLASSES=alu,shift,...` (default all), `VMMATE_X86_XFUZZ_OUT=<file>`
//! (append mismatch reports, keep going), `VMMATE_X86_XFUZZ_MIN=1` (minimise each mismatch),
//! `VMMATE_X86_XFUZZ_MODES=interp,jit,jit-exact-de` (the emulator modes compared, default all),
//! `VMMATE_X86_XFUZZ_MXCSR=full` (random MXCSR rounding control, FTZ and DAZ; default: the
//! controls at their defaults).
//!
//! Oracle exceptions (Rosetta deviates from x86; the generator keeps clear of them or masks the
//! affected state, each documented where it is applied): ADX (ADCX/ADOX) is #UD under Rosetta;
//! CMPXCHG's non-ZF flags, 32-bit CMPXCHG's RAX zero-extension and MUL-then-CMPXCHG;
//! PTEST/VPTEST AF/PF/SF/OF; VPSLLVQ/VPSRLVQ counts with a nonzero high dword; HSUB/ADDSUB NaN
//! sign; RCPPS/RSQRTPS precision; segment bases (not comparable with the host's), so
//! FS/GS forms are not run against the oracle.

use std::collections::HashMap;
use vmmate_x86::Mode;
use vmmate_x86::jit::Config;
use vmmate_x86::state::fl;
use vmmate_x86::testkit::{self, Case, Oracle, Rng, Snap};

const C: u64 = fl::CF;
const P: u64 = fl::PF;
const A: u64 = fl::AF;
const Z: u64 = fl::ZF;
const S: u64 = fl::SF;
const O: u64 = fl::OF;
const ALL: u64 = C | P | A | Z | S | O;

const DATA_LEN: usize = 4096;
// data layout (RBX = data)
const SCRATCH: i64 = 0x000; // 0x000-0x3ff memory operands
const STR: i64 = 0x400; // 0x400-0x7ff string ops
const YMM: i64 = 0x800; // 0x800-0x9ff YMM0-15 in/out
const FSAVE_OUT: i64 = 0xa00; // final FNSAVE image (108 bytes)
const MXCSR_OUT: i64 = 0xa70; // 4 STMXCSR slots
const ENV32: i64 = 0xa80; // FNSTENV/FLDENV 28-byte image
const SAVE32: i64 = 0xac0; // FNSAVE/FRSTOR scratch, 108 bytes (to 0xb2c)
const X87_IN: i64 = 0xb90; // 8 x m64 initial stack values (to 0xbd0)
const CW_IN: i64 = 0xbd0; // 4 control words (u16 at +0, +4, +8, +12)
const BCD: i64 = 0xbe0; // 2 valid packed-BCD m80 operands (FBLD of invalid digits is undefined)
const FXSAVE: i64 = 0xc00; // 512-byte FXSAVE scratch (to 0xe00 is stack; image is 0xc00-0xdff)

/// Writable scratch registers (RBX/RBP are memory bases, RSP the stack, RSI/RDI string ops).
const REGS: [&str; 11] = [
    "ax", "cx", "dx", "8", "9", "10", "11", "12", "13", "14", "15",
];

fn reg(name: &str, size: u8) -> String {
    let numbered = name.chars().all(|c| c.is_ascii_digit());
    match (numbered, size) {
        (true, 8) => format!("%r{name}"),
        (true, 4) => format!("%r{name}d"),
        (true, 2) => format!("%r{name}w"),
        (true, _) => format!("%r{name}b"),
        (false, 8) => format!("%r{name}"),
        (false, 4) => format!("%e{name}"),
        (false, 2) => format!("%{name}"),
        (false, _) => format!("%{}l", &name[..1]),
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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cls {
    Alu,
    Shift,
    Bmi,
    Str,
    Lock,
    SseF,
    SseI,
    Avx,
    X87,
    Env,
}
const CLASSES: [(Cls, &str); 10] = [
    (Cls::Alu, "alu"),
    (Cls::Shift, "shift"),
    (Cls::Bmi, "bmi"),
    (Cls::Str, "str"),
    (Cls::Lock, "lock"),
    (Cls::SseF, "ssef"),
    (Cls::SseI, "ssei"),
    (Cls::Avx, "avx"),
    (Cls::X87, "x87"),
    (Cls::Env, "env"),
];

/// One generated unit (kept or dropped whole when minimising).
#[derive(Clone, Debug)]
struct Item {
    text: String,
    read: u64,
    def: u64,
    undef: u64,
    /// data bytes (offset, len) whose final value is not compared
    mask: Vec<(usize, usize)>,
}

fn it(text: String, read: u64, def: u64, undef: u64) -> Item {
    Item {
        text,
        read,
        def,
        undef,
        mask: Vec::new(),
    }
}

struct Gen<'a> {
    rng: &'a mut Rng,
    items: Vec<Item>,
    undef: u64,
    /// x87 stack depth as generated
    depth: u32,
    x87: bool,
    avx: bool,
}

impl Gen<'_> {
    fn b(&mut self, n: u64) -> u64 {
        self.rng.below(n)
    }
    fn pick<T: Copy>(&mut self, v: &[T]) -> T {
        *self.rng.pick(v)
    }
    fn r(&mut self, size: u8) -> String {
        let n = self.pick(&REGS);
        reg(n, size)
    }
    /// A register other than RAX/RDX (and other than `not`).
    fn r_not(&mut self, size: u8, not: &[&str]) -> String {
        loop {
            let n = self.pick(&REGS);
            if !not.contains(&n) {
                return reg(n, size);
            }
        }
    }
    fn x(&mut self) -> String {
        format!("%xmm{}", self.b(16))
    }
    fn y(&mut self) -> String {
        format!("%ymm{}", self.b(16))
    }
    /// `disp(%rbx)` in the scratch area, aligned to `align`, `len` bytes in range.
    fn m(&mut self, align: i64, len: i64) -> String {
        if self.b(5) == 0 {
            // RBP area (0xe00-0xfff): rbp = data + 0xf00
            let d = (-0x100 + self.b((0x200 - len) as u64) as i64) & !(align - 1);
            return format!("{d}(%rbp)");
        }
        let d = (SCRATCH + self.b((0x400 - len) as u64) as i64) & !(align - 1);
        format!("{d}(%rbx)")
    }
    fn imm(&mut self, size: u8) -> i64 {
        let v = self.rng.u64() as i64;
        match size {
            1 => v as i8 as i64,
            2 => v as i16 as i64,
            _ => {
                if self.b(3) == 0 {
                    v as i8 as i64
                } else {
                    v as i32 as i64
                }
            }
        }
    }

    fn push(&mut self, i: Item) -> bool {
        if i.read & self.undef != 0 {
            return false;
        }
        self.undef = (self.undef & !(i.def | i.undef)) | i.undef;
        self.items.push(i);
        true
    }
    fn e(&mut self, text: String, read: u64, def: u64, undef: u64) -> bool {
        self.push(it(text, read, def, undef))
    }

    fn one(&mut self, c: Cls) -> bool {
        match c {
            Cls::Alu => self.alu(),
            Cls::Shift => self.shift(),
            Cls::Bmi => self.bmi(),
            Cls::Str => self.string(),
            Cls::Lock => self.lock(),
            Cls::SseF => self.ssef(),
            Cls::SseI => self.ssei(),
            Cls::Avx => self.avx(),
            Cls::X87 => self.fpu(),
            Cls::Env => self.env(),
        }
    }

    fn alu(&mut self) -> bool {
        let s = self.pick(&[1u8, 2, 4, 8, 8, 4]);
        let f = sfx(s);
        match self.b(16) {
            0 => {
                let s = self.pick(&[2u8, 4, 8]);
                let op = self.pick(&["bsf", "bsr"]);
                let src = if self.b(4) == 0 {
                    self.m(1, s as i64)
                } else {
                    self.r(s)
                };
                let d = self.r(s);
                self.e(format!("{op}{} {src},{d}", sfx(s)), 0, Z, ALL & !Z)
            }
            1 => {
                let s = self.pick(&[2u8, 4, 8]);
                let op = self.pick(&["lzcnt", "tzcnt", "popcnt"]);
                let src = if self.b(4) == 0 {
                    self.m(1, s as i64)
                } else {
                    self.r(s)
                };
                let d = self.r(s);
                let (def, undef) = if op == "popcnt" {
                    (ALL, 0)
                } else {
                    (C | Z, O | S | A | P)
                };
                self.e(format!("{op}{} {src},{d}", sfx(s)), 0, def, undef)
            }
            2 | 3 => {
                let s = self.pick(&[2u8, 4, 8]);
                let op = self.pick(&["bt", "bts", "btr", "btc"]);
                let f = sfx(s);
                match self.b(4) {
                    0 => {
                        let i = self.b(256);
                        let d = self.r(s);
                        self.e(format!("{op}{f} ${i},{d}"), 0, C, O | S | A | P)
                    }
                    1 => {
                        let i = self.b(256);
                        let m = self.m(1, 8);
                        self.e(format!("{op}{f} ${i},{m}"), 0, C, O | S | A | P)
                    }
                    2 => {
                        let a = self.r(s);
                        let d = self.r(s);
                        self.e(format!("{op}{f} {a},{d}"), 0, C, O | S | A | P)
                    }
                    _ => {
                        // bit offset in a register addresses memory relative to the operand:
                        // keep it within 0..127 bits (the AND's flags are overwritten)
                        let o = self.r_not(s, &[]);
                        let m = (SCRATCH + 0x100 + self.b(0x100) as i64) & !1;
                        let t = format!("and{f} $0x7f,{o}; {op}{f} {o},{m}(%rbx)");
                        self.e(t, 0, C, O | S | A | P)
                    }
                }
            }
            4 => {
                let op = self.pick(&["mul", "imul"]);
                let src = if self.b(3) == 0 {
                    self.m(1, s as i64)
                } else {
                    self.r(s)
                };
                self.e(format!("{op}{f} {src}"), 0, C | O, S | Z | A | P)
            }
            5 => {
                let op = self.pick(&["div", "idiv"]);
                let raw = self.b(16) == 0;
                let d = self.r_not(s, &["ax", "dx"]);
                let pre = if raw {
                    String::new()
                } else {
                    let ext = match (op, s) {
                        ("div", 1) => "movzbl %al,%eax".to_string(),
                        ("idiv", 1) => "cbw".to_string(),
                        ("div", _) => "xor %edx,%edx".to_string(),
                        (_, 2) => "cwd".to_string(),
                        (_, 4) => "cdq".to_string(),
                        _ => "cqo".to_string(),
                    };
                    format!("{ext}; or{f} $1,{d}; ")
                };
                // an IDIV of MIN by -1 still raises #DE (compared as a fault)
                self.e(format!("{pre}{op}{f} {d}"), 0, 0, ALL)
            }
            6 => {
                let (s1, s2) = self.pick(&[(1u8, 4u8), (2, 4), (4, 4), (1, 8), (8, 8)]);
                let src = if self.b(3) == 0 {
                    self.m(1, s1 as i64)
                } else {
                    self.r(s1)
                };
                let d = self.r(s2);
                self.e(format!("crc32{} {src},{d}", sfx(s1)), 0, 0, 0)
            }
            7 => {
                let s = self.pick(&[2u8, 4, 8]);
                let m = self.m(1, s as i64);
                let r = self.r(s);
                let t = if self.b(2) == 0 {
                    format!("movbe{} {m},{r}", sfx(s))
                } else {
                    format!("movbe{} {r},{m}", sfx(s))
                };
                self.e(t, 0, 0, 0)
            }
            8 => {
                let s = self.pick(&[2u8, 4, 8]);
                let a = self.r(s);
                let d = self.r(s);
                let i = self.imm(s);
                self.e(
                    format!("imul{} ${i},{a},{d}", sfx(s)),
                    0,
                    C | O,
                    S | Z | A | P,
                )
            }
            9 => {
                // address-size and operand-size override LEA
                let ds = self.pick(&[2u8, 4, 8]);
                let asz = self.pick(&[4u8, 8]);
                let b = self.r(asz);
                let ix = self.r(asz);
                let sc = self.pick(&[1, 2, 4, 8]);
                let d = self.imm(4);
                let dst = self.r(ds);
                self.e(format!("lea{} {d}({b},{ix},{sc}),{dst}", sfx(ds)), 0, 0, 0)
            }
            10 => {
                let cc = self.pick(&[
                    ("o", O),
                    ("b", C),
                    ("e", Z),
                    ("be", C | Z),
                    ("s", S),
                    ("p", P),
                    ("l", S | O),
                    ("le", S | O | Z),
                    ("ae", C),
                    ("g", S | O | Z),
                ]);
                let s = self.pick(&[2u8, 4, 8]);
                let a = self.r(s);
                let d = self.r(s);
                if self.b(2) == 0 {
                    self.e(format!("cmov{} {a},{d}", cc.0), cc.1, 0, 0)
                } else {
                    let d = self.r(1);
                    self.e(format!("set{} {d}", cc.0), cc.1, 0, 0)
                }
            }
            11 => {
                let op = self.pick(&[
                    "add", "sub", "adc", "sbb", "and", "or", "xor", "cmp", "test",
                ]);
                let (read, def, undef) = match op {
                    "adc" | "sbb" => (C, ALL, 0),
                    "and" | "or" | "xor" | "test" => (0, ALL & !A, A),
                    _ => (0, ALL, 0),
                };
                let a = if self.b(2) == 0 {
                    format!("${}", self.imm(s))
                } else {
                    self.r(s)
                };
                let d = if self.b(2) == 0 && op != "test" {
                    self.m(1, s as i64)
                } else {
                    self.r(s)
                };
                self.e(format!("{op}{f} {a},{d}"), read, def, undef)
            }
            12 => {
                let op = self.pick(&["neg", "not", "inc", "dec"]);
                let d = if self.b(3) == 0 {
                    self.m(1, s as i64)
                } else {
                    self.r(s)
                };
                let (def, undef) = match op {
                    "neg" => (ALL, 0),
                    "not" => (0, 0),
                    _ => (ALL & !C, 0),
                };
                self.e(format!("{op}{f} {d}"), 0, def, undef)
            }
            13 => {
                let a = self.r(s);
                let d = self.r(s);
                self.e(format!("xadd{f} {a},{d}"), 0, ALL, 0)
            }
            14 => {
                let op = self.pick(&["stc", "clc", "cmc"]);
                let read = if op == "cmc" { C } else { 0 };
                self.e(op.into(), read, C, 0)
            }
            _ => {
                let t = self.pick(&["cbw", "cwde", "cdqe", "cwd", "cdq", "cqo"]);
                let s = self.pick(&[4u8, 8]);
                let b = self.r(s);
                if self.b(2) == 0 {
                    self.e(t.into(), 0, 0, 0)
                } else {
                    self.e(format!("bswap {b}"), 0, 0, 0)
                }
            }
        }
    }

    fn shift(&mut self) -> bool {
        let s = self.pick(&[1u8, 2, 4, 8]);
        let bits = s as u64 * 8;
        let op = self.pick(&[
            "shl", "shr", "sar", "rol", "ror", "rcl", "rcr", "shld", "shrd",
        ]);
        let dbl = op == "shld" || op == "shrd";
        let s = if dbl && s == 1 {
            self.pick(&[2u8, 4, 8])
        } else {
            s
        };
        let bits = if dbl { s as u64 * 8 } else { bits };
        let c = match self.b(4) {
            0 => self.b(256),
            _ => self.pick(&[
                0u64,
                1,
                2,
                7,
                8,
                9,
                15,
                16,
                17,
                31,
                32,
                33,
                63,
                64,
                65,
                255,
                bits - 1,
                bits,
                bits + 1,
            ]),
        };
        let mask = if s == 8 { 63 } else { 31 };
        let m = c & mask;
        let via_cl = self.b(2) == 0;
        let d = if self.b(4) == 0 {
            self.m(1, s as i64)
        } else if via_cl {
            self.r_not(s, &["cx"])
        } else {
            self.r(s)
        };
        let f = sfx(s);
        let cnt = if via_cl {
            "%cl".to_string()
        } else {
            format!("${c}")
        };
        let pre = if via_cl {
            format!("movb ${c},%cl; ")
        } else {
            String::new()
        };
        if m == 0 {
            // count 0: no flag is touched
            let t = if dbl {
                let src = self.r(s);
                format!("{pre}{op}{f} {cnt},{src},{d}")
            } else {
                format!("{pre}{op}{f} {cnt},{d}")
            };
            return self.e(t, 0, 0, 0);
        }
        let of = if m == 1 { O } else { 0 };
        let ofu = if m == 1 { 0 } else { O };
        let (read, def, undef) = match op {
            "shl" | "shr" => {
                // SDM: CF undefined when the count is at least the operand size
                let cf = if m < bits { C } else { 0 };
                (0, S | Z | P | cf | of, A | ofu | (C & !cf))
            }
            "sar" => (0, S | Z | P | C | of, A | ofu),
            "rol" | "ror" => (0, C | of, ofu),
            "rcl" | "rcr" => (C, C | of, ofu),
            _ => {
                if s == 2 && m > 16 {
                    // 16-bit SHLD/SHRD by more than 16: result and flags undefined
                    return false;
                }
                (0, S | Z | P | C | of, A | ofu)
            }
        };
        let t = if dbl {
            let src = if via_cl {
                self.r_not(s, &["cx"])
            } else {
                self.r(s)
            };
            format!("{pre}{op}{f} {cnt},{src},{d}")
        } else {
            format!("{pre}{op}{f} {cnt},{d}")
        };
        self.e(t, read, def, undef)
    }

    fn bmi(&mut self) -> bool {
        let s = self.pick(&[4u8, 8]);
        let f = sfx(s);
        let a = self.r(s);
        let b = self.r(s);
        let d = self.r(s);
        let src = if self.b(4) == 0 {
            self.m(1, s as i64)
        } else {
            self.r(s)
        };
        let _ = f;
        match self.b(12) {
            0 => self.e(format!("andn {src},{a},{d}"), 0, S | Z | C | O, A | P),
            1 => self.e(format!("bextr {a},{src},{d}"), 0, Z | C | O, S | A | P),
            2 => {
                let op = self.pick(&["blsi", "blsmsk", "blsr"]);
                self.e(format!("{op} {src},{d}"), 0, S | Z | C | O, A | P)
            }
            3 => self.e(format!("bzhi {a},{src},{d}"), 0, S | Z | C | O, A | P),
            4 => {
                let op = self.pick(&["pdep", "pext"]);
                self.e(format!("{op} {src},{a},{d}"), 0, 0, 0)
            }
            5 => {
                // MULX hi, lo, src (RDX implicit); hi == lo keeps the high half. Not after a
                // one-operand MUL or a DIV/IDIV anywhere earlier in the snippet: Rosetta's
                // MULX result is wrong there (`cdq; idivl %r14d; mulx %ecx,%r12d,%r15d` gave
                // 0 for 0x39c8dacb * 0xffffffff; also with other instructions between, and
                // after MULQ; similarly for MUL then CMPXCHG)
                if self
                    .items
                    .iter()
                    .any(|i| i.text.contains("div") || i.text.contains("mul"))
                {
                    return false;
                }
                let src = if src.contains('(') { src } else { self.r(s) };
                self.e(format!("mulx {src},{a},{b}"), 0, 0, 0)
            }
            6 => {
                let i = self.b(256);
                self.e(format!("rorx ${i},{src},{d}"), 0, 0, 0)
            }
            7 | 8 => {
                let op = self.pick(&["sarx", "shlx", "shrx"]);
                self.e(format!("{op} {a},{src},{d}"), 0, 0, 0)
            }
            9 => {
                let op = self.pick(&["lzcnt", "tzcnt"]);
                self.e(format!("{op} {src},{d}"), 0, C | Z, O | S | A | P)
            }
            10 => self.e(format!("popcnt {src},{d}"), 0, ALL, 0),
            _ => {
                let i = self.imm(s);
                self.e(format!("add ${i},{d}"), 0, ALL, 0)
            }
        }
    }

    fn string(&mut self) -> bool {
        let s = self.pick(&[1u8, 2, 4, 8]);
        let f = sfx(s);
        let op = self.pick(&["movs", "stos", "lods", "cmps", "scas", "movs", "stos"]);
        let cmp = op == "cmps" || op == "scas";
        let rep = match (cmp, self.b(4)) {
            (_, 0) => "",
            (false, _) => "rep ",
            (true, 1) => "repe ",
            (true, 2) => "repne ",
            (true, _) => "rep ",
        };
        let n = if rep.is_empty() {
            1
        } else {
            self.pick(&[0u64, 1, 2, 3, 7, 8, 15, 16, 17, 24, 31, 32])
        };
        let df = self.b(3) == 0;
        let span = n as i64 * s as i64;
        // rsi/rdi: forward from the low part, backward from the high part of the area
        let (x, y) = if df {
            let x = STR + 0x200 + self.b(0x100) as i64;
            let y = if op == "movs" && self.b(3) == 0 {
                x + self.b(17) as i64 - 8
            } else {
                STR + 0x300 + self.b(0xf0) as i64
            };
            (x, y)
        } else {
            let x = STR + self.b(0x100) as i64;
            let y = if op == "movs" && self.b(3) == 0 {
                x + self.b(17) as i64 - 8
            } else {
                STR + 0x100 + self.b(0x100) as i64
            };
            (x, y)
        };
        let _ = span;
        let mut t = String::new();
        if df {
            t += "std; ";
        }
        t += &format!("lea {x}(%rbx),%rsi; lea {y}(%rbx),%rdi; ");
        if !rep.is_empty() {
            t += &format!("mov ${n},%ecx; ");
        }
        t += &format!("{rep}{op}{f}");
        if df {
            t += "; cld";
        }
        let def = if cmp && n > 0 { ALL } else { 0 };
        self.e(t, 0, def, 0)
    }

    fn lock(&mut self) -> bool {
        let s = self.pick(&[1u8, 2, 4, 8]);
        let f = sfx(s);
        // aligned, or misaligned inside one 16-byte block: Rosetta loses the store of a
        // successful CMPXCHGW whose operand crosses a 16-byte boundary (here also
        // outside loops, e.g. `movw 367(%rbx),%ax; lock cmpxchgw %r9w,367(%rbx)`)
        let line = (SCRATCH + 64 * self.b(15) as i64) as u64;
        let off = if self.b(3) == 0 {
            16 * self.b(4) + self.b(17 - s as u64)
        } else {
            self.b(64 / s as u64) * s as u64
        };
        let m = format!("{}(%rbx)", line + off);
        match self.b(10) {
            0 | 1 => {
                // CMPXCHG: ZF only (Rosetta's other flags are wrong), no 32-bit form
                // (Rosetta zero-extends RAX on success), no RAX/RDX source (MUL deviation)
                if s == 4 {
                    return false;
                }
                let src = self.r_not(s, &["ax", "dx"]);
                let pre = if self.b(2) == 0 {
                    format!("mov{f} {m},{}; ", reg("ax", s))
                } else {
                    String::new()
                };
                let lk = if self.b(4) == 0 { "" } else { "lock " };
                self.e(format!("{pre}{lk}cmpxchg{f} {src},{m}"), 0, Z, ALL & !Z)
            }
            2 => {
                let wide = self.b(2) == 0;
                let (al, nm) = if wide {
                    (16, "cmpxchg16b")
                } else {
                    (8, "cmpxchg8b")
                };
                let o = (SCRATCH + self.b(0x3e0) as i64) & !(al - 1);
                let pre = if self.b(2) == 0 {
                    if wide {
                        format!("mov {o}(%rbx),%rax; mov {}(%rbx),%rdx; ", o + 8)
                    } else {
                        format!("mov {o}(%rbx),%eax; mov {}(%rbx),%edx; ", o + 4)
                    }
                } else {
                    String::new()
                };
                let lk = if self.b(4) == 0 { "" } else { "lock " };
                // ZF only: the other flags are unchanged by the SDM; keep them out of the
                // comparison until the oracle's behaviour is known
                self.e(format!("{pre}{lk}{nm} {o}(%rbx)"), 0, Z, ALL & !Z)
            }
            3 => {
                let r = self.r(s);
                self.e(format!("lock xadd{f} {r},{m}"), 0, ALL, 0)
            }
            4 => {
                let r = self.r(s);
                self.e(format!("xchg{f} {r},{m}"), 0, 0, 0)
            }
            5 | 6 => {
                let op = self.pick(&["add", "sub", "and", "or", "xor", "adc", "sbb"]);
                let (read, def, undef) = match op {
                    "adc" | "sbb" => (C, ALL, 0),
                    "and" | "or" | "xor" => (0, ALL & !A, A),
                    _ => (0, ALL, 0),
                };
                let a = if self.b(2) == 0 {
                    self.r(s)
                } else {
                    format!("${}", self.imm(s))
                };
                self.e(format!("lock {op}{f} {a},{m}"), read, def, undef)
            }
            7 => {
                let op = self.pick(&["inc", "dec", "neg", "not"]);
                let (def, undef) = match op {
                    "neg" => (ALL, 0),
                    "not" => (0, 0),
                    _ => (ALL & !C, 0),
                };
                self.e(format!("lock {op}{f} {m}"), 0, def, undef)
            }
            _ => {
                if s == 1 {
                    return false;
                }
                let op = self.pick(&["bts", "btr", "btc"]);
                let src = if self.b(2) == 0 {
                    format!("${}", self.b(s as u64 * 8))
                } else {
                    let r = self.r(s);
                    // register bit offsets reach far: keep within the line
                    return self.e(
                        format!("and{f} $0x1f,{r}; lock {op}{f} {r},{}(%rbx)", line & !7),
                        0,
                        C,
                        O | S | A | P,
                    );
                };
                self.e(format!("lock {op}{f} {src},{m}"), 0, C, O | S | A | P)
            }
        }
    }

    fn ssef(&mut self) -> bool {
        let x = self.x();
        let y = self.x();
        let mem16 = self.b(4) == 0;
        let src = if mem16 { self.m(16, 16) } else { y.clone() };
        match self.b(14) {
            0 | 1 => {
                let op = self.pick(&[
                    "addps", "subps", "mulps", "divps", "minps", "maxps", "sqrtps", "addpd",
                    "subpd", "mulpd", "divpd", "minpd", "maxpd", "sqrtpd", "haddps", "haddpd",
                    "andnps", "orpd",
                ]);
                self.e(format!("{op} {src},{x}"), 0, 0, 0)
            }
            2 | 3 => {
                let op = self.pick(&[
                    "addss", "subss", "mulss", "divss", "minss", "maxss", "sqrtss", "addsd",
                    "subsd", "mulsd", "divsd", "minsd", "maxsd", "sqrtsd",
                ]);
                let w = if op.ends_with("ss") { 4 } else { 8 };
                let src = if mem16 { self.m(1, w) } else { y };
                self.e(format!("{op} {src},{x}"), 0, 0, 0)
            }
            4 => {
                let op = self.pick(&["cmpps", "cmppd", "cmpss", "cmpsd"]);
                let i = self.b(8);
                self.e(format!("{op} ${i},{y},{x}"), 0, 0, 0)
            }
            5 => {
                let op = self.pick(&["comiss", "ucomiss", "comisd", "ucomisd"]);
                self.e(format!("{op} {y},{x}"), 0, ALL, 0)
            }
            6 => {
                let op = self.pick(&[
                    "cvtdq2ps",
                    "cvtps2dq",
                    "cvttps2dq",
                    "cvtpd2dq",
                    "cvttpd2dq",
                    "cvtpd2ps",
                    "cvtdq2pd",
                    "cvtps2pd",
                    "cvtss2sd",
                    "cvtsd2ss",
                ]);
                self.e(format!("{op} {y},{x}"), 0, 0, 0)
            }
            7 => {
                let s = self.pick(&[4u8, 8]);
                let r = self.r(s);
                let op = self.pick(&["cvttsd2si", "cvtsd2si", "cvttss2si", "cvtss2si"]);
                self.e(format!("{op} {y},{r}"), 0, 0, 0)
            }
            8 => {
                let s = self.pick(&[4u8, 8]);
                let r = self.r(s);
                let op = self.pick(&["cvtsi2sd", "cvtsi2ss"]);
                self.e(format!("{op}{} {r},{x}", sfx(s)), 0, 0, 0)
            }
            9 => {
                let op = self.pick(&["roundps", "roundpd", "roundss", "roundsd"]);
                let i = self.b(16);
                self.e(format!("{op} ${i},{src},{x}"), 0, 0, 0)
            }
            10 => {
                let op = self.pick(&[
                    "dpps", "dppd", "blendps", "blendpd", "insertps", "shufps", "shufpd",
                ]);
                let i = self.b(256);
                self.e(format!("{op} ${i},{src},{x}"), 0, 0, 0)
            }
            11 => {
                let r = self.r(4);
                let op = self.pick(&["movmskps", "movmskpd"]);
                if self.b(2) == 0 {
                    let i = self.b(4);
                    let r2 = self.r(4);
                    self.e(format!("extractps ${i},{y},{r2}"), 0, 0, 0)
                } else {
                    self.e(format!("{op} {y},{r}"), 0, 0, 0)
                }
            }
            12 => {
                // MXCSR round trip mid-snippet (and a new rounding mode from a stored one)
                let o = SCRATCH + (self.b(0x100) as i64) * 4;
                let o = format!("{o}(%rbx)");
                if self.b(2) == 0 {
                    // DE is not tracked by the JIT without exact_de: masked in that mode; in
                    // slots no other item reads (a register loaded from it would carry DE)
                    let s = MXCSR_OUT + 4 * self.b(4) as i64;
                    let mut i = it(format!("stmxcsr {s}(%rbx)"), 0, 0, 0);
                    i.mask.push((s as usize, IMG_DE));
                    self.push(i)
                } else {
                    let v = ue_pe(0x1f80 | mxcsr_ctl(self.rng) | self.b(64));
                    self.e(format!("movl ${v},{o}; ldmxcsr {o}"), 0, 0, 0)
                }
            }
            _ => {
                let op = self.pick(&[
                    "movsldup", "movshdup", "movddup", "unpcklps", "unpckhpd", "blendvps",
                    "blendvpd",
                ]);
                if op.starts_with("blendv") {
                    self.e(format!("{op} %xmm0,{src},{x}"), 0, 0, 0)
                } else {
                    self.e(format!("{op} {src},{x}"), 0, 0, 0)
                }
            }
        }
    }

    fn ssei(&mut self) -> bool {
        let x = self.x();
        let y = self.x();
        let src = if self.b(4) == 0 {
            self.m(16, 16)
        } else {
            y.clone()
        };
        match self.b(10) {
            0..=2 => {
                let op = self.pick(&[
                    "pmulld",
                    "pmuldq",
                    "pminsd",
                    "pmaxsd",
                    "pminud",
                    "pmaxud",
                    "pminsb",
                    "pmaxsb",
                    "pminuw",
                    "pmaxuw",
                    "pcmpeqq",
                    "pcmpgtq",
                    "packusdw",
                    "pshufb",
                    "pmaddubsw",
                    "pmulhrsw",
                    "phaddw",
                    "phsubsw",
                    "psignd",
                    "pabsb",
                    "psadbw",
                    "pmaddwd",
                    "pmuludq",
                    "pmulhuw",
                    "pavgw",
                    "packsswb",
                    "packuswb",
                    "psllw",
                    "psrad",
                    "psrlq",
                    "pcmpgtb",
                    "paddusw",
                    "psubsb",
                    "aesenc",
                    "aesenclast",
                    "aesdec",
                    "aesdeclast",
                    "aesimc",
                ]);
                self.e(format!("{op} {src},{x}"), 0, 0, 0)
            }
            3 => {
                let op = self.pick(&[
                    "pmovzxbw", "pmovzxbd", "pmovzxbq", "pmovzxwd", "pmovzxwq", "pmovzxdq",
                    "pmovsxbw", "pmovsxbd", "pmovsxbq", "pmovsxwd", "pmovsxwq", "pmovsxdq",
                ]);
                self.e(format!("{op} {y},{x}"), 0, 0, 0)
            }
            4 => {
                let op = self.pick(&[
                    "psllw", "pslld", "psllq", "psrlw", "psrld", "psrlq", "psraw", "psrad",
                    "pslldq", "psrldq",
                ]);
                let i = self.pick(&[
                    0u64, 1, 7, 8, 15, 16, 17, 31, 32, 33, 63, 64, 65, 127, 128, 255,
                ]);
                self.e(format!("{op} ${i},{x}"), 0, 0, 0)
            }
            5 => {
                let op = self.pick(&[
                    "palignr",
                    "pblendw",
                    "pshufd",
                    "pshuflw",
                    "pshufhw",
                    "mpsadbw",
                    "pclmulqdq",
                    "aeskeygenassist",
                ]);
                let i = self.b(256);
                self.e(format!("{op} ${i},{src},{x}"), 0, 0, 0)
            }
            6 => {
                // PTEST: ZF/CF only (Rosetta keeps AF/PF/SF/OF instead of clearing them)
                self.e(format!("ptest {src},{x}"), 0, Z | C, O | S | A | P)
            }
            7 => {
                let (op, s) =
                    self.pick(&[("pextrb", 4u8), ("pextrw", 4), ("pextrd", 4), ("pextrq", 8)]);
                let i = self.b(16);
                let r = self.r(s);
                if self.b(2) == 0 {
                    let ins = op.replace("ext", "ins");
                    let r = self.r(if s == 8 { 8 } else { 4 });
                    self.e(format!("{ins} ${i},{r},{x}"), 0, 0, 0)
                } else {
                    self.e(format!("{op} ${i},{y},{r}"), 0, 0, 0)
                }
            }
            8 => {
                let op = self.pick(&["pcmpistri", "pcmpistrm", "pcmpestri", "pcmpestrm"]);
                // PCMPESTRx read EDX too: the stale-RDX deviation of MULX (see bmi)
                if op.contains("estr")
                    && self
                        .items
                        .iter()
                        .any(|i| i.text.contains("div") || i.text.contains("mul"))
                {
                    return false;
                }
                let i = self.b(128);
                // ECX/XMM0 result, flags CF ZF SF OF defined, AF PF cleared
                self.e(format!("{op} ${i},{src},{x}"), 0, ALL, 0)
            }
            _ => {
                // (AES-NI and PCLMULQDQ are generated by the arms above)
                let op = self.pick(&["pmaddubsw", "pavgb", "psubusb", "pminuw"]);
                self.e(format!("{op} {src},{x}"), 0, 0, 0)
            }
        }
    }

    fn avx(&mut self) -> bool {
        self.avx = true;
        let w = self.b(3) != 0; // 256-bit
        let (a, b, d) = if w {
            (self.y(), self.y(), self.y())
        } else {
            (self.x(), self.x(), self.x())
        };
        let src = if self.b(4) == 0 {
            self.m(1, 32)
        } else {
            a.clone()
        };
        match self.b(16) {
            0..=2 => {
                let op = self.pick(&[
                    "vaddps",
                    "vsubpd",
                    "vmulps",
                    "vdivpd",
                    "vminps",
                    "vmaxpd",
                    "vandnps",
                    "vxorpd",
                    "vhaddps",
                    "vunpcklps",
                    "vunpckhpd",
                    "vpaddb",
                    "vpaddw",
                    "vpaddd",
                    "vpaddq",
                    "vpsubusb",
                    "vpaddsw",
                    "vpmullw",
                    "vpmulhw",
                    "vpmulld",
                    "vpmuludq",
                    "vpmaddwd",
                    "vpmaddubsw",
                    "vpsadbw",
                    "vpavgb",
                    "vpminub",
                    "vpmaxsd",
                    "vpcmpeqb",
                    "vpcmpgtq",
                    "vpacksswb",
                    "vpackusdw",
                    "vpunpcklbw",
                    "vpunpckhqdq",
                    "vpshufb",
                    "vpsignw",
                    "vphaddd",
                    "vpand",
                    "vpandn",
                    "vpor",
                    "vpxor",
                    "vpermilps",
                    "vpsrlw",
                    "vpslld",
                    "vpsraw",
                ]);
                let src = if op.starts_with("vps") && op.len() == 6 {
                    // shifts by an xmm count
                    format!("%xmm{}", self.b(16))
                } else {
                    src
                };
                self.e(format!("{op} {src},{b},{d}"), 0, 0, 0)
            }
            3 => {
                let op = self.pick(&[
                    "vsqrtps",
                    "vsqrtpd",
                    "vcvtdq2ps",
                    "vcvtps2dq",
                    "vcvttps2dq",
                    "vmovshdup",
                    "vmovddup",
                    "vpabsd",
                ]);
                self.e(format!("{op} {src},{d}"), 0, 0, 0)
            }
            4 => {
                let op = self.pick(&[
                    "vroundps", "vroundpd", "vblendps", "vpblendd", "vpalignr", "vdpps", "vshufps",
                    "vpblendw", "vmpsadbw",
                ]);
                let i = if op.starts_with("vround") {
                    self.b(16)
                } else {
                    self.b(256)
                };
                if op.starts_with("vround") {
                    self.e(format!("{op} ${i},{src},{d}"), 0, 0, 0)
                } else {
                    self.e(format!("{op} ${i},{src},{b},{d}"), 0, 0, 0)
                }
            }
            5 => {
                let y = self.y();
                let x = self.x();
                let d = self.y();
                match self.b(8) {
                    0 => {
                        let i = self.b(256);
                        let op = self.pick(&["vperm2i128", "vperm2f128"]);
                        self.e(
                            format!("{op} ${i},{y},{b},{d}").replace("%xmm", "%ymm"),
                            0,
                            0,
                            0,
                        )
                    }
                    1 => {
                        let i = self.b(256);
                        let op = self.pick(&["vpermq", "vpermpd", "vpshufd", "vpermilpd"]);
                        self.e(format!("{op} ${i},{y},{d}"), 0, 0, 0)
                    }
                    2 => {
                        let op = self.pick(&["vpermd", "vpermps"]);
                        let y2 = self.y();
                        self.e(format!("{op} {y},{y2},{d}"), 0, 0, 0)
                    }
                    3 => {
                        let i = self.b(2);
                        let op = self.pick(&["vinserti128", "vinsertf128"]);
                        self.e(format!("{op} ${i},{x},{y},{d}"), 0, 0, 0)
                    }
                    4 => {
                        let i = self.b(2);
                        let op = self.pick(&["vextracti128", "vextractf128"]);
                        let x2 = self.x();
                        self.e(format!("{op} ${i},{y},{x2}"), 0, 0, 0)
                    }
                    5 => {
                        let op = self.pick(&[
                            "vpbroadcastb",
                            "vpbroadcastw",
                            "vpbroadcastd",
                            "vpbroadcastq",
                            "vbroadcastss",
                            "vbroadcastsd",
                        ]);
                        self.e(format!("{op} {x},{d}"), 0, 0, 0)
                    }
                    6 => {
                        let op = self.pick(&[
                            "vpmovzxbd",
                            "vpmovsxwd",
                            "vpmovzxdq",
                            "vcvtps2pd",
                            "vcvtdq2pd",
                            "vcvtph2ps",
                        ]);
                        self.e(format!("{op} {x},{d}"), 0, 0, 0)
                    }
                    _ => {
                        let i = self.b(8);
                        let x2 = self.x();
                        if self.b(2) == 0 {
                            self.e(format!("vcvtps2ph ${i},{y},{x2}"), 0, 0, 0)
                        } else {
                            let op = self.pick(&["vcvtpd2ps", "vcvtpd2dq", "vcvttpd2dq"]);
                            self.e(format!("{op} {y},{x2}"), 0, 0, 0)
                        }
                    }
                }
            }
            6 | 7 => {
                let op = self.pick(&[
                    "vfmadd132",
                    "vfmadd213",
                    "vfmadd231",
                    "vfmsub132",
                    "vfmsub213",
                    "vfmsub231",
                    "vfnmadd132",
                    "vfnmadd213",
                    "vfnmadd231",
                    "vfnmsub132",
                    "vfnmsub231",
                    "vfmaddsub213",
                    "vfmsubadd231",
                ]);
                let t = if op.contains("addsub") || op.contains("subadd") {
                    self.pick(&["ps", "pd"])
                } else {
                    self.pick(&["ps", "pd", "ss", "sd"])
                };
                let scalar = t.starts_with('s');
                let (src, b, d) = if scalar && w {
                    (
                        src.replace("%ymm", "%xmm"),
                        b.replace("%ymm", "%xmm"),
                        d.replace("%ymm", "%xmm"),
                    )
                } else {
                    (src, b, d)
                };
                self.e(format!("{op}{t} {src},{b},{d}"), 0, 0, 0)
            }
            8 => {
                // variable shifts: qword counts below 2^32 (Rosetta takes the low dword)
                let op = self.pick(&["vpsllvd", "vpsrlvd", "vpsravd", "vpsllvq", "vpsrlvq"]);
                let pre = if op.ends_with('q') {
                    format!("vpsrlq $57,{a},{a}; ")
                } else {
                    String::new()
                };
                self.e(format!("{pre}{op} {a},{b},{d}"), 0, 0, 0)
            }
            9 => {
                // VPTEST/VTESTPS: ZF/CF only (Rosetta: AF/PF/SF/OF kept)
                let op = self.pick(&["vptest", "vtestps", "vtestpd"]);
                self.e(format!("{op} {a},{b}"), 0, Z | C, O | S | A | P)
            }
            10 => {
                let r = self.r(4);
                let op = self.pick(&["vpmovmskb", "vmovmskps", "vmovmskpd"]);
                self.e(format!("{op} {a},{r}"), 0, 0, 0)
            }
            11 => {
                let m = self.m(1, 32);
                let t = match self.b(4) {
                    0 => format!("vmovdqu {d},{m}"),
                    1 => format!("vmovups {m},{d}"),
                    2 => format!("vmaskmovps {m},{b},{d}"),
                    _ => format!("vmaskmovpd {d},{b},{m}"),
                };
                self.e(t, 0, 0, 0)
            }
            12 => {
                let op = self.pick(&["vblendvps", "vblendvpd", "vpblendvb"]);
                let c = if w { self.y() } else { self.x() };
                self.e(format!("{op} {c},{src},{b},{d}"), 0, 0, 0)
            }
            13 => {
                // gather: indices 0..127 dwords, distinct mask/index/destination
                let (mi, ii, di) = loop {
                    let (p, q, r) = (self.b(16), self.b(16), self.b(16));
                    if p != q && q != r && p != r {
                        break (p, q, r);
                    }
                };
                let k = if w { "ymm" } else { "xmm" };
                let op = self.pick(&["vpgatherdd", "vgatherdps"]);
                self.e(
                    format!(
                        "vpsrld $25,%{k}{ii},%{k}{ii}; {op} %{k}{mi},(%rbx,%{k}{ii},4),%{k}{di}"
                    ),
                    0,
                    0,
                    0,
                )
            }
            14 => {
                // (no VZEROALL: Rosetta's result differs after it:
                // `cvtsd2ss %xmm1,%xmm0; vzeroall; addss %xmm0,%xmm2` leaving 1.5 in xmm2, an
                // oracle exception; tests/avx.rs covers it)
                let op = "vzeroupper";
                if self.b(3) == 0 {
                    self.e(op.into(), 0, 0, 0)
                } else {
                    // legacy SSE after VEX keeps the upper half
                    let x1 = self.x();
                    let x2 = self.x();
                    self.e(format!("addps {x1},{x2}"), 0, 0, 0)
                }
            }
            _ => {
                let op = self.pick(&["vcmpps", "vcmppd"]);
                let i = self.b(32);
                self.e(format!("{op} ${i},{src},{b},{d}"), 0, 0, 0)
            }
        }
    }

    fn st(&mut self) -> u32 {
        if self.depth == 0 {
            0
        } else {
            self.b(self.depth as u64) as u32
        }
    }

    fn fx(&mut self, t: String, dd: i32) -> bool {
        self.depth = (self.depth as i32 + dd).clamp(0, 8) as u32;
        self.e(t, 0, 0, 0)
    }

    fn fpu(&mut self) -> bool {
        self.x87 = true;
        let d = self.depth;
        match self.b(20) {
            0..=2 if d < 8 => {
                let t = match self.b(6) {
                    0 => self
                        .pick(&[
                            "fld1", "fldz", "fldpi", "fldl2t", "fldl2e", "fldlg2", "fldln2",
                        ])
                        .to_string(),
                    1 => format!("flds {}", self.m(1, 4)),
                    2 => format!("fldl {}", self.m(1, 8)),
                    3 => format!("fldt {}", self.m(1, 10)),
                    4 => {
                        let op = self.pick(&["filds", "fildl", "fildll"]);
                        format!("{op} {}", self.m(1, 8))
                    }
                    _ => {
                        if d == 0 {
                            return false;
                        }
                        format!("fld %st({})", self.st())
                    }
                };
                self.fx(t, 1)
            }
            3 | 4 if d >= 1 => match self.b(5) {
                0 => {
                    let op = self.pick(&["fstps", "fstpl", "fstpt"]);
                    let t = format!("{op} {}", self.m(1, 10));
                    self.fx(t, -1)
                }
                1 => {
                    let op = self.pick(&[
                        "fistps", "fistpl", "fistpll", "fisttps", "fisttpl", "fisttpll", "fbstp",
                    ]);
                    let t = format!("{op} {}", self.m(1, 10));
                    self.fx(t, -1)
                }
                2 => {
                    let t = format!("fstp %st({})", self.st());
                    self.fx(t, -1)
                }
                3 => {
                    let op = self.pick(&["fsts", "fstl", "fists", "fistl"]);
                    let t = format!("{op} {}", self.m(1, 8));
                    self.fx(t, 0)
                }
                _ => {
                    let t = format!("fst %st({})", self.st());
                    self.fx(t, 0)
                }
            },
            5..=8 if d >= 1 => {
                let op = self.pick(&["fadd", "fsub", "fsubr", "fmul", "fdiv", "fdivr"]);
                let t = match self.b(4) {
                    0 => format!("{op}s {}", self.m(1, 4)),
                    1 => format!("{op}l {}", self.m(1, 8)),
                    2 => {
                        let w = self.pick(&["s", "l"]);
                        format!("fi{}{w} {}", &op[1..], self.m(1, 4))
                    }
                    _ => {
                        let i = self.st();
                        match self.b(3) {
                            0 => format!("{op} %st({i}),%st"),
                            1 => format!("{op} %st,%st({i})"),
                            _ if d >= 2 => {
                                let j = 1 + self.b(d as u64 - 1);
                                let t = format!("{op}p %st,%st({j})");
                                return self.fx(t, -1);
                            }
                            _ => return false,
                        }
                    }
                };
                self.fx(t, 0)
            }
            9 | 10 if d >= 1 => {
                // FFREE/FDECSTP/FINCSTP only with VMMATE_X86_XFUZZ_TRIG=1: they leave the
                // generator's depth model, and stack faults of FXTRACT on such a stack still
                // differ in the tag word (open)
                let op = if trig() {
                    self.pick(&[
                        "fchs", "fabs", "fsqrt", "frndint", "ftst", "fxam", "fxch", "ffree",
                        "fdecstp", "fincstp",
                    ])
                } else {
                    self.pick(&["fchs", "fabs", "fsqrt", "frndint", "ftst", "fxam", "fxch"])
                };
                let t = match op {
                    "fxch" | "ffree" => format!("{op} %st({})", self.st()),
                    _ => op.to_string(),
                };
                self.fx(t, 0)
            }
            11 if d >= 2 => {
                // transcendentals (FPATAN, FYL2X, FYL2XP1, and FSIN.. below): their last bits,
                // C1 and PE are the implementation's (x86 promises 1 ulp; tests/x87_trig.rs
                // checks them against Rosetta separately): only with VMMATE_X86_XFUZZ_TRIG=1
                // FSCALE and FPREM/FPREM1 too: they work on the doubles (crate::x87 header; a
                // kept FBLD/FLD m80 value loses its low bits, results beyond the double's
                // exponent range differ; Rosetta raises UE/PE there, x86 does not)
                if !trig() {
                    return false;
                }
                let op = self.pick(&["fscale", "fprem", "fprem1", "fpatan", "fyl2x", "fyl2xp1"]);
                let dd = if matches!(op, "fpatan" | "fyl2x" | "fyl2xp1") {
                    -1
                } else {
                    0
                };
                self.fx(op.into(), dd)
            }
            12 if (1..8).contains(&d) => {
                let op = if trig() {
                    self.pick(&["fxtract", "fptan", "fsincos", "fsin", "fcos", "f2xm1"])
                } else {
                    "fxtract"
                };
                let dd = if matches!(op, "fxtract" | "fptan" | "fsincos") {
                    1
                } else {
                    0
                };
                self.fx(op.into(), dd)
            }
            13 | 14 if d >= 1 => {
                let i = self.st();
                match self.b(5) {
                    0 => {
                        let op = self.pick(&["fcom", "fucom"]);
                        self.fx(format!("{op} %st({i})"), 0)
                    }
                    1 => {
                        let op = self.pick(&["fcomp", "fucomp"]);
                        self.fx(format!("{op} %st({i})"), -1)
                    }
                    2 if d >= 2 => {
                        let op = self.pick(&["fcompp", "fucompp"]);
                        self.fx(op.into(), -2)
                    }
                    3 => {
                        let op = self.pick(&["fcomi", "fucomi", "fcomip", "fucomip"]);
                        let dd = if op.ends_with('p') { -1 } else { 0 };
                        self.depth = (self.depth as i32 + dd).clamp(0, 8) as u32;
                        self.e(format!("{op} %st({i}),%st"), 0, ALL, 0)
                    }
                    _ => {
                        let (cc, rd) = self.pick(&[
                            ("b", C),
                            ("e", Z),
                            ("be", C | Z),
                            ("u", P),
                            ("nb", C),
                            ("ne", Z),
                            ("nbe", C | Z),
                            ("nu", P),
                        ]);
                        self.e(format!("fcmov{cc} %st({i}),%st"), rd, 0, 0)
                    }
                }
            }
            15 => {
                let t = match self.b(4) {
                    0 => {
                        // C1 cleared (Rosetta's FLD/FBLD keep it, see data_mask); the AND
                        // leaves the flags undefined for this model
                        return self.e("fnstsw %ax; andw $0xfdff,%ax".into(), 0, 0, ALL);
                    }
                    1 => format!("fnstcw {}", self.m(2, 2)),
                    2 => format!("fldcw {}(%rbx)", CW_IN + 4 * self.b(4) as i64),
                    _ => "fnclex".to_string(),
                };
                self.fx(t, 0)
            }
            16 | 17 if d >= 1 => {
                let op = self.pick(&["fcoms", "fcoml", "ficoms", "ficoml", "fcomps", "fcompl"]);
                let t = format!("{op} {}", self.m(1, 8));
                let dd = if op.starts_with("fcomp") { -1 } else { 0 };
                self.fx(t, dd)
            }
            18 if d < 8 => {
                // ST(7) freed first: Rosetta's FBLD does not detect a stack overflow (x86:
                // IE, SF and the indefinite; the emulator does that)
                let t = format!("ffree %st(7); fbld {}(%rbx)", BCD + 16 * self.b(2) as i64);
                self.fx(t, 1)
            }
            _ => false,
        }
    }

    /// Environment and save images, FXSAVE round trips. The 16-bit images (operand-size
    /// prefix) are not compared with the oracle: Rosetta ignores the prefix and writes the
    /// 28/108-byte images (env_image_probe); `env16_images` checks the x86 layout instead.
    fn env(&mut self) -> bool {
        self.x87 = true;
        match self.b(4) {
            0 | 1 => {
                let mut i = it(format!("fnstenv {ENV32}(%rbx)"), 0, 0, 0);
                i.mask.push((ENV32 as usize + 12, 16));
                if self.b(2) == 0 {
                    i.text += &format!("; fldenv {ENV32}(%rbx)");
                }
                self.push(i)
            }
            2 => {
                let mut i = it(
                    format!("fnsave {SAVE32}(%rbx); frstor {SAVE32}(%rbx)"),
                    0,
                    0,
                    0,
                );
                i.mask.push((SAVE32 as usize, IMG_S32));
                i.mask.push((SAVE32 as usize + 12, 16));
                self.push(i)
            }
            _ => {
                // FXSAVE64 round trip: FOP (6..8), FIP (8..16), FDP (16..24) masked. Rosetta's
                // FXRSTOR rebuilds the full tags of later FNSAVE/FNSTENV images wrongly (a
                // register holding 1.0 tagged zero: env_image_probe), so those tag words are
                // not compared once one ran.
                let mut i = it(
                    format!("fxsave64 {FXSAVE}(%rbx); fxrstor64 {FXSAVE}(%rbx)"),
                    0,
                    0,
                    0,
                );
                i.mask.push((FXSAVE as usize, IMG_FX));
                i.mask.push((FXSAVE as usize + 6, 18));
                // its MXCSR flags: the JIT's x87 code adds its own (documented deviation)
                i.mask.push((FXSAVE as usize + 24, 1));
                for o in [FSAVE_OUT, ENV32, SAVE32] {
                    i.mask.push((o as usize + 8, 2));
                }
                self.push(i)
            }
        }
    }
}

struct Snippet {
    items: Vec<Item>,
    x87: bool,
    avx: bool,
    depth0: u32,
}

impl Snippet {
    /// MXCSR flags that only the oracle may raise for the kept items (oracle exceptions, not
    /// compared when the emulator lacks them):
    /// - DE for SSE/AVX compares (CMPccPS/PD/SS/SD, VCMPccPS/PD/SS/SD): Rosetta raises it for a
    ///   denormal beside a NaN in some predicates (vcmp_flags_probe); x86 (SDM vol. 1
    ///   4.9.2: a QNaN operand ranks above DE, an SNaN's IE too) and the emulator never do;
    /// - IE/OE/UE/PE for VFMADDSUB/VFMSUBADD: Rosetta raises the flags of the alternative a
    ///   lane does not use (`vfmaddsub213pd` lane 0 = 1.4e305 - DBL_MAX raised OE, from the
    ///   sum; x86 computes only the lane's own operation).
    ///
    /// In stored MXCSRs (STMXCSR slots) these bits are not compared at all.
    fn oracle_only(&self, keep: &[bool]) -> u64 {
        let mut m = 0;
        for (i, k) in self.items.iter().zip(keep) {
            if !*k {
                continue;
            }
            for t in i.text.split(';') {
                let t = t.trim_start();
                if ["cmpps", "cmppd", "cmpss ", "cmpsd ", "vcmp"]
                    .iter()
                    .any(|p| t.starts_with(p))
                {
                    m |= 2;
                }
                if t.starts_with("vfmaddsub") || t.starts_with("vfmsubadd") {
                    m |= 0x39;
                }
                if t.contains("ldmxcsr") {
                    m |= LDMXCSR;
                }
                if ["min", "max", "vmin", "vmax"].iter().any(|p| {
                    t.strip_prefix(p)
                        .is_some_and(|r| ["ps", "pd", "ss", "sd"].iter().any(|s| r.starts_with(s)))
                }) {
                    m |= MINMAX;
                }
            }
        }
        m
    }

    /// Flags still undefined at the end of `items`.
    fn flag_mask(&self, keep: &[bool]) -> u64 {
        let mut undef = 0;
        for (i, k) in self.items.iter().zip(keep) {
            if *k {
                undef = (undef & !(i.def | i.undef)) | i.undef;
            }
        }
        (ALL & !undef) | fl::DF
    }
    fn data_mask(&self, keep: &[bool]) -> Vec<(usize, usize)> {
        let mut m: Vec<(usize, usize)> = self
            .items
            .iter()
            .zip(keep)
            .filter(|(_, k)| **k)
            .flat_map(|(i, _)| i.mask.iter().copied())
            .collect();
        if self.x87 {
            // stored MXCSRs: the JIT's x87 code adds its flags (documented deviation)
            for e in m.iter_mut() {
                if e.1 == IMG_DE {
                    e.1 = 1;
                }
            }
            m.push((FSAVE_OUT as usize + 12, 16));
            // C1 (status word bit 9): Rosetta leaves it alone in FLD/FBLD (x86 clears it
            // without a stack overflow, as the emulator does)
            if std::env::var("VMMATE_X86_XFUZZ_C1").as_deref() != Ok("1") {
                for o in [FSAVE_OUT + 5, ENV32 + 5, SAVE32 + 5, FXSAVE + 3] {
                    m.push((o as usize, IMG_C1));
                }
            }
            m.push((FSAVE_OUT as usize, IMG_S32));
        }
        m
    }
    /// Source with the label `_c{k}`.
    fn source(&self, k: usize, keep: &[bool]) -> String {
        let mut s = format!("_c{k}:\n");
        if self.x87 {
            s += &format!("fninit\nfldcw {CW_IN}(%rbx)\n");
            for i in 0..self.depth0 {
                s += &format!("fldl {}(%rbx)\n", X87_IN + 8 * i as i64);
            }
        }
        if self.avx {
            for r in 0..16 {
                s += &format!("vmovdqu {}(%rbx),%ymm{r}\n", YMM + 32 * r);
            }
        }
        for (i, kp) in self.items.iter().zip(keep) {
            if *kp {
                s += &i.text.replace("; ", "\n");
                s += "\n";
            }
        }
        if self.avx {
            for r in 0..16 {
                s += &format!("vmovdqu %ymm{r},{}(%rbx)\n", YMM + 32 * r);
            }
        }
        if self.x87 {
            s += &format!("fnsave {FSAVE_OUT}(%rbx)\n");
        }
        s
    }
}

fn snippet(rng: &mut Rng, allowed: &[Cls]) -> Snippet {
    let mut g = Gen {
        rng,
        items: Vec::new(),
        undef: 0,
        depth: 0,
        x87: false,
        avx: false,
    };
    let main = *g.rng.pick(allowed);
    let second = *g.rng.pick(allowed);
    if main == Cls::X87 || main == Cls::Env || second == Cls::X87 || second == Cls::Env {
        g.depth = g.b(7) as u32;
    }
    let depth0 = g.depth;
    let n = 4 + g.b(14);
    let mut tries = 0;
    while (g.items.len() as u64) < n && tries < 300 {
        tries += 1;
        let c = match g.b(10) {
            0..=5 => main,
            6..=8 => second,
            _ => Cls::Alu,
        };
        let c = if !allowed.contains(&c) { main } else { c };
        g.one(c);
    }
    Snippet {
        x87: g.x87 || depth0 > 0,
        avx: g.avx,
        items: g.items,
        depth0,
    }
}

// ---- special values ----

fn f32_special(rng: &mut Rng) -> u32 {
    let sign = (rng.below(2) as u32) << 31;
    let v = match rng.below(16) {
        0 => 0,
        1 => 0x3f80_0000,                                     // 1.0
        2 => 0x7f80_0000,                                     // inf
        3 => 0x7fc0_0000 | (rng.u64() as u32 & 0x3f_ffff),    // QNaN with payload
        4 => 0x7f80_0000 | (1 + rng.below(0x3f_ffff) as u32), // SNaN
        5 => 1 + rng.below(0x7f_ffff) as u32,                 // denormal
        6 => 0x0080_0000,                                     // min normal
        7 => 0x7f7f_ffff,                                     // max
        8 => 0x4f00_0000,                                     // 2^31
        9 => 0x5f00_0000,                                     // 2^63
        10 => 0x3f00_0000 | (rng.u64() as u32 & 0x7f_ffff),   // [0.5, 1)
        11 => ((rng.below(64) as f32) + 0.5f32 * rng.below(2) as f32).to_bits(),
        12 => 0x4b00_0000 | (rng.u64() as u32 & 0x7f_ffff), // around 2^23 (rounding)
        _ => rng.u64() as u32 & 0x7fff_ffff,
    };
    sign | v
}

fn f64_special(rng: &mut Rng) -> u64 {
    let sign = rng.below(2) << 63;
    let v = match rng.below(16) {
        0 => 0,
        1 => 0x3ff0_0000_0000_0000,
        2 => 0x7ff0_0000_0000_0000,
        3 => 0x7ff8_0000_0000_0000 | (rng.u64() & 0x7_ffff_ffff_ffff),
        4 => 0x7ff0_0000_0000_0000 | (1 + rng.below(0x7_ffff_ffff_ffff)),
        5 => 1 + rng.below(0xf_ffff_ffff_ffff),
        6 => 0x0010_0000_0000_0000,
        7 => 0x7fef_ffff_ffff_ffff,
        8 => 0x41e0_0000_0000_0000, // 2^31
        9 => 0x43e0_0000_0000_0000, // 2^63
        10 => 0x3fe0_0000_0000_0000 | (rng.u64() & 0xf_ffff_ffff_ffff),
        11 => ((rng.below(64) as f64) + 0.5 * rng.below(2) as f64).to_bits(),
        12 => 0x4330_0000_0000_0000 | (rng.u64() & 0xf_ffff_ffff_ffff), // around 2^52
        13 => (rng.below(1 << 20) as f64 * 1e-3).to_bits(),
        _ => rng.u64() & 0x7fff_ffff_ffff_ffff,
    };
    sign | v
}

fn special16(rng: &mut Rng) -> [u64; 2] {
    match rng.below(5) {
        0 => {
            let l = |r: &mut Rng| f32_special(r) as u64 | (f32_special(r) as u64) << 32;
            [l(rng), l(rng)]
        }
        1 => [f64_special(rng), f64_special(rng)],
        2 => {
            // small integers (packs/saturation/shift counts)
            let l = |r: &mut Rng| {
                (0..4).fold(0u64, |a, k| {
                    a | ((r.below(512) as i64 - 256) as u16 as u64) << (16 * k)
                })
            };
            [l(rng), l(rng)]
        }
        _ => [rng.u64(), rng.u64()],
    }
}

fn fill_data(rng: &mut Rng) -> Vec<u8> {
    let mut d = vec![0u8; DATA_LEN];
    for c in d.chunks_mut(16) {
        let v = special16(rng);
        c[..8].copy_from_slice(&v[0].to_le_bytes());
        c[8..].copy_from_slice(&v[1].to_le_bytes());
    }
    for i in 0..8 {
        let o = X87_IN as usize + 8 * i;
        d[o..o + 8].copy_from_slice(&f64_special(rng).to_le_bytes());
    }
    for i in 0..2 {
        // packed BCD: 18 random digits, sign 0x00/0x80
        let o = BCD as usize + 16 * i;
        for k in 0..9 {
            d[o + k] = (rng.below(10) | rng.below(10) << 4) as u8;
        }
        d[o + 9] = if rng.below(2) == 0 { 0 } else { 0x80 };
    }
    for i in 0..4 {
        // control words: all exceptions masked, random precision and rounding control
        let pc = *rng.pick(&[0u16, 2, 3, 3]);
        let rc = rng.below(4) as u16;
        let cw: u16 = 0x7f | pc << 8 | rc << 10;
        let o = CW_IN as usize + 4 * i;
        d[o..o + 2].copy_from_slice(&cw.to_le_bytes());
    }
    d
}

fn start_snap(rng: &mut Rng) -> Snap {
    let mut s = testkit::random_snap(rng, DATA_LEN as u64);
    for r in 0..16 {
        if rng.below(4) == 0 {
            s.gpr[r] = *rng.pick(&[
                0,
                u64::MAX,
                0x8000_0000,
                0x8000_0000_0000_0000,
                0x7fff_ffff,
                1,
                0xffff_ffff,
            ]);
        }
    }
    let d = testkit::window().data;
    s.gpr[3] = d; // rbx
    s.gpr[5] = d + DATA_LEN as u64 - 0x100; // rbp
    s.gpr[4] = d + 0xe00; // rsp
    s.gpr[6] = d + STR as u64; // rsi
    s.gpr[7] = d + STR as u64 + 0x200; // rdi
    for x in s.xmm.iter_mut() {
        *x = special16(rng);
    }
    // MXCSR: masked exceptions, sticky flags; rounding control, FTZ and DAZ with
    // VMMATE_X86_XFUZZ_MXCSR (`mxcsr_ctl`)
    let ctl = mxcsr_ctl(rng);
    s.mxcsr = ue_pe(0x1f80 | ctl | ((rng.u64() & 0x3f) * rng.below(2)));
    s
}

fn trig() -> bool {
    std::env::var("VMMATE_X86_XFUZZ_TRIG").as_deref() == Ok("1")
}

/// A loaded MXCSR with FTZ or DAZ: UE comes with PE (as every operation raises them). The JIT
/// reports PE for a flush (FPCR.FZ raises UFC alone) only when UE was clear before (else a UE
/// loaded without PE would gain PE): x86-emulator.md 10.15, a documented deviation for UE set
/// without PE by LDMXCSR.
fn ue_pe(v: u64) -> u64 {
    if v & 0x8040 != 0 && v & 0x10 != 0 {
        v | 0x20
    } else {
        v
    }
}

/// MXCSR's controls for a case: RC, FTZ and DAZ random with `VMMATE_X86_XFUZZ_MXCSR=full`
/// (FTZ and DAZ set together, as games do: the JIT's FPCR.FZ), `split` (FTZ and DAZ
/// independent: FTZ alone traps denormal inputs to the interpreter, DAZ alone runs in the
/// interpreter: jit::fpcr_stub, x86-emulator.md 10.15), else the defaults (round to nearest,
/// no flushing).
fn mxcsr_ctl(rng: &mut Rng) -> u64 {
    match std::env::var("VMMATE_X86_XFUZZ_MXCSR").as_deref() {
        Ok("full") => (rng.below(4) << 13) | (rng.below(2) * 0x8040),
        Ok("split") => (rng.below(4) << 13) | (rng.below(2) << 15) | (rng.below(2) << 6),
        _ => 0,
    }
}

fn fault_matches(sig: i32, f: vmmate_x86::Fault) -> bool {
    use vmmate_x86::Fault::*;
    matches!(
        (sig, f),
        (8, DivideError)
            | (4, InvalidOpcode)
            | (5, Breakpoint)
            | (10 | 11, GeneralProtection | PageFault)
    )
}

/// Mask kinds in a data mask's length field: register areas of x87 images whose tag says
/// empty (FNSAVE/FXSAVE store the stale contents of empty registers; the oracle process keeps
/// them from earlier cases, the emulator starts from zeros).
const IMG_S32: usize = 1 << 20;
const IMG_FX: usize = (1 << 20) | 2;
/// C1 in a stored x87 status word's high byte.
const IMG_C1: usize = (1 << 20) | 4;
/// MXCSR.DE in a stored MXCSR, when either side does not track it (testkit::NO_DE).
const IMG_DE: usize = (1 << 20) | 3;

/// [`Snippet::oracle_only`]'s flag for an LDMXCSR among the items (the controls may change).
const LDMXCSR: u64 = 1 << 62;
/// And for a float MIN/MAX: the JIT's documented deviation under FTZ|DAZ (x86-emulator.md
/// 10.15: a selected denormal is returned unflushed, and later code may expose it), so such
/// snippets under FZ are not compared in the JIT.
const MINMAX: u64 = 1 << 61;

/// The documented deviation of FPCR.FZ (x86-emulator.md 10.15): ARM detects tininess before
/// rounding, x86 after, so a result whose exact value is just below the smallest normal and
/// rounds up to it is flushed to a zero by the JIT where x86 returns the smallest normal
/// (MUL/DIV/FMA/CVTPD2PS; sums are exact there). Lanes of `g` (XMM registers and the stored
/// YMM area) that are such a zero where `w` has the smallest normal of the same sign take
/// `w`'s value; true when any did.
fn fz_band(w: &(Snap, Vec<u8>), g: &mut (Snap, Vec<u8>)) -> bool {
    let mut hit = false;
    let mut fix64 = |wv: u64, gv: &mut u64| {
        for (sign, min, mask) in [
            (1u64 << 63, 1u64 << 52, u64::MAX),
            (1 << 31, 1 << 23, 0xffff_ffff),
            (1 << 63, 1 << 55, 0xffff_ffff << 32),
        ] {
            let (wl, gl) = (wv & mask, *gv & mask);
            if wl & !sign == min && gl == wl & sign && wv & !mask == *gv & !mask {
                *gv = wv;
                hit = true;
            }
        }
    };
    for r in 0..16 {
        for h in 0..2 {
            fix64(w.0.xmm[r][h], &mut g.0.xmm[r][h]);
        }
    }
    for o in (YMM as usize..YMM as usize + 512).step_by(8) {
        let wv = u64::from_le_bytes(w.1[o..o + 8].try_into().unwrap());
        let mut gv = u64::from_le_bytes(g.1[o..o + 8].try_into().unwrap());
        fix64(wv, &mut gv);
        g.1[o..o + 8].copy_from_slice(&gv.to_le_bytes());
    }
    hit
}

/// `slot`: MXCSR flag bits not compared in stored MXCSRs (IMG_DE slots).
fn masked(r: &(Snap, Vec<u8>), m: &[(usize, usize)], slot: u8) -> (Snap, Vec<u8>) {
    let mut v = r.1.clone();
    let h = |v: &[u8], o: usize| u16::from_le_bytes([v[o], v[o + 1]]);
    // image kinds first (they read the tag words), then plain ranges
    let mut m: Vec<(usize, usize)> = m.to_vec();
    m.sort_by_key(|&(_, l)| l < IMG_S32);
    for &(o, l) in &m {
        match l {
            IMG_S32 => {
                let (sw, tw, regs) = (4, 8, 28);
                let top = (h(&v, o + sw) >> 11) & 7;
                let tags = h(&v, o + tw);
                for i in 0..8usize {
                    let p = (top as usize + i) & 7;
                    if (tags >> (2 * p)) & 3 == 3 {
                        v[o + regs + 10 * i..o + regs + 10 * i + 10].fill(0);
                    }
                }
            }
            IMG_FX => {
                let top = (h(&v, o + 2) >> 11) & 7;
                let tags = v[o + 4];
                for i in 0..8usize {
                    let p = (top as usize + i) & 7;
                    if tags >> p & 1 == 0 {
                        v[o + 32 + 16 * i..o + 42 + 16 * i].fill(0);
                    }
                }
            }
            IMG_C1 => v[o] &= !2,
            IMG_DE => v[o] &= !slot,
            _ => v[o..o + l].fill(0),
        }
    }
    (r.0, v)
}

struct Run<'a> {
    oracle: &'a mut Option<Oracle>,
    /// results accepted under a documented deviation
    known: u64,
    modes: Vec<(&'static str, Mode, Config)>,
}

#[derive(Debug)]
enum Verdict {
    Same,
    /// the emulator raised #UD where the oracle ran: an instruction it does not implement
    Unsupported(String),
    Differs(String),
}

impl Run<'_> {
    fn oracle_run(
        &mut self,
        code: &[u8],
        data: &[u8],
        snap: &Snap,
    ) -> Result<(Snap, Vec<u8>), i32> {
        if self.oracle.is_none() {
            *self.oracle = Oracle::start();
        }
        let o = self.oracle.as_mut().expect("oracle");
        let r = o.run(code, data, snap);
        if r.is_err() {
            // the oracle exits after a signal: start a new one next time
            *self.oracle = None;
        }
        r
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "one case: its code, data, state and the masks its items imply"
    )]
    fn check(
        &mut self,
        code: &[u8],
        data: &[u8],
        snap: &Snap,
        fmask: u64,
        dmask: &[(usize, usize)],
        x87: bool,
        oracle_only: u64,
    ) -> Verdict {
        let want = self.oracle_run(code, data, snap);
        let mut out = String::new();
        for &(mname, mode, cfg) in &self.modes {
            let case = Case {
                name: "exec_fuzz",
                code,
                data,
                snap: *snap,
                flag_mask: fmask,
            };
            let res = testkit::run_emulated(&case, mode, cfg);
            let d = match (&want, &res) {
                (Ok(w), Ok(g)) => {
                    // flags the oracle alone may raise (Snippet::oracle_only)
                    let only_w = w.0.mxcsr & !g.0.mxcsr & oracle_only;
                    let no_de = (w.0.mxcsr | g.0.mxcsr) & testkit::NO_DE != 0;
                    let slot = (if no_de { 2 } else { 0 }) | oracle_only as u8;
                    let mut g = masked(g, dmask, slot);
                    // documented deviations (x86-emulator.md 10.24 "x87 code adds its flags to
                    // MXCSR" and the UE tininess note): MXCSR flags the emulator raises beyond
                    // the oracle's, in the JIT for x87 code (any), anywhere UE alone
                    let extra = g.0.mxcsr & !w.0.mxcsr & 0x3d;
                    let known = if x87 && mode == Mode::Jit {
                        extra
                    } else {
                        extra & 0x10
                    };
                    if known != 0 {
                        g.0.mxcsr &= !known;
                        self.known += 1;
                    }
                    let mut w = masked(w, dmask, slot);
                    if only_w != 0 {
                        w.0.mxcsr &= !only_w;
                        self.known += 1;
                    }
                    if mode == Mode::Jit
                        && (snap.mxcsr & 0x8040 != 0 || oracle_only & LDMXCSR != 0)
                        && fz_band(&w, &mut g)
                    {
                        self.known += 1;
                    }
                    let d = testkit::diff(&w, &g, fmask);
                    if !d.is_empty()
                        && mode == Mode::Jit
                        && oracle_only & MINMAX != 0
                        && (snap.mxcsr & 0x8040 == 0x8040 || oracle_only & LDMXCSR != 0)
                    {
                        self.known += 1;
                        String::new()
                    } else {
                        d
                    }
                }
                (Err(sig), Ok(_)) => format!("  oracle signal {sig}, emulator completed\n"),
                (Ok(_), Err(vmmate_x86::Fault::InvalidOpcode)) => {
                    return Verdict::Unsupported(unsupported_at(code));
                }
                (Ok(_), Err(f)) => format!("  emulator fault {f:?}, oracle completed\n"),
                (Err(sig), Err(f)) => {
                    if fault_matches(*sig, *f) {
                        String::new()
                    } else {
                        format!("  oracle signal {sig}, emulator fault {f:?}\n")
                    }
                }
            };
            if !d.is_empty() {
                out += &format!("[{mname}]\n{d}");
            }
        }
        if out.is_empty() {
            Verdict::Same
        } else {
            Verdict::Differs(out)
        }
    }
}

/// The first instruction of `code` the decoder rejects (iced-x86's Intel syntax), or a note
/// that everything decodes (a #UD raised while executing).
fn unsupported_at(code: &[u8]) -> String {
    use iced_x86::Formatter;
    let base = testkit::window().code;
    let mut p = 0;
    while p < code.len() {
        match vmmate_x86::decode::decode(&code[p..], base + p as u64) {
            Ok(i) => p += i.len as usize,
            Err(_) => {
                let mut d = iced_x86::Decoder::with_ip(64, &code[p..], 0, 0);
                let ins = d.decode();
                let mut f = iced_x86::IntelFormatter::new();
                let mut out = String::new();
                f.format(&ins, &mut out);
                // the mnemonic and operand kinds only (one entry per form)
                let shape: String = out
                    .split([' ', ','])
                    .filter(|w| !w.is_empty())
                    .map(|w| {
                        if w.starts_with(|c: char| c.is_ascii_digit()) {
                            "imm"
                        } else if w.contains('[') || w.contains(']') || w.contains("ptr") {
                            "mem"
                        } else {
                            w
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                return shape.replace("mem mem", "mem");
            }
        }
    }
    "(decodes; #UD at run time)".into()
}

fn env_u64(k: &str, d: u64) -> u64 {
    std::env::var(k)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(d)
}

/// Assemble snippets `sn` (each with its keep mask) in one clang call.
fn assemble(sn: &[(&Snippet, Vec<bool>)]) -> Result<Vec<Vec<u8>>, String> {
    let mut src = String::new();
    for (k, (s, keep)) in sn.iter().enumerate() {
        src += &s.source(k, keep);
    }
    src += "_cend:\n";
    let obj = testkit::assemble(&src)?;
    let syms: HashMap<&str, usize> = obj.syms.iter().map(|(n, o)| (n.as_str(), *o)).collect();
    let mut out = Vec::new();
    for k in 0..sn.len() {
        let start = syms[format!("c{k}").as_str()];
        let end = if k + 1 < sn.len() {
            syms[format!("c{}", k + 1).as_str()]
        } else {
            syms["cend"]
        };
        out.push(obj.text[start..end].to_vec());
    }
    Ok(out)
}

/// Greedy minimisation: drop items while the snippet still differs.
fn minimise(run: &mut Run, s: &Snippet, data: &[u8], snap: &Snap) -> Vec<bool> {
    let mut keep = vec![true; s.items.len()];
    for j in 0..s.items.len() {
        keep[j] = false;
        let ok = match assemble(&[(s, keep.clone())]) {
            Ok(v) => matches!(
                run.check(
                    &v[0],
                    data,
                    snap,
                    s.flag_mask(&keep),
                    &s.data_mask(&keep),
                    s.x87,
                    s.oracle_only(&keep),
                ),
                Verdict::Differs(_)
            ),
            Err(_) => false,
        };
        if !ok {
            keep[j] = true;
        }
    }
    keep
}

#[test]
fn exec_fuzz_matches_rosetta() {
    // (MXCSR split modes compare generated code with the interpreter bit for bit: no throttled
    // FTZ-alone traps)
    vmmate_x86::jit::fault::set_fp_throttle(false);
    let cases = env_u64("VMMATE_X86_XFUZZ", 2000);
    let seed0 = env_u64("VMMATE_X86_XFUZZ_SEED", 0x0e7ec);
    let out_file = std::env::var("VMMATE_X86_XFUZZ_OUT").ok();
    let do_min = std::env::var("VMMATE_X86_XFUZZ_MIN").as_deref() == Ok("1");
    let allowed: Vec<Cls> = match std::env::var("VMMATE_X86_XFUZZ_CLASSES") {
        Ok(v) => v
            .split(',')
            .filter_map(|n| CLASSES.iter().find(|c| c.1 == n.trim()).map(|c| c.0))
            .collect(),
        Err(_) => CLASSES.iter().map(|c| c.0).collect(),
    };
    let _g = testkit::lock();
    let mut oracle = Oracle::start();
    if oracle.is_none() {
        let why = format!(
            "x86 oracle not available (needs Rosetta and the x86_64-apple-darwin target; oracle path {:?})",
            testkit::oracle_path()
        );
        assert!(
            std::env::var("VMMATE_X86_ORACLE_OPTIONAL").as_deref() == Ok("1"),
            "{why}"
        );
        eprintln!("SKIP: {why}");
        return;
    }
    // compare Rosetta's HSUB/ADDSUB NaN sign (not generated here, but keep the switch as random.rs)
    vmmate_x86::interp::ROSETTA_HOP_NAN_QUIRK.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut run = Run {
        oracle: &mut oracle,
        known: 0,
        modes: vec![
            ("interp", Mode::Interp, Config::default()),
            ("jit", Mode::Jit, Config::default()),
            (
                "jit-exact-de",
                Mode::Jit,
                Config {
                    exact_de: true,
                    ..Config::default()
                },
            ),
            // NZCV-CARRIER
            (
                "jit-carrier",
                Mode::Jit,
                Config {
                    nzcv_carrier: true,
                    ..Config::default()
                },
            ),
        ],
    };
    // VMMATE_X86_XFUZZ_MODES=interp,jit,jit-exact-de (default all)
    if let Ok(v) = std::env::var("VMMATE_X86_XFUZZ_MODES") {
        let want: Vec<&str> = v.split(',').map(str::trim).collect();
        run.modes.retain(|m| want.contains(&m.0));
    }
    let batch = env_u64("VMMATE_X86_XFUZZ_BATCH", 1000);
    let t0 = std::time::Instant::now();
    let mut failures: Vec<String> = Vec::new();
    let mut unsupported: HashMap<String, (u64, String)> = HashMap::new();
    let mut done = 0u64;
    let mut rng = Rng(seed0);
    let only: Option<u64> = std::env::var("VMMATE_X86_XFUZZ_ONLY")
        .ok()
        .and_then(|v| v.parse().ok());
    while done < cases {
        let n = batch.min(cases - done);
        let sns: Vec<Snippet> = (0..n).map(|_| snippet(&mut rng, &allowed)).collect();
        let keeps: Vec<(&Snippet, Vec<bool>)> =
            sns.iter().map(|s| (s, vec![true; s.items.len()])).collect();
        let codes = match assemble(&keeps) {
            Ok(c) => c,
            Err(e) => panic!("assembling batch at case {done}: {e}"),
        };
        for (k, s) in sns.iter().enumerate() {
            let idx = done + k as u64;
            let mut r2 = Rng(seed0 ^ (idx + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let data = fill_data(&mut r2);
            let snap = start_snap(&mut r2);
            let all = vec![true; s.items.len()];
            let code = &codes[k];
            if let Some(only) = only {
                if only != idx {
                    continue;
                }
                // VMMATE_X86_XFUZZ_ONLY=<case>: show the case's starting state
                eprintln!(
                    "case {idx}:\n{}",
                    s.items
                        .iter()
                        .map(|i| i.text.as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                );
                eprintln!(
                    "gpr {:x?}\nrflags {:#x} mxcsr {:#x}",
                    snap.gpr, snap.rflags, snap.mxcsr
                );
                for (r, x) in snap.xmm.iter().enumerate() {
                    eprintln!("xmm{r} {:016x} {:016x}", x[1], x[0]);
                }
                for o in (0..DATA_LEN).step_by(16) {
                    let row: Vec<String> =
                        data[o..o + 16].iter().map(|b| format!("{b:02x}")).collect();
                    eprintln!("{o:04x}: {}", row.join(" "));
                }
            }
            match run.check(
                code,
                &data,
                &snap,
                s.flag_mask(&all),
                &s.data_mask(&all),
                s.x87,
                s.oracle_only(&all),
            ) {
                Verdict::Same => {}
                Verdict::Unsupported(b) => {
                    // name the item whose bytes hold the rejected instruction
                    let e = unsupported.entry(b.clone()).or_insert((0, String::new()));
                    e.0 += 1;
                    if e.1.is_empty() {
                        let text = s
                            .items
                            .iter()
                            .map(|i| i.text.clone())
                            .collect::<Vec<_>>()
                            .join("\n");
                        e.1 = text;
                    }
                }
                Verdict::Differs(d) => {
                    let keep = if do_min {
                        minimise(&mut run, s, &data, &snap)
                    } else {
                        all.clone()
                    };
                    let text: Vec<&str> = s
                        .items
                        .iter()
                        .zip(&keep)
                        .filter(|(_, k)| **k)
                        .map(|(i, _)| i.text.as_str())
                        .collect();
                    let d = if do_min {
                        match assemble(&[(s, keep.clone())]) {
                            Ok(v) => match run.check(
                                &v[0],
                                &data,
                                &snap,
                                s.flag_mask(&keep),
                                &s.data_mask(&keep),
                                s.x87,
                                s.oracle_only(&keep),
                            ) {
                                Verdict::Differs(d) => d,
                                v => format!("{v:?}"),
                            },
                            Err(e) => e,
                        }
                    } else {
                        d
                    };
                    let rep = format!(
                        "case {idx} (seed {seed0}) x87={} depth0={} avx={} mxcsr={:#x} flagmask={:#x}\n{}\n{d}",
                        s.x87,
                        s.depth0,
                        s.avx,
                        snap.mxcsr,
                        s.flag_mask(&keep),
                        text.join("\n")
                    );
                    if let Some(f) = &out_file {
                        use std::io::Write;
                        let mut fh = std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(f)
                            .expect("out file");
                        let _ = writeln!(fh, "=== {rep}");
                    }
                    failures.push(rep);
                    if out_file.is_none() && failures.len() > 8 {
                        break;
                    }
                }
            }
        }
        done += n;
        if out_file.is_none() && failures.len() > 8 {
            break;
        }
        if out_file.is_some() {
            eprintln!(
                "progress: {done}/{cases} cases, {} mismatches, {} unsupported kinds, {:.0} cases/s",
                failures.len(),
                unsupported.len(),
                done as f64 / t0.elapsed().as_secs_f64()
            );
        }
    }
    let mut un: Vec<_> = unsupported.iter().collect();
    un.sort_by_key(|e| std::cmp::Reverse(e.1.0));
    for (bytes, (n, text)) in &un {
        eprintln!(
            "unsupported x{n}: {bytes}\n  in: {}",
            text.replace('\n', " | ")
        );
    }
    eprintln!(
        "{done} exec-fuzz cases (seed {seed0:#x}), {} mismatches, {} unsupported kinds, {} runs under a documented deviation, {:.1} s",
        failures.len(),
        un.len(),
        run.known,
        t0.elapsed().as_secs_f64()
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(
        un.is_empty(),
        "instructions the emulator does not implement (see above)"
    );
}

/// Probe (ignored): MXCSR IE/DE of VCMPSS for every predicate and operand class, Rosetta vs the
/// interpreter. `cargo test --test exec_fuzz vcmp_flags_probe -- --ignored --nocapture`.
#[test]
#[ignore]
fn vcmp_flags_probe() {
    let _g = testkit::lock();
    let Some(mut o) = Oracle::start() else {
        return;
    };
    let mut src = String::new();
    for p in 0..32 {
        src += &format!("_c{p}:\nvcmpss ${p},%xmm1,%xmm0,%xmm2\n");
    }
    src += "_cend:\n";
    let obj = testkit::assemble(&src).unwrap();
    let vals: [(&str, u32); 5] = [
        ("norm", 0x3f80_0000),
        ("den", 0x0000_0001),
        ("qnan", 0x7fc0_0001),
        ("snan", 0x7f80_0001),
        ("zero", 0),
    ];
    let data = vec![0u8; 64];
    for p in 0..32u8 {
        let code = obj.func(&format!("c{p}"));
        let mut line = format!("p{p:2}:");
        for (an, a) in vals {
            for (bn, b) in vals {
                let mut s = Snap::default();
                s.gpr[4] = testkit::window().data + 32;
                s.rflags = 0x202;
                s.mxcsr = 0x1f80;
                s.xmm[0] = [a as u64, 0];
                s.xmm[1] = [b as u64, 0];
                let want = o.run(code, &data, &s).unwrap().0.mxcsr & 3;
                let case = Case {
                    name: "probe",
                    code,
                    data: &data,
                    snap: s,
                    flag_mask: 0,
                };
                let got = testkit::run_emulated(&case, Mode::Interp, Config::default())
                    .unwrap()
                    .0
                    .mxcsr
                    & 3;
                if want != got {
                    line += &format!(" {an}/{bn}: R{want} E{got};");
                }
            }
        }
        eprintln!("{line}");
    }
}

/// Regression (exec_fuzz): a 32-bit ROL/ROR by an immediate whose masked
/// count is 0 still writes the register, clearing its upper half (the JIT returned early when
/// flags were live after it; `rorl $0,%r8d`, `roll $32,%r12d`).
#[test]
fn rotate_by_zero_zero_extends() {
    let _g = testkit::lock();
    let obj = testkit::assemble(
        "_c0:\nrolw $16,%r10w\nmovb $32,%cl\nstc\nrorl $0,%r8d\nroll $32,%r12d\nrorq $64,%r9\nrorl %cl,%r11d\nadc %r13,%r14\n_cend:\n",
    )
    .unwrap();
    let code = obj.func("c0");
    let data = vec![0u8; 64];
    let mut s = Snap::default();
    s.gpr[4] = testkit::window().data + 32;
    s.rflags = 0x203;
    for r in [8, 9, 10, 11, 12] {
        s.gpr[r] = 0xcafe_9742_557f_7656 ^ r as u64;
    }
    for (name, mode, cfg) in [
        ("interp", Mode::Interp, Config::default()),
        ("jit", Mode::Jit, Config::default()),
    ] {
        let case = Case {
            name: "rotate0",
            code,
            data: &data,
            snap: s,
            flag_mask: ALL,
        };
        let (g, _) = testkit::run_emulated(&case, mode, cfg).unwrap();
        assert_eq!(g.gpr[8], 0x557f_7656 ^ 8, "{name} rorl $0");
        assert_eq!(g.gpr[12], 0x557f_7656 ^ 12, "{name} roll $32");
        assert_eq!(g.gpr[9], s.gpr[9], "{name} rorq $64");
        assert_eq!(g.gpr[10], s.gpr[10], "{name} rolw $16");
        assert_eq!(g.gpr[11], 0x557f_7656 ^ 11, "{name} rorl %cl=32");
        assert_eq!(
            g.gpr[14],
            s.gpr[13].wrapping_add(s.gpr[14]).wrapping_add(1),
            "{name} CF kept"
        );
    }
}

/// Probe (ignored): the bytes FNSTENV/FNSAVE write with and without an operand-size prefix,
/// Rosetta vs the interpreter (over a 0xaa-filled buffer).
#[test]
#[ignore]
fn env_image_probe_rosetta() {
    env_image_probe();
}

/// The 16-bit FNSTENV/FLDENV/FNSAVE/FRSTOR images (operand-size prefix; SDM vol. 1 8.1.10,
/// figure 8-10: FCW, FSW, FTW, FIP, FCS, FDP, FDS as 16-bit words, then the registers), which
/// the emulator implements (before: #UD, and before that the 28-byte
/// image). Rosetta ignores the prefix, so these are checked against the 32-bit images instead.
#[test]
fn env16_images() {
    let _g = testkit::lock();
    let obj = testkit::assemble(
        "_c0:\nfninit\nfld1\nfldpi\nfldz\nfdiv %st(0),%st(1)\nfldt 0x3f0(%rbx)\n\
         fnstenv 0x100(%rbx)\nfldenv 0x100(%rbx)\n\
         fnsave 0x300(%rbx)\nfrstor 0x300(%rbx)\n\
         .byte 0x66\nfnstenv 0x140(%rbx)\n\
         .byte 0x66\nfnsave 0x180(%rbx)\n\
         .byte 0x66\nfrstor 0x180(%rbx)\n\
         fnstenv 0x200(%rbx)\n\
         fnclex\nfincstp\n.byte 0x66\nfldenv 0x140(%rbx)\n\
         fnstenv 0x240(%rbx)\n_cend:\n",
    )
    .unwrap();
    let code = obj.func("c0");
    let mut data = vec![0xaau8; 0x400];
    // an exactly kept value (2^-16011: beyond the double's range)
    data[0x3f0..0x3fa].copy_from_slice(&[0, 0, 0x80, 0x3f, 0xb0, 0xa6, 0xa0, 0xa5, 0x74, 0x01]);
    let mut s = Snap::default();
    s.gpr[3] = testkit::window().data;
    s.gpr[4] = testkit::window().data + 0x3e0;
    s.rflags = 0x202;
    s.mxcsr = 0x1f80;
    for (name, mode, cfg) in [
        ("interp", Mode::Interp, Config::default()),
        ("jit", Mode::Jit, Config::default()),
    ] {
        let case = Case {
            name: "env16",
            code,
            data: &data,
            snap: s,
            flag_mask: 0,
        };
        let (_, d) = testkit::run_emulated(&case, mode, cfg).unwrap();
        let a = &d[0x100..0x11c];
        let b = &d[0x140..0x150];
        let c = &d[0x180..0x1e0];
        let f = &d[0x300..0x36c];
        let want16 = [&a[0..2], &a[4..6], &a[8..10], &[0u8; 8][..]].concat();
        assert_eq!(&b[..14], &want16[..], "{name}: 16-bit FNSTENV");
        assert_eq!(
            &b[14..],
            &[0xaa, 0xaa],
            "{name}: 16-bit FNSTENV wrote past 14 bytes"
        );
        assert_eq!(&c[..14], &want16[..], "{name}: 16-bit FNSAVE environment");
        assert_eq!(&c[14..94], &f[28..108], "{name}: 16-bit FNSAVE registers");
        assert_eq!(
            &c[94..96],
            &[0xaa, 0xaa],
            "{name}: 16-bit FNSAVE wrote past 94 bytes"
        );
        assert_eq!(&d[0x200..0x21c], a, "{name}: state after the 16-bit FRSTOR");
        assert_eq!(
            &d[0x240..0x24c],
            &a[..12],
            "{name}: environment after the 16-bit FLDENV"
        );
        // the tag of the kept 2^-16011 is valid (00), not the zero its double is
        assert_eq!(
            u16::from_le_bytes([a[8], a[9]]) >> 8 & 3,
            0,
            "{name}: tag of a kept value"
        );
    }
}

fn env_image_probe() {
    let _g = testkit::lock();
    let Some(mut o) = Oracle::start() else {
        return;
    };
    let forms = [
        "fnstenv 0x100(%rbx)",
        ".byte 0x66\nfnstenv 0x100(%rbx)",
        "fnsave 0x100(%rbx)",
        ".byte 0x66\nfnsave 0x100(%rbx)",
        "fxsave64 0x180(%rbx)\nfxrstor64 0x180(%rbx)\nfnstenv 0x100(%rbx)",
    ];
    let mut src = String::new();
    for (k, f) in forms.iter().enumerate() {
        src += &format!("_c{k}:\nfninit\nfld1\nfldpi\nfldz\nfdiv %st(0),%st(1)\n{f}\n");
    }
    src += "_cend:\n";
    let obj = testkit::assemble(&src).unwrap();
    let data = vec![0xaau8; 0x200];
    for (k, f) in forms.iter().enumerate() {
        let code = obj.func(&format!("c{k}"));
        let mut s = Snap::default();
        s.gpr[3] = testkit::window().data;
        s.gpr[4] = testkit::window().data + 0x1f0;
        s.rflags = 0x202;
        s.mxcsr = 0x1f80;
        let w = o.run(code, &data, &s).unwrap().1;
        let case = Case {
            name: "probe",
            code,
            data: &data,
            snap: s,
            flag_mask: 0,
        };
        let g = testkit::run_emulated(&case, Mode::Interp, Config::default())
            .unwrap()
            .1;
        let hex = |v: &[u8]| {
            v.iter()
                .map(|b| format!("{b:02x}"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        eprintln!(
            "{f:?}\n  rosetta {}\n  emu     {}",
            hex(&w[0x100..0x170]),
            hex(&g[0x100..0x170])
        );
    }
}
