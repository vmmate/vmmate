//! Property test: random instruction streams in the supported subset, assembled by clang, run
//! under Rosetta (oracle) and in the emulator (interpreter + JIT); full state must match.
//!
//! The generator tracks which arithmetic flags are architecturally undefined after each
//! instruction (never lets a later instruction consume them) and masks the ones still undefined
//! at the end. `VMMATE_X86_FUZZ=<cases>` and `VMMATE_X86_FUZZ_SEED=<n>` run a longer campaign.
//!
//! Golden data (Rosetta only as a temporary oracle): with
//! `VMMATE_X86_GOLDEN=record` and Rosetta present, each case's oracle result is stored as a
//! digest in `tests/golden/random-<seed>-<cases>.txt` (one line per case: the 64-bit digest of
//! the GPRs, the defined flags, XMM0-15 and the data area, then MXCSR, or `S<signal>` when the
//! oracle faulted). Without Rosetta the test checks every emulator mode against that file.
//! Where Rosetta deviates from x86 the file holds the x86 result and says so on the line:
//! `x86-hsub-nan` (Rosetta flips the sign of a NaN that HSUB/ADDSUB propagates, see
//! testkit::nan_sign_only). The generator already keeps clear of the other known deviations:
//! CMPXCHG's non-ZF flags and RAX zero-extension, MUL then CMPXCHG on EAX/EDX, and a
//! LOCK CMPXCHGW whose operand crosses a cache line (Rosetta loses the store in a loop).

use vmmate_x86::Mode;
use vmmate_x86::jit::{Config, Tso};
use vmmate_x86::state::fl;
use vmmate_x86::testkit::{self, Case, Oracle, Rng};

const C: u64 = fl::CF;
const P: u64 = fl::PF;
const A: u64 = fl::AF;
const Z: u64 = fl::ZF;
const S: u64 = fl::SF;
const O: u64 = fl::OF;
const ALL: u64 = C | P | A | Z | S | O;

/// Writable scratch registers (RBX/RSI/RDI/RBP are memory bases, RSP the stack).
const REGS: [&str; 11] = [
    "ax", "cx", "dx", "8", "9", "10", "11", "12", "13", "14", "15",
];
const BASES: [(&str, i64, i64); 4] = [
    ("rbx", 0, 0x800),
    ("rsi", 0, 0x800),
    ("rdi", 0, 0x800),
    ("rbp", -0x800, -0x230),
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

fn suffix(size: u8) -> &'static str {
    match size {
        1 => "b",
        2 => "w",
        4 => "l",
        _ => "q",
    }
}

struct Gen<'a> {
    rng: &'a mut Rng,
    out: Vec<String>,
    /// Flags currently undefined.
    undef: u64,
    labels: u32,
    string_ops: u32,
}

/// One generated instruction's flag behaviour.
struct Fx {
    read: u64,
    def: u64,
    undef: u64,
}

const NONE: Fx = Fx {
    read: 0,
    def: 0,
    undef: 0,
};

