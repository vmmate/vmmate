//! D3D9 shader token format (vs/ps 1.1-3.0): opcodes, register types, modifiers and the
//! per-version operand counts.
//!
//! Layout (D3D9 "shader code tokens"):
//! - version: `0xFFFE0000 | major << 8 | minor` (vertex), `0xFFFF....` (pixel);
//! - instruction: opcode (bits 0-15), controls (16-23: comparison or texld flavour),
//!   length in tokens (24-27, SM2+ only), predicated (28), co-issue (30, ps_1_x);
//! - comment: opcode 0xFFFE, size in tokens (bits 16-30); end: `0x0000FFFF`;
//! - parameter (bit 31 set): register number (0-10), register type (28-30 | 11-12 << 3),
//!   relative addressing (13; SM2+ follows with an address token, vs_1_1 uses `a0.x`),
//!   then destination: write mask (16-19), result modifiers (20-23), shift (24-27);
//!   source: swizzle (16-23, 2 bits per lane), source modifier (24-27).
//!
//! The tables are complete even where the translator does not name every entry.
#![allow(
    dead_code,
    reason = "complete token tables; the translator does not name every entry"
)]

/// Instruction opcodes.
pub mod op {
    pub const NOP: u16 = 0;
    pub const MOV: u16 = 1;
    pub const ADD: u16 = 2;
    pub const SUB: u16 = 3;
    pub const MAD: u16 = 4;
    pub const MUL: u16 = 5;
    pub const RCP: u16 = 6;
    pub const RSQ: u16 = 7;
    pub const DP3: u16 = 8;
    pub const DP4: u16 = 9;
    pub const MIN: u16 = 10;
    pub const MAX: u16 = 11;
    pub const SLT: u16 = 12;
    pub const SGE: u16 = 13;
    pub const EXP: u16 = 14;
    pub const LOG: u16 = 15;
    pub const LIT: u16 = 16;
    pub const DST: u16 = 17;
    pub const LRP: u16 = 18;
    pub const FRC: u16 = 19;
    pub const M4X4: u16 = 20;
    pub const M4X3: u16 = 21;
    pub const M3X4: u16 = 22;
    pub const M3X3: u16 = 23;
    pub const M3X2: u16 = 24;
    pub const CALL: u16 = 25;
    pub const CALLNZ: u16 = 26;
    pub const LOOP: u16 = 27;
    pub const RET: u16 = 28;
    pub const ENDLOOP: u16 = 29;
    pub const LABEL: u16 = 30;
    pub const DCL: u16 = 31;
    pub const POW: u16 = 32;
    pub const CRS: u16 = 33;
    pub const SGN: u16 = 34;
    pub const ABS: u16 = 35;
    pub const NRM: u16 = 36;
    pub const SINCOS: u16 = 37;
    pub const REP: u16 = 38;
    pub const ENDREP: u16 = 39;
    pub const IF: u16 = 40;
    pub const IFC: u16 = 41;
    pub const ELSE: u16 = 42;
    pub const ENDIF: u16 = 43;
    pub const BREAK: u16 = 44;
    pub const BREAKC: u16 = 45;
    pub const MOVA: u16 = 46;
    pub const DEFB: u16 = 47;
    pub const DEFI: u16 = 48;
    pub const TEXCOORD: u16 = 64;
    pub const TEXKILL: u16 = 65;
    pub const TEX: u16 = 66;
    pub const TEXBEM: u16 = 67;
    pub const TEXBEML: u16 = 68;
    pub const TEXREG2AR: u16 = 69;
    pub const TEXREG2GB: u16 = 70;
    pub const TEXM3X2PAD: u16 = 71;
    pub const TEXM3X2TEX: u16 = 72;
    pub const TEXM3X3PAD: u16 = 73;
    pub const TEXM3X3TEX: u16 = 74;
    pub const TEXM3X3DIFF: u16 = 75;
    pub const TEXM3X3SPEC: u16 = 76;
    pub const TEXM3X3VSPEC: u16 = 77;
    pub const EXPP: u16 = 78;
    pub const LOGP: u16 = 79;
    pub const CND: u16 = 80;
    pub const DEF: u16 = 81;
    pub const TEXREG2RGB: u16 = 82;
    pub const TEXDP3TEX: u16 = 83;
    pub const TEXM3X2DEPTH: u16 = 84;
    pub const TEXDP3: u16 = 85;
    pub const TEXM3X3: u16 = 86;
    pub const TEXDEPTH: u16 = 87;
    pub const CMP: u16 = 88;
    pub const BEM: u16 = 89;
    pub const DP2ADD: u16 = 90;
    pub const DSX: u16 = 91;
    pub const DSY: u16 = 92;
    pub const TEXLDD: u16 = 93;
    pub const SETP: u16 = 94;
    pub const TEXLDL: u16 = 95;
    pub const BREAKP: u16 = 96;
    pub const PHASE: u16 = 0xfffd;
    pub const COMMENT: u16 = 0xfffe;
    pub const END: u16 = 0xffff;
}

