// SPDX-License-Identifier: LGPL-2.1-or-later
//! The unix side: walks a command buffer's chunks and runs each record through Wine's own unix thunk.
//!
//! The chunks are PE memory the app could scribble on (it could equally call `__wine_unix_call`
//! itself), so every chunk and record is checked before its call: the chunk's `used` within its
//! `cap` and 8-aligned, each record's length at least its header and params, 8-aligned and inside
//! `used`, its id a recordable command, and the number of chunks bounded. A record that fails stops
//! the walk ([`Bad`]).

use crate::arena::{Chunk, HDR};
use crate::cmds::{CMDS, KINDS};
use crate::desc::Kind;
use crate::record::{REC_HDR, round8};

/// Chunks walked per replay at most (4 GiB of standard chunks).
pub const MAX_CHUNKS: usize = 1 << 16;

/// Why a replay stopped early.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bad {
    /// A chunk header out of shape, or too many chunks.
    Chunk,
    /// A record header out of shape.
    Record,
    /// A record whose id is not a recordable command.
    Id,
}

/// The params of the glue's unix entry `vkrec_replay` (C: `struct vmmate_vkrec_replay_params`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ReplayParams {
    /// The first chunk, or 0.
    pub head: u64,
    /// [`OP_REPLAY`] or [`OP_STATS`].
    pub op: u32,
    /// The unix call to make after the records, or [`NO_TAIL`].
    pub tail_id: u32,
    pub tail_params: u64,
    /// Out: records run.
    pub replayed: u32,
    /// Out: 0, or 1 + the [`Bad`] that stopped the walk.
    pub bad: u32,
    /// [`OP_STATS`]: deltas of the bstats columns, in [`STATS`] order.
    pub stats: [u64; STATS],
}

pub const OP_REPLAY: u32 = 0;
pub const OP_STATS: u32 = 1;
pub const NO_TAIL: u32 = u32::MAX;
/// vk_cmds, vk_rec, vk_fallback, vk_replays, vk_arena_bytes, vk_present.
pub const STATS: usize = 6;

const _: () = assert!(core::mem::size_of::<ReplayParams>() == 80);

/// Whether `id` may follow a batch in the same unix call: a command that falls back, a recordable
/// one (run unrecorded), or End. Never the replay entry itself, a lifetime call or any other function.
/// Whether the tail runs after a walk that ended with `bad` (0: clean): never vkEndCommandBuffer
/// after a walk that stopped on a bad record (the PE side then fails End with VK_ERROR_UNKNOWN).
pub fn tail_runs(tail: u32, bad: u32) -> bool {
    tail != NO_TAIL && !(bad != 0 && KINDS.get(tail as usize) == Some(&Kind::End))
}

pub fn tail_ok(id: u32) -> bool {
    matches!(
        KINDS.get(id as usize),
        Some(Kind::Fallback(_) | Kind::Record(_) | Kind::End)
    )
}

/// Runs the records of the chunk list at `head` through `call(id, params)`, in order; returns how
/// many ran.
///
/// # Safety
/// `head` is null or a chunk list the recorder wrote (or memory readable as such: every header and
/// length is checked before it is used, but the chunks themselves must be readable).
pub unsafe fn run(
    head: *const Chunk,
    mut call: impl FnMut(u32, *mut u8),
) -> Result<u32, (u32, Bad)> {
    let mut c = head;
    let mut n = 0u32;
    let mut chunks = 0;
    while !c.is_null() {
        chunks += 1;
        if chunks > MAX_CHUNKS {
            return Err((n, Bad::Chunk));
        }
        // SAFETY: c is a readable chunk header (caller).
        let (used, cap, next) = unsafe { ((*c).used as usize, (*c).cap as usize, (*c).next) };
        if used > cap || used % 8 != 0 {
            return Err((n, Bad::Chunk));
        }
        // SAFETY: the payload follows the header.
        let base = unsafe { c.cast::<u8>().cast_mut().add(HDR) };
        let mut at = 0;
        while at < used {
            if used - at < REC_HDR {
                return Err((n, Bad::Record));
            }
            // SAFETY: the record header lies inside used.
            let (id, len) = unsafe {
                (
                    base.add(at).cast::<u32>().read(),
                    base.add(at + 4).cast::<u32>().read() as usize,
                )
            };
            if len < REC_HDR || len % 8 != 0 || len > used - at {
                return Err((n, Bad::Record));
            }
            let Some(Kind::Record(i)) = KINDS.get(id as usize) else {
                return Err((n, Bad::Id));
            };
            if len < REC_HDR + round8(CMDS[*i as usize].size as usize) {
                return Err((n, Bad::Record));
            }
            // SAFETY: inside the record.
            call(id, unsafe { base.add(at + REC_HDR) });
            n += 1;
            at += len;
        }
        c = next;
    }
    Ok(n)
}