impl Gen<'_> {
    fn r(&mut self, size: u8) -> String {
        let n = *self.rng.pick(&REGS);
        reg(n, size)
    }
    fn size(&mut self) -> u8 {
        *self.rng.pick(&[1, 2, 4, 8, 8, 4])
    }
    fn mem(&mut self, align: i64) -> String {
        // String instructions advance RSI/RDI: aligned operands use RBX/RBP only.
        let (b, lo, hi) = if align > 1 {
            BASES[[0, 3][self.rng.below(2) as usize]]
        } else {
            *self.rng.pick(&BASES)
        };
        let d = (lo + self.rng.below((hi - lo) as u64) as i64) & !(align - 1);
        if align == 1 && self.rng.below(4) == 0 {
            // base + index*scale with a small index in RCX (masked first)
            let sc = *self.rng.pick(&[1, 2, 4, 8]);
            // RBP-based operands sit right below the loop counter at 0xe80(%rbx) (RBP =
            // data + 0xf00): keep base + 63*8 + 8 clear of it (a store there made a snippet
            // loop ~2^32 times in the oracle)
            let d = if b == "rbp" { d - 0x208 } else { d };
            self.out.push("and $0x3f,%ecx".into());
            self.undef &= !ALL;
            self.undef |= A;
            return format!("{d}(%{b},%rcx,{sc})");
        }
        format!("{d}(%{b})")
    }
    fn imm(&mut self, size: u8) -> i64 {
        let v = self.rng.u64() as i64;
        match size {
            1 => v as i8 as i64,
            2 => v as i16 as i64,
            _ => match self.rng.below(3) {
                0 => v as i8 as i64,
                _ => v as i32 as i64,
            },
        }
    }
    fn xmm(&mut self) -> String {
        format!("%xmm{}", self.rng.below(16))
    }

    fn emit(&mut self, text: String, fx: Fx) -> bool {
        if fx.read & self.undef != 0 {
            return false;
        }
        self.out.push(text);
        self.undef = (self.undef & !(fx.def | fx.undef)) | fx.undef;
        true
    }

    fn one(&mut self) -> bool {
        let k = self.rng.below(100);
        let s = self.size();
        let sf = suffix(s);
        match k {
            0..=17 => {
                let ops = [
                    "add", "or", "adc", "sbb", "and", "sub", "xor", "cmp", "test",
                ];
                let op = *self.rng.pick(&ops);
                let fx = match op {
                    "and" | "or" | "xor" | "test" => Fx {
                        read: 0,
                        def: ALL & !A,
                        undef: A,
                    },
                    "adc" | "sbb" => Fx {
                        read: C,
                        def: ALL,
                        undef: 0,
                    },
                    _ => Fx {
                        read: 0,
                        def: ALL,
                        undef: 0,
                    },
                };
                let (a, b) = match self.rng.below(5) {
                    0 | 1 => (self.r(s), self.r(s)),
                    2 => (format!("${}", self.imm(s)), self.r(s)),
                    3 => (self.mem(1), self.r(s)),
                    _ if op == "test" => (self.r(s), self.mem(1)),
                    _ => {
                        if self.rng.below(2) == 0 {
                            (self.r(s), self.mem(1))
                        } else {
                            (format!("${}", self.imm(s)), self.mem(1))
                        }
                    }
                };
                let (a, b) = if op == "test" && a.starts_with('(') {
                    (b, a)
                } else {
                    (a, b)
                };
                self.emit(format!("{op}{sf} {a},{b}"), fx)
            }
            18..=23 => {
                let op = *self.rng.pick(&["inc", "dec", "neg", "not"]);
                let fx = match op {
                    "inc" | "dec" => Fx {
                        read: 0,
                        def: ALL & !C,
                        undef: 0,
                    },
                    "neg" => Fx {
                        read: 0,
                        def: ALL,
                        undef: 0,
                    },
                    _ => NONE,
                };
                let d = if self.rng.below(3) == 0 {
                    self.mem(1)
                } else {
                    self.r(s)
                };
                self.emit(format!("{op}{sf} {d}"), fx)
            }
            24..=33 => {
                let t = match self.rng.below(6) {
                    0 => format!("mov{sf} {},{}", self.r(s), self.r(s)),
                    1 => format!("mov{sf} {},{}", self.mem(1), self.r(s)),
                    2 => format!("mov{sf} {},{}", self.r(s), self.mem(1)),
                    3 => format!("mov{sf} ${},{}", self.imm(s), self.r(s)),
                    4 => format!("movabs ${},{}", self.rng.u64() as i64, self.r(8)),
                    _ => format!("mov{sf} ${},{}", self.imm(s), self.mem(1)),
                };
                self.emit(t, NONE)
            }
            34..=37 => {
                let src = *self.rng.pick(&[1u8, 2]);
                let dst = if src == 1 {
                    *self.rng.pick(&[2u8, 4, 8])
                } else {
                    *self.rng.pick(&[4u8, 8])
                };
                let z = if self.rng.below(2) == 0 {
                    "movz"
                } else {
                    "movs"
                };
                let a = if self.rng.below(3) == 0 {
                    self.mem(1)
                } else {
                    self.r(src)
                };
                let t = format!("{z}{}{} {a},{}", suffix(src), suffix(dst), self.r(dst));
                self.emit(t, NONE)
            }
            38 => {
                let t = format!("movslq {},{}", self.r(4), self.r(8));
                self.emit(t, NONE)
            }
            39..=41 => {
                let ds = *self.rng.pick(&[2u8, 4, 8]);
                let t = format!(
                    "lea {}(%{},%{},{}),{}",
                    self.imm(4),
                    self.r(8).trim_start_matches('%'),
                    self.r(8).trim_start_matches('%'),
                    self.rng.pick(&[1, 2, 4, 8]),
                    self.r(ds)
                );
                self.emit(t, NONE)
            }
            42..=47 => {
                let op = *self
                    .rng
                    .pick(&["shl", "shr", "sar", "rol", "ror", "rcl", "rcr"]);
                let w = s as u64 * 8;
                let cnt = 1 + self.rng.below(w - 1);
                let one = cnt == 1;
                let fx = match op {
                    "rol" | "ror" => Fx {
                        read: 0,
                        def: C | if one { O } else { 0 },
                        undef: if one { 0 } else { O },
                    },
                    "rcl" | "rcr" => Fx {
                        read: C,
                        def: C | if one { O } else { 0 },
                        undef: if one { 0 } else { O },
                    },
                    _ => Fx {
                        read: 0,
                        def: C | Z | S | P | if one { O } else { 0 },
                        undef: A | if one { 0 } else { O },
                    },
                };
                let d = if self.rng.below(4) == 0 {
                    self.mem(1)
                } else {
                    self.r(s)
                };
                self.emit(format!("{op}{sf} ${cnt},{d}"), fx)
            }
            48..=49 => {
                // shift by CL (32/64-bit so the masked count stays below the width); rotates by
                // CL at every size; both also on memory
                let rot = self.rng.below(2) == 0;
                let s = if rot { s } else { *self.rng.pick(&[4u8, 8]) };
                let op = if rot {
                    *self.rng.pick(&["rol", "ror"])
                } else {
                    *self.rng.pick(&["shl", "shr", "sar"])
                };
                let d = if self.rng.below(4) == 0 {
                    self.mem(1)
                } else {
                    self.r(s)
                };
                if d.contains("cx") {
                    return false;
                }
                let fx = if rot {
                    Fx {
                        read: 0,
                        def: 0,
                        undef: O,
                    }
                } else {
                    Fx {
                        read: 0,
                        def: 0,
                        undef: O | A,
                    }
                };
                self.emit(format!("{op}{} %cl,{d}", suffix(s)), fx)
            }
            50..=53 => {
                let s = *self.rng.pick(&[2u8, 4, 8]);
                let sf = suffix(s);
                let t = match self.rng.below(3) {
                    0 => format!("imul{sf} {},{}", self.r(s), self.r(s)),
                    1 => format!("imul{sf} ${},{},{}", self.imm(s), self.r(s), self.r(s)),
                    _ => format!("imul{sf} {},{}", self.mem(1), self.r(s)),
                };
                self.emit(
                    t,
                    Fx {
                        read: 0,
                        def: C | O,
                        undef: S | Z | A | P,
                    },
                )
            }
            54..=55 => {
                let op = *self.rng.pick(&["mul", "imul"]);
                let a = if self.rng.below(3) == 0 {
                    self.mem(1)
                } else {
                    self.r(s)
                };
                self.emit(
                    format!("{op}{sf} {a}"),
                    Fx {
                        read: 0,
                        def: C | O,
                        undef: S | Z | A | P,
                    },
                )
            }
            56..=58 => {
                let s = *self.rng.pick(&[2u8, 4, 8]);
                let sf = suffix(s);
                let op = *self.rng.pick(&["bt", "bts", "btr", "btc"]);
                let t = if self.rng.below(2) == 0 {
                    format!("{op}{sf} ${},{}", self.rng.below(s as u64 * 8), self.r(s))
                } else {
                    format!("{op}{sf} {},{}", self.r(s), self.r(s))
                };
                self.emit(
                    t,
                    Fx {
                        read: 0,
                        def: C,
                        undef: O | S | A | P,
                    },
                )
            }
            59 => {
                let s = *self.rng.pick(&[2u8, 4, 8]);
                let src = self.r(s);
                let op = *self.rng.pick(&["bsf", "bsr"]);
                self.out.push(format!("or{} $1,{src}", suffix(s)));
                let t = format!("{op}{} {src},{}", suffix(s), self.r(s));
                self.emit(
                    t,
                    Fx {
                        read: 0,
                        def: Z,
                        undef: ALL & !Z,
                    },
                )
            }
            60 if self.rng.below(2) == 0 => {
                // TZCNT (CF/ZF defined; the others undefined), also from memory
                let s = *self.rng.pick(&[4u8, 8]);
                let src = if self.rng.below(3) == 0 {
                    self.mem(1)
                } else {
                    self.r(s)
                };
                let t = format!("tzcnt{} {src},{}", suffix(s), self.r(s));
                self.emit(
                    t,
                    Fx {
                        read: 0,
                        def: C | Z,
                        undef: ALL & !(C | Z),
                    },
                )
            }
            60 => {
                let s = *self.rng.pick(&[2u8, 4, 8]);
                let t = format!("popcnt{} {},{}", suffix(s), self.r(s), self.r(s));
                self.emit(
                    t,
                    Fx {
                        read: 0,
                        def: ALL,
                        undef: 0,
                    },
                )
            }
            61..=64 => {
                let cc = *self.rng.pick(&[
                    "o", "no", "b", "ae", "e", "ne", "be", "a", "s", "ns", "p", "np", "l", "ge",
                    "le", "g",
                ]);
                let read = match cc {
                    "o" | "no" => O,
                    "b" | "ae" => C,
                    "e" | "ne" => Z,
                    "be" | "a" => C | Z,
                    "s" | "ns" => S,
                    "p" | "np" => P,
                    "l" | "ge" => S | O,
                    _ => S | O | Z,
                };
                let t = match self.rng.below(3) {
                    0 => format!("set{cc} {}", self.r(1)),
                    1 => {
                        let s = *self.rng.pick(&[2u8, 4, 8]);
                        format!("cmov{cc} {},{}", self.r(s), self.r(s))
                    }
                    _ => {
                        // forward branch over one instruction
                        if self.undef & read != 0 {
                            return false;
                        }
                        let l = self.labels;
                        self.labels += 1;
                        self.out.push(format!("j{cc} L{l}"));
                        let before = self.undef;
                        let mut tries = 0;
                        while !self.one() && tries < 10 {
                            tries += 1;
                        }
                        self.undef |= before;
                        self.out.push(format!("L{l}:"));
                        return true;
                    }
                };
                self.emit(
                    t,
                    Fx {
                        read,
                        def: 0,
                        undef: 0,
                    },
                )
            }
            65..=66 => {
                let a = self.r(8);
                let b = self.r(8);
                self.emit(format!("push {a}; pop {b}"), NONE)
            }
            67 => {
                let t = (*self.rng.pick(&["cbw", "cwde", "cdqe", "cwd", "cdq", "cqo"])).to_string();
                self.emit(t, NONE)
            }
            68 => {
                let s = *self.rng.pick(&[4u8, 8]);
                let t = format!("bswap {}", self.r(s));
                self.emit(t, NONE)
            }
            69..=70 => {
                let t = if self.rng.below(2) == 0 {
                    format!("xadd{sf} {},{}", self.r(s), self.r(s))
                } else {
                    format!("xchg{sf} {},{}", self.r(s), self.r(s))
                };
                let fx = if t.starts_with("xadd") {
                    Fx {
                        read: 0,
                        def: ALL,
                        undef: 0,
                    }
                } else {
                    NONE
                };
                self.emit(t, fx)
            }
            71 => {
                // CMPXCHG: Rosetta's non-ZF flags differ from hardware (see conformance.rs), and
                // Rosetta 2 gives a wrong result for CMPXCHG on EAX/EDX right after a one-operand MUL wrote
                // RDX:RAX (probe `mulq %r9; cmpxchgl %ecx,%edx; imul %r11d`), so
                // neither operand is RAX/RDX here.
                let mut pick = || loop {
                    let d = *self.rng.pick(&REGS);
                    if d != "dx" && d != "ax" {
                        break reg(d, s);
                    }
                };
                let (src, dst) = (pick(), pick());
                // 32-bit: Rosetta zero-extends RAX even when the comparison succeeds; hardware
                // writes the accumulator only on failure (SDM pseudocode).
                if s == 4 {
                    return false;
                }
                let t = format!("cmpxchg{sf} {src},{dst}");
                self.emit(
                    t,
                    Fx {
                        read: 0,
                        def: Z,
                        undef: ALL & !Z,
                    },
                )
            }
            72 => {
                let op = *self.rng.pick(&["stc", "clc", "cmc"]);
                let fx = if op == "cmc" {
                    Fx {
                        read: C,
                        def: C,
                        undef: 0,
                    }
                } else {
                    Fx {
                        read: 0,
                        def: C,
                        undef: 0,
                    }
                };
                self.emit(op.into(), fx)
            }
            73 => self.emit(
                "lahf; sahf".into(),
                Fx {
                    read: ALL & !O,
                    def: 0,
                    undef: 0,
                },
            ),
            74 => {
                if self.string_ops >= 4 {
                    return false;
                }
                self.string_ops += 1;
                let t = format!("{}{}", self.rng.pick(&["movs", "stos", "lods"]), suffix(s));
                self.emit(t, NONE)
            }
            79..=80 => {
                // SHLD / SHRD (32/64-bit) by an immediate or CL
                let s = *self.rng.pick(&[4u8, 8]);
                let op = *self.rng.pick(&["shld", "shrd"]);
                let src = self.r(s);
                let d = if self.rng.below(4) == 0 {
                    self.mem(1)
                } else {
                    self.r(s)
                };
                let cnt = if self.rng.below(2) == 0 {
                    String::from("%cl")
                } else {
                    format!("${}", 1 + self.rng.below(s as u64 * 8 - 1))
                };
                if d.contains("cx") {
                    return false;
                }
                self.emit(
                    format!("{op}{} {cnt},{src},{d}", suffix(s)),
                    Fx {
                        read: 0,
                        def: 0,
                        undef: O | A | C,
                    },
                )
            }
            75..=78 => {
                // locked read-modify-writes of memory and CMPXCHG / XADD / XCHG with a memory
                // operand (the JIT's LSE atomics); a third are misaligned (the
                // interpreter path), within a cache line: Rosetta loses the store of a
                // successful LOCK CMPXCHGW that straddles two lines when it runs in a loop
                let m = if self.rng.below(3) == 0 {
                    let m16 = self.mem(16);
                    let (disp, rest) = m16.split_once('(').expect("disp(%base)");
                    format!("{}({rest}", disp.parse::<i64>().expect("disp") + 1)
                } else {
                    self.mem(s as i64)
                };
                match self.rng.below(5) {
                    0 => {
                        // as in the register case: no 32-bit form (Rosetta zero-extends RAX on
                        // success), ZF only, and neither RAX nor RDX as the source
                        if s == 4 {
                            return false;
                        }
                        let src = loop {
                            let r = *self.rng.pick(&REGS);
                            if r != "dx" && r != "ax" {
                                break reg(r, s);
                            }
                        };
                        let fx = Fx {
                            read: 0,
                            def: Z,
                            undef: ALL & !Z,
                        };
                        self.emit(format!("lock cmpxchg{sf} {src},{m}"), fx)
                    }
                    1 => {
                        let r = self.r(s);
                        let fx = Fx {
                            read: 0,
                            def: ALL,
                            undef: 0,
                        };
                        self.emit(format!("lock xadd{sf} {r},{m}"), fx)
                    }
                    2 => {
                        let r = self.r(s);
                        self.emit(format!("xchg{sf} {r},{m}"), NONE)
                    }
                    3 => {
                        let op = *self.rng.pick(&["add", "sub", "and", "or", "xor"]);
                        let fx = if matches!(op, "and" | "or" | "xor") {
                            Fx {
                                read: 0,
                                def: ALL & !A,
                                undef: A,
                            }
                        } else {
                            Fx {
                                read: 0,
                                def: ALL,
                                undef: 0,
                            }
                        };
                        let a = if self.rng.below(2) == 0 {
                            self.r(s)
                        } else {
                            format!("${}", self.imm(s))
                        };
                        self.emit(format!("lock {op}{sf} {a},{m}"), fx)
                    }
                    _ => {
                        let op = *self.rng.pick(&["inc", "dec"]);
                        let fx = Fx {
                            read: 0,
                            def: ALL & !C,
                            undef: 0,
                        };
                        self.emit(format!("lock {op}{sf} {m}"), fx)
                    }
                }
            }
            81..=99 => self.sse(),
            _ => false,
        }
    }

    fn sse(&mut self) -> bool {
        let x = self.xmm();
        let y = self.xmm();
        let src = if self.rng.below(4) == 0 {
            self.mem(16)
        } else {
            y.clone()
        };
        let k = self.rng.below(12);
        let t = match k {
            0 => {
                let op = *self.rng.pick(&[
                    "paddb",
                    "paddw",
                    "paddd",
                    "paddq",
                    "psubb",
                    "psubw",
                    "psubd",
                    "psubq",
                    "paddsb",
                    "paddsw",
                    "paddusb",
                    "paddusw",
                    "psubsb",
                    "psubsw",
                    "psubusb",
                    "psubusw",
                    "pcmpeqb",
                    "pcmpeqw",
                    "pcmpeqd",
                    "pcmpgtb",
                    "pcmpgtw",
                    "pcmpgtd",
                    "pmullw",
                    "pmulhw",
                    "pmulhuw",
                    "pmuludq",
                    "pmaddwd",
                    "pminub",
                    "pmaxub",
                    "pminsw",
                    "pmaxsw",
                    "pavgb",
                    "pavgw",
                    "psadbw",
                    "punpcklbw",
                    "punpcklwd",
                    "punpckldq",
                    "punpcklqdq",
                    "punpckhbw",
                    "punpckhwd",
                    "punpckhdq",
                    "punpckhqdq",
                    "packsswb",
                    "packssdw",
                    "packuswb",
                    "pand",
                    "pandn",
                    "por",
                    "pxor",
                    "psllw",
                    "pslld",
                    "psllq",
                    "psrlw",
                    "psrld",
                    "psrlq",
                    "psraw",
                    "psrad",
                ]);
                format!("{op} {src},{x}")
            }
            1 => {
                let op = *self.rng.pick(&[
                    "addps",
                    "subps",
                    "mulps",
                    "divps",
                    "minps",
                    "maxps",
                    "sqrtps",
                    "addpd",
                    "subpd",
                    "mulpd",
                    "divpd",
                    "minpd",
                    "maxpd",
                    "sqrtpd",
                    "andps",
                    "andnps",
                    "orps",
                    "xorps",
                    "andpd",
                    "xorpd",
                    "unpcklps",
                    "unpckhps",
                    "unpcklpd",
                    "unpckhpd",
                    // SSE3
                    "movddup",
                    "movsldup",
                    "movshdup",
                    "addsubps",
                    "addsubpd",
                    "haddps",
                    "haddpd",
                    "hsubps",
                    "hsubpd",
                    // SSSE3
                    "pshufb",
                    "phaddw",
                    "phaddd",
                    "phaddsw",
                    "pmaddubsw",
                    "phsubw",
                    "phsubd",
                    "phsubsw",
                    "psignb",
                    "psignw",
                    "psignd",
                    "pmulhrsw",
                    "pabsb",
                    "pabsw",
                    "pabsd",
                ]);
                format!("{op} {src},{x}")
            }
            2 => {
                let op = *self.rng.pick(&[
                    "addss", "subss", "mulss", "divss", "minss", "maxss", "sqrtss", "addsd",
                    "subsd", "mulsd", "divsd", "minsd", "maxsd", "sqrtsd",
                ]);
                format!(
                    "{op} {},{x}",
                    if src.contains('(') { self.mem(8) } else { y }
                )
            }
            3 => {
                let op = *self
                    .rng
                    .pick(&["pshufd", "pshufhw", "pshuflw", "shufps", "shufpd"]);
                format!("{op} ${},{src},{x}", self.rng.below(256))
            }
            4 => {
                let op = *self.rng.pick(&[
                    "psllw", "pslld", "psllq", "psrlw", "psrld", "psrlq", "psraw", "psrad",
                    "pslldq", "psrldq",
                ]);
                format!("{op} ${},{x}", self.rng.below(70))
            }
            5 => {
                let op = *self.rng.pick(&[
                    "cvtdq2ps",
                    "cvtps2dq",
                    "cvttps2dq",
                    "cvtpd2dq",
                    "cvttpd2dq",
                    "cvtpd2ps",
                ]);
                format!("{op} {src},{x}")
            }
            6 => {
                let op = *self
                    .rng
                    .pick(&["cvtdq2pd", "cvtps2pd", "cvtss2sd", "cvtsd2ss"]);
                format!("{op} {y},{x}")
            }
            7 => {
                let s = *self.rng.pick(&[4u8, 8]);
                match self.rng.below(4) {
                    0 => format!("cvtsi2sd{} {},{x}", suffix(s), self.r(s)),
                    1 => format!("cvtsi2ss{} {},{x}", suffix(s), self.r(s)),
                    2 => format!(
                        "{} {y},{}",
                        self.rng
                            .pick(&["cvttsd2si", "cvtsd2si", "cvttss2si", "cvtss2si"]),
                        self.r(s)
                    ),
                    _ => format!("mov{} {},{x}", if s == 4 { "d" } else { "q" }, self.r(s)),
                }
            }
            8 => {
                let op = *self.rng.pick(&["comiss", "ucomiss", "comisd", "ucomisd"]);
                return self.emit(
                    format!("{op} {y},{x}"),
                    Fx {
                        read: 0,
                        def: ALL,
                        undef: 0,
                    },
                );
            }
            9 => {
                let op = *self.rng.pick(&["cmpps", "cmppd", "cmpss", "cmpsd"]);
                format!("{op} ${},{y},{x}", self.rng.below(8))
            }
            10 => match self.rng.below(6) {
                0 => format!("movdqu {src},{x}"),
                1 => format!("movdqa {},{x}", self.mem(16)),
                2 => format!("movups {x},{}", self.mem(1)),
                3 => format!("movq {y},{x}"),
                4 => format!("movss {},{x}", self.mem(1)),
                _ => format!("movsd {x},{}", self.mem(1)),
            },
            _ => {
                let op = *self.rng.pick(&["pmovmskb", "movmskps", "movmskpd"]);
                format!("{op} {y},{}", self.r(4))
            }
        };
        self.emit(t, NONE)
    }
}