/// Register types (D3DSHADER_PARAM_REGISTER_TYPE).
pub mod rt {
    pub const TEMP: u8 = 0;
    pub const INPUT: u8 = 1;
    pub const CONST: u8 = 2;
    /// `a0` in vertex shaders, `t#` in pixel shaders.
    pub const ADDR: u8 = 3;
    pub const TEXTURE: u8 = 3;
    /// oPos (0), oFog (1), oPts (2).
    pub const RASTOUT: u8 = 4;
    /// oD0, oD1.
    pub const ATTROUT: u8 = 5;
    /// oT# (vs_1_1..2_x), o# (vs_3_0).
    pub const OUTPUT: u8 = 6;
    pub const CONSTINT: u8 = 7;
    pub const COLOROUT: u8 = 8;
    pub const DEPTHOUT: u8 = 9;
    pub const SAMPLER: u8 = 10;
    pub const CONST2: u8 = 11;
    pub const CONST3: u8 = 12;
    pub const CONST4: u8 = 13;
    pub const CONSTBOOL: u8 = 14;
    pub const LOOP: u8 = 15;
    pub const TEMPFLOAT16: u8 = 16;
    /// vPos (0), vFace (1).
    pub const MISCTYPE: u8 = 17;
    pub const LABEL: u8 = 18;
    pub const PREDICATE: u8 = 19;
}

/// Source modifiers (D3DSHADER_PARAM_SRCMOD_TYPE).
pub mod sm {
    pub const NONE: u8 = 0;
    pub const NEG: u8 = 1;
    pub const BIAS: u8 = 2;
    pub const BIASNEG: u8 = 3;
    pub const SIGN: u8 = 4;
    pub const SIGNNEG: u8 = 5;
    pub const COMP: u8 = 6;
    pub const X2: u8 = 7;
    pub const X2NEG: u8 = 8;
    pub const DZ: u8 = 9;
    pub const DW: u8 = 10;
    pub const ABS: u8 = 11;
    pub const ABSNEG: u8 = 12;
    pub const NOT: u8 = 13;
}

/// Comparison in the controls of ifc / breakc / setp (D3DSHADER_COMPARISON).
pub mod cmp {
    pub const GT: u8 = 1;
    pub const EQ: u8 = 2;
    pub const GE: u8 = 3;
    pub const LT: u8 = 4;
    pub const NE: u8 = 5;
    pub const LE: u8 = 6;
}

/// texld controls (SM2+): 1 = project (texldp), 2 = bias (texldb).
pub const TEXLD_PROJECT: u8 = 1;
pub const TEXLD_BIAS: u8 = 2;

/// Sampler texture types in a `dcl` usage token (bits 27-30).
pub mod tex {
    pub const UNKNOWN: u8 = 0;
    pub const T2D: u8 = 2;
    pub const CUBE: u8 = 3;
    pub const VOLUME: u8 = 4;
}

