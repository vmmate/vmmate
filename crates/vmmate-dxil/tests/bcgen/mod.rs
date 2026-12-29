//! A small DXIL bitcode editor for structure-aware tests: takes a DXC-compiled host shader,
//! replaces its entry function's body with generated records (unabbreviated) and optionally
//! inserts an extra module-level constants block, and wraps the result in a fresh container.
//! This puts shapes DXC never emits (65k-way switches, constant-GEP DAGs) through the whole
//! `translate` pipeline: container, bitstream, IR, metadata, structurizer and emitter.

#![allow(dead_code, reason = "each test binary uses a subset")]

use std::path::PathBuf;

use vmmate_dxil::bitstream::{self, Block, Entry};
use vmmate_dxil::container::Container;
use vmmate_dxil::ir::{self, Type, TypeId, ValueKind};

const MODULE_BLOCK: u32 = 8;
const CONSTANTS_BLOCK: u32 = 11;
const FUNCTION_BLOCK: u32 = 12;

/// An LLVM bitstream writer (bits fill each byte from its least significant bit).
#[derive(Default)]
pub struct W {
    pub out: Vec<u8>,
    cur: u64,
    n: u32,
}

impl W {
    pub fn emit(&mut self, v: u64, w: u32) {
        assert!(w <= 32);
        self.cur |= (v & ((1u64 << w) - 1)) << self.n;
        self.n += w;
        while self.n >= 8 {
            self.out.push(self.cur as u8);
            self.cur >>= 8;
            self.n -= 8;
        }
    }

    pub fn vbr(&mut self, mut v: u64, w: u32) {
        let hi = 1u64 << (w - 1);
        while v >= hi {
            self.emit((v & (hi - 1)) | hi, w);
            v >>= w - 1;
        }
        self.emit(v, w);
    }

    pub fn align32(&mut self) {
        if self.n > 0 {
            self.emit(0, 8 - self.n);
        }
        while !self.out.len().is_multiple_of(4) {
            self.out.push(0);
        }
    }

    /// An unabbreviated record (abbreviation ID 3).
    pub fn record(&mut self, width: u32, code: u64, ops: &[u64]) {
        self.emit(3, width);
        self.vbr(code, 6);
        self.vbr(ops.len() as u64, 6);
        for &o in ops {
            self.vbr(o, 6);
        }
    }

    /// A whole sub-block: ENTER_SUBBLOCK (in the enclosing `width`), the body written by
    /// `body` with abbreviation width `inner`, END_BLOCK, the length word patched in.
    pub fn block(&mut self, width: u32, id: u64, inner: u32, body: impl FnOnce(&mut W)) {
        self.emit(1, width);
        self.vbr(id, 8);
        self.vbr(u64::from(inner), 4);
        self.align32();
        let at = self.out.len();
        self.emit(0, 32);
        let mut b = W::default();
        body(&mut b);
        b.emit(0, inner);
        b.align32();
        let words = (b.out.len() / 4) as u32;
        self.out[at..at + 4].copy_from_slice(&words.to_le_bytes());
        self.out.extend_from_slice(&b.out);
    }

    /// The body of a block (records written by `body`), END_BLOCK and alignment included.
    pub fn body(inner: u32, body: impl FnOnce(&mut W)) -> Vec<u8> {
        let mut b = W::default();
        body(&mut b);
        b.emit(0, inner);
        b.align32();
        b.out
    }
}

/// Signed VBR operand encoding (constants).
pub fn signed(v: i64) -> u64 {
    if v >= 0 {
        (v as u64) << 1
    } else {
        ((v.unsigned_abs()) << 1) | 1
    }
}

/// A host shader: its bitcode, parsed module and the positions this editor needs.
pub struct Host {
    pub container: Vec<u8>,
    pub bc: Vec<u8>,
    pub module: ir::Module,
    /// Byte offset of the module block's body (its length word is the 4 bytes before).
    module_body: usize,
    /// Abbreviation width of the module block.
    pub module_width: u32,
    /// The entry function's body: byte range, abbreviation width.
    fn_body: std::ops::Range<usize>,
    pub fn_width: u32,
    /// Byte offset just after the last module-level constants block (word aligned).
    consts_end: usize,
}

pub fn corpus_file(rel: &str) -> Vec<u8> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/corpus")
        .join(rel);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

impl Host {
    pub fn new(container: Vec<u8>) -> Host {
        let c = Container::parse(&container).unwrap();
        let p = c.program().unwrap();
        let bc = p.bitcode.to_vec();
        let module = ir::parse_module(&bc).unwrap();
        let blocks = bitstream::parse(&bc).unwrap();
        let mb: &Block = blocks.iter().find(|b| b.id == MODULE_BLOCK).unwrap();
        let fns: Vec<&Block> = mb.blocks().filter(|b| b.id == FUNCTION_BLOCK).collect();
        assert_eq!(fns.len(), 1, "host shaders have one function body");
        let consts_end = mb
            .entries
            .iter()
            .filter_map(|e| match e {
                Entry::Block(b) if b.id == CONSTANTS_BLOCK => Some(b.body_bits.end / 8),
                _ => None,
            })
            .next_back()
            .unwrap();
        let f = fns[0];
        assert!(consts_end <= f.body_bits.start / 8 - 4);
        Host {
            container,
            module_body: mb.body_bits.start / 8,
            module_width: mb.abbrev_width,
            fn_body: f.body_bits.start / 8..f.body_bits.end / 8,
            fn_width: f.abbrev_width,
            consts_end,
            bc,
            module,
        }
    }

    pub fn ty(&self, t: &Type) -> TypeId {
        self.module
            .types
            .iter()
            .position(|x| x == t)
            .unwrap_or_else(|| panic!("host has no {t:?}")) as TypeId
    }