/// Does a host signal under Rosetta correspond to the emulator's fault?
fn fault_matches(sig: i32, f: vmmate_x86::Fault) -> bool {
    use vmmate_x86::Fault::*;
    matches!(
        (sig, f),
        (8, DivideError) | (4, InvalidOpcode) | (5, Breakpoint) | (10 | 11, GeneralProtection)
    )
}

/// Generate one snippet: (source, defined-flags mask at the end).
fn snippet(rng: &mut Rng) -> (String, u64) {
    let initial_undef = 0;
    let looped = rng.below(10) < 3;
    let mut g = Gen {
        rng,
        out: Vec::new(),
        undef: initial_undef,
        labels: 0,
        string_ops: 0,
    };
    if looped {
        // A 3-iteration loop around the body (counter in memory the body never addresses);
        // the body starts with a full flag write so every iteration sees defined flags.
        g.out.push("movl $3,0xe80(%rbx)".into());
        g.out.push("Ltop:".into());
        g.out.push("cmp %r8,%r9".into());
        g.undef = 0;
    }
    let n = 8 + g.rng.below(16);
    let mut emitted = 0;
    let mut tries = 0;
    while emitted < n && tries < 200 {
        tries += 1;
        if g.one() {
            emitted += 1;
        }
    }
    if looped {
        g.out.push("decl 0xe80(%rbx)".into());
        g.out.push("jnz Ltop".into());
        g.undef &= fl::CF; // DEC defines everything but CF
    }
    let mask = (ALL & !g.undef) | fl::DF;
    (g.out.join("\n"), mask)
}