/// Operand counts (destinations, sources) of an opcode for a shader version, as the
/// D3D9 runtime defines them; None for an opcode the version does not have. `def`,
/// `defi`, `defb` and `dcl` read their special tokens separately and report (1, 0).
pub fn counts(opcode: u16, vertex: bool, major: u8, minor: u8) -> Option<(u8, u8)> {
    use op::*;
    let ps = !vertex;
    let v = u16::from(major) << 8 | u16::from(minor);
    Some(match opcode {
        NOP | RET | ENDLOOP | ENDREP | ELSE | ENDIF | BREAK => (0, 0),
        PHASE if ps && v == 0x104 => (0, 0),
        MOV | RCP | RSQ | EXP | LOG | FRC | ABS | NRM | MOVA | EXPP | LOGP | LIT | DSX | DSY => {
            (1, 1)
        }
        ADD | SUB | MUL | DP3 | DP4 | MIN | MAX | SLT | SGE | DST | POW | CRS | M4X4 | M4X3
        | M3X4 | M3X3 | M3X2 | SETP | TEXLDL | BEM => (1, 2),
        MAD | LRP | CMP | CND | DP2ADD => (1, 3),
        TEXLDD => (1, 4),
        SGN | SINCOS if major < 3 => (1, 3),
        SGN | SINCOS => (1, 1),
        CALL | LABEL | REP | IF | BREAKP => (0, 1),
        CALLNZ | LOOP | IFC | BREAKC => (0, 2),
        DCL | DEF | DEFI | DEFB => (1, 0),
        TEXKILL if ps => (1, 0),
        TEXCOORD | TEX if ps && v < 0x104 => (1, 0),
        TEXCOORD if ps && v == 0x104 => (1, 1),
        TEX if ps && v == 0x104 => (1, 1),
        TEX if ps => (1, 2),
        TEXDEPTH if ps => (1, 0),
        TEXBEM | TEXBEML | TEXREG2AR | TEXREG2GB | TEXREG2RGB | TEXM3X2PAD | TEXM3X2TEX
        | TEXM3X3PAD | TEXM3X3TEX | TEXM3X3DIFF | TEXM3X3VSPEC | TEXDP3TEX | TEXM3X2DEPTH
        | TEXDP3 | TEXM3X3
            if ps && major == 1 =>
        {
            (1, 1)
        }
        TEXM3X3SPEC if ps && major == 1 => (1, 2),
        _ => return None,
    })
}

/// Mnemonic for error messages.
pub fn name(opcode: u16) -> &'static str {
    use op::*;
    match opcode {
        NOP => "nop",
        MOV => "mov",
        ADD => "add",
        SUB => "sub",
        MAD => "mad",
        MUL => "mul",
        RCP => "rcp",
        RSQ => "rsq",
        DP3 => "dp3",
        DP4 => "dp4",
        MIN => "min",
        MAX => "max",
        SLT => "slt",
        SGE => "sge",
        EXP => "exp",
        LOG => "log",
        LIT => "lit",
        DST => "dst",
        LRP => "lrp",
        FRC => "frc",
        M4X4 => "m4x4",
        M4X3 => "m4x3",
        M3X4 => "m3x4",
        M3X3 => "m3x3",
        M3X2 => "m3x2",
        CALL => "call",
        CALLNZ => "callnz",
        LOOP => "loop",
        RET => "ret",
        ENDLOOP => "endloop",
        LABEL => "label",
        DCL => "dcl",
        POW => "pow",
        CRS => "crs",
        SGN => "sgn",
        ABS => "abs",
        NRM => "nrm",
        SINCOS => "sincos",
        REP => "rep",
        ENDREP => "endrep",
        IF => "if",
        IFC => "ifc",
        ELSE => "else",
        ENDIF => "endif",
        BREAK => "break",
        BREAKC => "breakc",
        MOVA => "mova",
        DEFB => "defb",
        DEFI => "defi",
        TEXCOORD => "texcoord",
        TEXKILL => "texkill",
        TEX => "tex",
        TEXBEM => "texbem",
        TEXBEML => "texbeml",
        TEXREG2AR => "texreg2ar",
        TEXREG2GB => "texreg2gb",
        TEXM3X2PAD => "texm3x2pad",
        TEXM3X2TEX => "texm3x2tex",
        TEXM3X3PAD => "texm3x3pad",
        TEXM3X3TEX => "texm3x3tex",
        TEXM3X3DIFF => "texm3x3diff",
        TEXM3X3SPEC => "texm3x3spec",
        TEXM3X3VSPEC => "texm3x3vspec",
        EXPP => "expp",
        LOGP => "logp",
        CND => "cnd",
        DEF => "def",
        TEXREG2RGB => "texreg2rgb",
        TEXDP3TEX => "texdp3tex",
        TEXM3X2DEPTH => "texm3x2depth",
        TEXDP3 => "texdp3",
        TEXM3X3 => "texm3x3",
        TEXDEPTH => "texdepth",
        CMP => "cmp",
        BEM => "bem",
        DP2ADD => "dp2add",
        DSX => "dsx",
        DSY => "dsy",
        TEXLDD => "texldd",
        SETP => "setp",
        TEXLDL => "texldl",
        BREAKP => "breakp",
        PHASE => "phase",
        _ => "?",
    }
}
