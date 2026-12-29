// SPDX-License-Identifier: LGPL-2.1-or-later
//! The C ABI winevulkan.so's glue calls: its unix entry `vkrec_replay`.

use crate::cmds::UNIX_COUNT;
use crate::replay::{self, OP_REPLAY, OP_STATS, ReplayParams, tail_ok, tail_runs};
use core::ffi::c_void;
use vmmate_bstats::{col, module, unix as bs};

/// One of Wine's unix thunks (`unixlib_entry_t`; the vkCmd* ones return void, cast).
pub type Entry = unsafe extern "C" fn(*mut c_void) -> u32;

const STATUS_INVALID_PARAMETER: u32 = 0xC000_000D;
const STATUS_NOT_SUPPORTED: u32 = 0xC000_00BB;

/// Runs a command buffer's records through Wine's thunks, then the tail call; or adds the counters to
/// the boundary stats (op 1). Returns the tail's status.
///
/// # Safety
/// `params` is the PE side's `struct vmmate_vkrec_replay_params`; `funcs` is Wine's
/// `__wine_unix_call_funcs` with `count` entries.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_vkrec_replay(
    params: *mut ReplayParams,
    funcs: *const Entry,
    count: u32,
) -> u32 {
    if params.is_null() || funcs.is_null() {
        return STATUS_INVALID_PARAMETER;
    }
    if count as usize != UNIX_COUNT + 1 {
        return STATUS_NOT_SUPPORTED;
    }
    // SAFETY: valid (caller).
    let p = unsafe { &mut *params };
    match p.op {
        OP_STATS => {
            if bs::open_from_env(module::VULKAN) {
                for (k, c) in [
                    col::VK_CMDS,
                    col::VK_REC,
                    col::VK_FALLBACK,
                    col::VK_REPLAYS,
                    col::VK_ARENA_BYTES,
                    col::VK_PRESENT,
                ]
                .into_iter()
                .enumerate()
                {
                    bs::add(c, p.stats[k]);
                }
            }
            0
        }
        OP_REPLAY => {
            // SAFETY: id < UNIX_COUNT (checked by run) and the table has count entries.
            let call = |id: u32, a: *mut u8| unsafe {
                (*funcs.add(id as usize))(a.cast());
            };
            // SAFETY: the head is the PE side's chunk list (every header checked by run).
            match unsafe { replay::run(p.head as *const _, call) } {
                Ok(n) => p.replayed = n,
                Err((n, bad)) => {
                    p.replayed = n;
                    p.bad = 1 + bad as u32;
                }
            }
            if !tail_runs(p.tail_id, p.bad) {
                return 0;
            }
            if !tail_ok(p.tail_id) {
                return STATUS_INVALID_PARAMETER;
            }
            // SAFETY: a Wine thunk with the PE side's params for it.
            unsafe { (*funcs.add(p.tail_id as usize))(p.tail_params as *mut c_void) }
        }
        _ => STATUS_INVALID_PARAMETER,
    }
}
