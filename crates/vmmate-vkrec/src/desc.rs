// SPDX-License-Identifier: LGPL-2.1-or-later
//! The shapes of the generated tables (src/cmds.rs).

/// What the recorder does with one unix call id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Not a command-buffer call: straight to Wine.
    Direct,
    /// A recordable `vkCmd*`: index into [`crate::cmds::CMDS`].
    Record(u16),
    /// A `vkCmd*` that is never recorded: the batch is replayed and the call made in one unix call.
    Fallback(Reason),
    Begin,
    End,
    Reset,
    Free,
    Present,
    /// vkResetCommandPool: every buffer of the pool drops its records.
    ResetPool,
}

/// Why a command was not recorded. The first ten are decided by the generator, the rest at run time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Reason {
    ReturnsValue,
    Shape,
    Layout,
    PtrToPtr,
    OutPtr,
    NoAutoValidity,
    LenExpr,
    NoLen,
    UnionPtr,
    Lifetime,
    /// A pNext chain member whose sType the tables do not hold.
    PNext,
    /// A pNext chain over [`crate::record::MAX_CHAIN`] members (or a cycle).
    ChainLong,
    /// Pointees nested deeper than [`crate::record::MAX_DEPTH`].
    Deep,
    /// A record over [`crate::record::MAX_RECORD`] bytes, or a recording at the replay's
    /// [`crate::replay::MAX_CHUNKS`] (the batch is replayed and recording goes on).
    TooBig,
    /// The glue's allocator failed.
    NoMemory,
    /// The app's memory changed between the sizing and the copy (another thread wrote it).
    Changed,
}

impl Reason {
    pub const COUNT: usize = 16;
    pub const ALL: [Reason; Self::COUNT] = [
        Reason::ReturnsValue,
        Reason::Shape,
        Reason::Layout,
        Reason::PtrToPtr,
        Reason::OutPtr,
        Reason::NoAutoValidity,
        Reason::LenExpr,
        Reason::NoLen,
        Reason::UnionPtr,
        Reason::Lifetime,
        Reason::PNext,
        Reason::ChainLong,
        Reason::Deep,
        Reason::TooBig,
        Reason::NoMemory,
        Reason::Changed,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Reason::ReturnsValue => "returns-value",
            Reason::Shape => "shape",
            Reason::Layout => "layout",
            Reason::PtrToPtr => "ptr-to-ptr",
            Reason::OutPtr => "out-ptr",
            Reason::NoAutoValidity => "noautovalidity",
            Reason::LenExpr => "len-expr",
            Reason::NoLen => "no-len",
            Reason::UnionPtr => "union-ptr",
            Reason::Lifetime => "lifetime",
            Reason::PNext => "pnext",
            Reason::ChainLong => "chain-long",
            Reason::Deep => "deep",
            Reason::TooBig => "too-big",
            Reason::NoMemory => "no-memory",
            Reason::Changed => "changed",
        }
    }
}

/// A recordable command: the size of Wine's params struct and its pointer members.
#[derive(Debug)]
pub struct Cmd {
    pub size: u32,
    pub ptrs: &'static [Ptr],
}

/// A copyable struct: its size and its pointer members (embedded structs flattened).
#[derive(Debug)]
pub struct Struct {
    pub size: u32,
    pub ptrs: &'static [Ptr],
}

/// One pointer member, at `off` in its parent (params, struct or array element).
#[derive(Clone, Copy, Debug)]
pub struct Ptr {
    pub off: u32,
    pub what: What,
    pub count: Count,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum What {
    /// Plain elements of this many bytes (handles, scalars, pointer-free structs and unions).
    Bytes(u32),
    /// Elements of [`crate::cmds::STRUCTS`]`[i]`.
    Struct(u16),
    /// A NUL-terminated string.
    CStr,
    /// A pNext chain.
    Next,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Count {
    One,
    Fixed(u32),
    /// A u32 at this offset in the parent.
    Field32(u32),
    /// A u64 at this offset in the parent.
    Field64(u32),
}