/// FNV-1a over the masked result (MXCSR separately: its DE bit is compared only where the
/// emulator tracks it).
/// Pointers into the test window count relative to it (at its usual 0x74_0000_0000), so the
/// digests do not depend on where this process could map it.
fn digest(r: &(testkit::Snap, Vec<u8>), mask: u64) -> u64 {
    let base = testkit::window().code;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut put = |v: u64| {
        let v = if (base..base + 0x30_0000).contains(&v) {
            v - base + 0x74_0000_0000
        } else {
            v
        };
        for b in v.to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    for g in r.0.gpr {
        put(g);
    }
    put(r.0.rflags & mask);
    for x in r.0.xmm {
        put(x[0]);
        put(x[1]);
    }
    for c in r.1.chunks(8) {
        let mut b = [0u8; 8];
        b[..c.len()].copy_from_slice(c);
        put(u64::from_le_bytes(b));
    }
    h
}

fn golden_path(seed: u64, cases: u64) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(format!("random-{seed}-{cases}.txt"))
}

/// One fixture line: Ok((digest, mxcsr)) or Err(signal).
fn golden_line(l: &str) -> Option<Result<(u64, u64), i32>> {
    let mut p = l.split_whitespace().skip(1);
    let a = p.next()?;
    if let Some(s) = a.strip_prefix('S') {
        return s.parse().ok().map(Err);
    }
    let d = u64::from_str_radix(a, 16).ok()?;
    let m = u64::from_str_radix(p.next()?, 16).ok()?;
    Some(Ok((d, m)))
}