    /// The first global in address space `space`: (value id, pointer type).
    pub fn global(&self, space: u32) -> (u32, TypeId) {
        let (i, v) = self
            .module
            .values
            .iter()
            .enumerate()
            .find(|(_, v)| matches!(&v.kind, ValueKind::Global(g) if g.addrspace == space))
            .expect("host global");
        (i as u32, v.ty)
    }

    /// Number of module-level values (function-local ids start here, before any extra
    /// constants are inserted).
    pub fn module_values(&self) -> u32 {
        self.module.values.len() as u32
    }

    /// A new container: the host with `extra_consts` (a complete module-level block, written
    /// with [`W::block`] in `module_width`) inserted after its constants and the entry body
    /// replaced by `fn_body` (from [`W::body`] in `fn_width`).
    pub fn build(&self, extra_consts: &[u8], fn_body: &[u8]) -> Vec<u8> {
        assert!(extra_consts.len().is_multiple_of(4) && fn_body.len().is_multiple_of(4));
        let bc = &self.bc;
        let len_at = self.fn_body.start - 4;
        let mut out = Vec::with_capacity(bc.len() + extra_consts.len() + fn_body.len());
        out.extend_from_slice(&bc[..self.consts_end]);
        out.extend_from_slice(extra_consts);
        out.extend_from_slice(&bc[self.consts_end..len_at]);
        out.extend_from_slice(&((fn_body.len() / 4) as u32).to_le_bytes());
        out.extend_from_slice(fn_body);
        out.extend_from_slice(&bc[self.fn_body.end..]);
        // the module block's length word
        let ml = self.module_body - 4;
        let old = u32::from_le_bytes(bc[ml..ml + 4].try_into().unwrap()) as i64;
        let delta = (extra_consts.len() as i64 + fn_body.len() as i64
            - (self.fn_body.end - self.fn_body.start) as i64)
            / 4;
        out[ml..ml + 4].copy_from_slice(&((old + delta) as u32).to_le_bytes());
        self.wrap(&out)
    }

    /// A one-part (`DXIL`) unsigned container around `bc`, with the host's program version.
    fn wrap(&self, bc: &[u8]) -> Vec<u8> {
        let c = Container::parse(&self.container).unwrap();
        let dxil = c.part(b"DXIL").unwrap();
        let mut part = Vec::new();
        part.extend_from_slice(&dxil[0..4]); // program version
        part.extend_from_slice(&(((24 + bc.len()) / 4) as u32).to_le_bytes());
        part.extend_from_slice(&dxil[8..16]); // 'DXIL', DXIL version
        part.extend_from_slice(&16u32.to_le_bytes());
        part.extend_from_slice(&(bc.len() as u32).to_le_bytes());
        part.extend_from_slice(bc);
        let mut out = Vec::new();
        out.extend_from_slice(b"DXBC");
        out.extend_from_slice(&[0; 16]);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        let total = 32 + 4 + 8 + part.len();
        out.extend_from_slice(&(total as u32).to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&36u32.to_le_bytes());
        out.extend_from_slice(b"DXIL");
        out.extend_from_slice(&(part.len() as u32).to_le_bytes());
        out.extend_from_slice(&part);
        assert_eq!(out.len(), total);
        out
    }
}

/// Function-body record codes.
pub mod code {
    pub const DECLAREBLOCKS: u64 = 1;
    pub const RET: u64 = 10;
    pub const BR: u64 = 11;
    pub const SWITCH: u64 = 12;
    pub const LOAD: u64 = 20;
    /// Constants block.
    pub const SETTYPE: u64 = 1;
    pub const INTEGER: u64 = 4;
    pub const CE_INBOUNDS_GEP: u64 = 20;
}

/// The control flow of a generated entry function, block by block.
pub enum GenTerm {
    Br(u32),
    /// default, (case value, target)*; the switch value is the function's constant 0
    Switch(u32, Vec<(i64, u32)>),
    Ret,
}

/// An entry body with the given blocks (no instructions besides the terminators). The
/// function-local constants are the integers 0..n (i32) where n covers every case value;
/// `base` is the first function-local value id.
pub fn cfg_body(host: &Host, base: u32, blocks: &[GenTerm]) -> Vec<u8> {
    let i32t = u64::from(host.ty(&Type::Int(32)));
    let ncase = blocks
        .iter()
        .map(|b| match b {
            GenTerm::Switch(_, cs) => cs.iter().map(|c| c.0 + 1).max().unwrap_or(1),
            _ => 1,
        })
        .max()
        .unwrap_or(1)
        .max(1) as u64;
    let w = host.fn_width;
    W::body(w, |b| {
        b.record(w, code::DECLAREBLOCKS, &[blocks.len() as u64]);
        b.block(w, CONSTANTS_BLOCK as u64, 4, |c| {
            c.record(4, code::SETTYPE, &[i32t]);
            for v in 0..ncase {
                c.record(4, code::INTEGER, &[signed(v as i64)]);
            }
        });
        let next_id = u64::from(base) + ncase;
        for t in blocks {
            match t {
                GenTerm::Br(x) => b.record(w, code::BR, &[u64::from(*x)]),
                GenTerm::Ret => b.record(w, code::RET, &[]),
                GenTerm::Switch(d, cases) => {
                    // [opty, cond (relative), default, (case value id, bb)*]
                    let mut ops = vec![i32t, next_id - u64::from(base), u64::from(*d)];
                    for &(v, t) in cases {
                        ops.push(u64::from(base) + v as u64);
                        ops.push(u64::from(t));
                    }
                    b.record(w, code::SWITCH, &ops);
                }
            }
        }
    })
}
