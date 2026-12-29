//! Function discovery and CFG recovery for x86 and x64 PE images, without symbols.
//!
//! Both a function-level JIT and ahead-of-time translation need function entries, extents and
//! control-flow graphs. This crate recovers them from what a PE image carries, in order of trust
//! (design: docs/designs/x86-funcdisc.md):
//!
//! 1. x64 `.pdata`/`.xdata` unwind info, chained entries folded into their primary function
//!    ([`unwind`]);
//! 2. the Control Flow Guard function table of the load config;
//! 3. exports, the entry point, TLS callbacks, SafeSEH handlers (i386) and exception handlers;
//! 4. direct call targets, by recursive descent ([`mod@cfg`]);
//! 5. bounded jump tables, by a backward slice to the bounds check ([`mod@slice`]);
//! 6. tail calls;
//! 7. relocations and RIP-relative operands as hints for code pointers, accepted only when the
//!    code they point at decodes cleanly and overlaps nothing known.
//!
//! Overlapping instructions, jumps into an instruction and undecodable bytes on a path are never
//! guessed around: the function is reported with [`Confidence::Unknown`].
//!
//! Two front ends share the CFG builder: [`analyze`] (a whole image, eagerly) and
//! [`lazy::LazyImage`] (what the runtime asks per RIP from mapped memory), with
//! [`lazy::discover_region`] for code outside any image (guest JIT output).
//!
//! PE input is untrusted: no `unsafe`, every read is bounds-checked, tables and walks have limits.
#![forbid(unsafe_code)]

pub mod cfg;
pub mod decode;
pub mod discover;
pub mod image;
pub mod lazy;
pub mod slice;
pub mod unwind;

pub use cfg::{Block, Call, Cfg, JumpTable, Status, Target, Term};
pub use decode::Mode;
pub use discover::{Analysis, Function, Options, Stats, analyze};
pub use image::PeMemory;

/// A multiply-rotate hasher for address keys (SipHash dominated the profile; the keys are
/// addresses from the image, so hash flooding is not a concern a slower hash would fix).
#[derive(Clone, Copy, Default)]
pub struct AddrHasher(u64);

impl std::hash::Hasher for AddrHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(b as u64);
        }
    }
    fn write_u64(&mut self, v: u64) {
        self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
    fn write_usize(&mut self, v: usize) {
        self.write_u64(v as u64);
    }
}

pub(crate) type FastMap<K, V> =
    std::collections::HashMap<K, V, std::hash::BuildHasherDefault<AddrHasher>>;
pub(crate) type FastSet<K> =
    std::collections::HashSet<K, std::hash::BuildHasherDefault<AddrHasher>>;

/// Byte-addressed memory the CFG builder reads (a PE image, or guest memory at run time).
pub trait Memory {
    /// Copy up to `buf.len()` bytes at `va` into `buf` and return how many were readable
    /// (0 when `va` is unmapped). A short read means the readable range ends there.
    fn read(&self, va: u64, buf: &mut [u8]) -> usize;
    /// Whether `va` lies in executable memory.
    fn is_exec(&self, va: u64) -> bool;
}

/// Where a function start came from (a set of flags).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Sources(pub u16);

impl Sources {
    /// A primary `RUNTIME_FUNCTION` (x64 `.pdata`).
    pub const PDATA: Sources = Sources(1);
    /// The load config's Control Flow Guard function table.
    pub const GUARD_CF: Sources = Sources(2);
    pub const EXPORT: Sources = Sources(4);
    pub const ENTRY: Sources = Sources(8);
    pub const TLS: Sources = Sources(16);
    /// The i386 SafeSEH handler table.
    pub const SAFESEH: Sources = Sources(32);
    /// An exception or termination handler named by x64 unwind info.
    pub const EH_HANDLER: Sources = Sources(64);
    /// The target of a direct call.
    pub const CALL: Sources = Sources(128);
    /// The target of a tail call (a jump to code outside the jumping function).
    pub const TAIL_CALL: Sources = Sources(256);
    /// A relocated pointer or RIP-relative operand pointing at it (a hint, checked by decoding).
    pub const CODE_PTR: Sources = Sources(512);
    /// Added by the caller (the runtime saw control arrive here by a call).
    pub const RUNTIME: Sources = Sources(1024);
    /// An import thunk (`jmp [slot]` through an import address table slot) found by scanning
    /// code no function covers.
    pub const THUNK: Sources = Sources(2048);

    /// An FDE of the DWARF `.eh_frame` section (MinGW i386 and DWARF-unwinding builds).
    pub const EH_FRAME: Sources = Sources(4096);

    /// Sources that name a function start by themselves (metadata the linker wrote).
    pub const METADATA: Sources = Sources(1 | 2 | 4 | 8 | 16 | 32 | 64 | 4096);
    /// Unwind entries (`.pdata` or `.eh_frame`): exact code ranges.
    pub const UNWIND: Sources = Sources(1 | 4096);

    pub fn contains(self, o: Sources) -> bool {
        self.0 & o.0 == o.0
    }
    pub fn intersects(self, o: Sources) -> bool {
        self.0 & o.0 != 0
    }
}

impl std::ops::BitOr for Sources {
    type Output = Sources;
    fn bitor(self, o: Sources) -> Sources {
        Sources(self.0 | o.0)
    }
}

impl std::ops::BitOrAssign for Sources {
    fn bitor_assign(&mut self, o: Sources) {
        self.0 |= o.0;
    }
}

/// How far a consumer may trust a function entry and its CFG. A walk cut off at a limit
/// (\`Flags::TRUNCATED\`) is at most Low whatever named it, since its extent is only a prefix; the
/// ranges of an INCOMPLETE function (an unresolved indirect jump) are a lower bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Confidence {
    /// The code conflicts (overlapping instructions, a jump into an instruction, undecodable
    /// bytes on a path): translate it as regions, never as a function.
    Unknown,
    /// Only a hint (code pointer, tail call) and a clean decode support it.
    Low,
    /// Called directly from decoded code.
    Medium,
    /// Named by image metadata (unwind info, CFG table, exports, entry, TLS, SafeSEH).
    High,
}

/// Function flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Flags(pub u8);

impl Flags {
    /// No path returns (calls to it end their block).
    pub const NORETURN: Flags = Flags(1);
    /// Its first instruction jumps through an import slot.
    pub const IMPORT_THUNK: Flags = Flags(2);
    /// The CFG has an indirect jump it could not resolve (successors unknown).
    pub const INCOMPLETE: Flags = Flags(4);
    /// Decoding conflicted (see [`Confidence::Unknown`]).
    pub const CONFLICT: Flags = Flags(8);
    /// The walk hit its instruction limit.
    pub const TRUNCATED: Flags = Flags(16);
    /// Leaf code with no unwind entry in an image that has `.pdata`.
    pub const NO_UNWIND: Flags = Flags(32);

    pub fn contains(self, o: Flags) -> bool {
        self.0 & o.0 == o.0
    }
}

impl std::ops::BitOrAssign for Flags {
    fn bitor_assign(&mut self, o: Flags) {
        self.0 |= o.0;
    }
}

/// Why an image cannot be analysed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The PE headers do not parse.
    Pe(String),
    /// Not an i386 or AMD64 image.
    Machine(u16),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Pe(e) => write!(f, "PE: {e}"),
            Error::Machine(m) => write!(f, "machine {m:#x} is not i386 or AMD64"),
        }
    }
}

impl std::error::Error for Error {}