#[test]
fn random_streams_match_rosetta() {
    let cases: u64 = std::env::var("VMMATE_X86_FUZZ")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(400);
    let seed0: u64 = std::env::var("VMMATE_X86_FUZZ_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0x5eed);
    let _g = testkit::lock();
    let record = std::env::var("VMMATE_X86_GOLDEN").as_deref() == Ok("record");
    let mut oracle = if std::env::var("VMMATE_X86_GOLDEN").as_deref() == Ok("check") {
        None
    } else {
        Oracle::start()
    };
    let golden: Option<Vec<Result<(u64, u64), i32>>> = if oracle.is_none() {
        let Ok(text) = std::fs::read_to_string(golden_path(seed0, cases)) else {
            // (loudly: a fuzz run that compared nothing must not pass; a machine without
            // Rosetta says so with VMMATE_X86_ORACLE_OPTIONAL=1)
            let why = format!(
                "x86 oracle not available (needs Rosetta and the x86_64-apple-darwin target; oracle path {:?}) and no golden data for seed {seed0} x {cases}",
                testkit::oracle_path()
            );
            assert!(
                std::env::var("VMMATE_X86_ORACLE_OPTIONAL").as_deref() == Ok("1"),
                "{why}"
            );
            eprintln!("SKIP: {why}");
            return;
        };
        Some(text.lines().filter_map(golden_line).collect())
    } else {
        None
    };
    let mut recorded = Vec::new();
    // Rosetta flips the sign of some NaNs in the SSE3 horizontal ops (x86 does not; the
    // emulator follows x86): compare against Rosetta's behaviour here, see tests/nan_hops.rs.
    // Golden data holds x86's results: no quirk then.
    vmmate_x86::interp::ROSETTA_HOP_NAN_QUIRK
        .store(oracle.is_some(), std::sync::atomic::Ordering::Relaxed);
    let mut rng = Rng(seed0);
    let mut sources = Vec::new();
    for _ in 0..cases {
        sources.push(snippet(&mut rng));
    }
    // One clang invocation for every snippet; labels are made unique per snippet.
    let mut src = String::new();
    for (k, (s, _)) in sources.iter().enumerate() {
        // generated text has no capital L other than branch labels
        src += &format!(
            "_c{k}:\n{}\n",
            s.replace("; ", "\n").replace('L', &format!("L{k}_"))
        );
    }
    src += "_cend:\n";
    let obj = testkit::assemble(&src).expect("assemble random snippets");
    let modes = [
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
        (
            "jit-tso-rcpc",
            Mode::Jit,
            Config {
                tso: Tso::Rcpc,
                ..Config::default()
            },
        ),
        (
            "jit-interp-only",
            Mode::Jit,
            Config {
                interp_only: true,
                ..Config::default()
            },
        ),
        // NZCV-CARRIER: every block edge in host NZCV
        (
            "jit-carrier",
            Mode::Jit,
            Config {
                nzcv_carrier: true,
                ..Config::default()
            },
        ),
    ];
    let mut failures = Vec::new();
    // VMMATE_X86_FUZZ_SHOW=<k>: print snippet k before running it (finding a hang)
    let show: Option<usize> = std::env::var("VMMATE_X86_FUZZ_SHOW")
        .ok()
        .and_then(|v| v.parse().ok());
    for (k, (text, mask)) in sources.iter().enumerate() {
        if show == Some(k) {
            eprintln!("snippet {k}:\n{text}");
        }
        let code = obj.func(&format!("c{k}"));
        let mut r2 = Rng(seed0 ^ ((k as u64 + 1) * 0x9e37_79b9));
        let data: Vec<u8> = (0..4096).map(|_| r2.u64() as u8).collect();
        let snap = testkit::random_snap(&mut r2, data.len() as u64);
        if let Some(g) = &golden {
            let Some(want) = g.get(k) else {
                failures.push(format!("case {k}: no golden line"));
                break;
            };
            for (mname, mode, cfg) in modes {
                let case = Case {
                    name: "random",
                    code,
                    data: &data,
                    snap,
                    flag_mask: *mask,
                };
                let res = testkit::run_emulated(&case, mode, cfg);
                let bad = match (want, &res) {
                    (Ok((d, mx)), Ok(got)) => {
                        let mx_mask = if got.0.mxcsr & testkit::NO_DE != 0 {
                            0xfffd
                        } else {
                            0xffff
                        };
                        digest(got, *mask) != *d || (got.0.mxcsr ^ mx) & mx_mask != 0
                    }
                    (Err(sig), Err(f)) => !fault_matches(*sig, *f),
                    _ => true,
                };
                if bad {
                    failures.push(format!(
                        "case {k} [{mname}] differs from golden data (seed {seed0}):\n{text}"
                    ));
                }
            }
            if failures.len() > 8 {
                break;
            }
            continue;
        }
        let oracle = oracle.as_mut().expect("oracle or golden data");
        let want = oracle.run(code, &data, &snap);
        if record {
            recorded.push(match &want {
                Err(sig) => format!("{k} S{sig}"),
                Ok(w) => {
                    // x86's result where Rosetta deviates: the interpreter without the quirk
                    // differs from Rosetta only in a NaN's sign
                    vmmate_x86::interp::ROSETTA_HOP_NAN_QUIRK
                        .store(false, std::sync::atomic::Ordering::Relaxed);
                    let case = Case {
                        name: "random",
                        code,
                        data: &data,
                        snap,
                        flag_mask: *mask,
                    };
                    let x86 = testkit::run_emulated(&case, Mode::Interp, Config::default());
                    vmmate_x86::interp::ROSETTA_HOP_NAN_QUIRK
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    match x86 {
                        Ok(x)
                            if !testkit::diff(w, &x, *mask).is_empty()
                                && testkit::diff_with(w, &x, *mask, true).is_empty() =>
                        {
                            format!(
                                "{k} {:016x} {:04x} x86-hsub-nan",
                                digest(&x, *mask),
                                w.0.mxcsr & 0xffff
                            )
                        }
                        _ => format!("{k} {:016x} {:04x}", digest(w, *mask), w.0.mxcsr & 0xffff),
                    }
                }
            });
        }
        for (mname, mode, cfg) in modes {
            let case = Case {
                name: "random",
                code,
                data: &data,
                snap,
                flag_mask: *mask,
            };
            let res = testkit::run_emulated(&case, mode, cfg);
            let d = match (&want, res) {
                (Ok(w), Ok(got)) => testkit::diff(w, &got, *mask),
                (Err(sig), Ok(_)) => format!("  oracle signal {sig}, emulator completed\n"),
                (Ok(_), Err(f)) => format!("  emulator fault {f:?}, oracle completed\n"),
                (Err(sig), Err(f)) => {
                    if fault_matches(*sig, f) {
                        String::new()
                    } else {
                        format!("  oracle signal {sig}, emulator fault {f:?}\n")
                    }
                }
            };
            if !d.is_empty() {
                failures.push(format!("case {k} [{mname}]\n{text}\n{d}"));
            }
        }
        if failures.len() > 8 {
            break;
        }
    }
    if record && failures.is_empty() {
        let p = golden_path(seed0, cases);
        std::fs::create_dir_all(p.parent().unwrap()).expect("golden dir");
        std::fs::write(&p, recorded.join("\n") + "\n").expect("write golden data");
        eprintln!("recorded {}", p.display());
    }
    eprintln!(
        "{} random snippets (seed {seed0:#x}), {} mismatches{}",
        sources.len(),
        failures.len(),
        if golden.is_some() {
            " (golden data, no Rosetta)"
        } else {
            ""
        }
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
