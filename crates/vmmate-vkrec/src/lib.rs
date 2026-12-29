// SPDX-License-Identifier: LGPL-2.1-or-later
//! vmmate's Vulkan command recorder (block VK1a, docs/designs/vk-batch.md).
//!
//! Wine's winevulkan makes one unix call per `vkCmd*`. With `VMMATE_VK_BATCH=1` the glue routes every
//! winevulkan unix call through [`rec::Recorder::call`]: a recordable command is copied into its command
//! buffer's arena as Wine's own params struct, with every pointee deep-copied and the pointers rebased into
//! the copy ([`record`]); `vkEndCommandBuffer` (or a command that cannot be recorded) makes one unix
//! call that replays the records through Wine's own unix thunks and then runs the call itself
//! ([`replay`]). `count` only counts. Anything else is off: the glue's macro then calls Wine directly.
//!
//! The tables come from vk.xml and Wine's generated headers ([`cmds`], scripts/gen-vkrec.py). The crate
//! is `no_std` with no allocator: the glue lends `malloc`/`free` and the unix call ([`rec::Host`]).
#![cfg_attr(not(test), no_std)]

pub mod arena;
#[rustfmt::skip]
pub mod cmds;
pub mod desc;
#[cfg(feature = "pe")]
pub mod pe;
pub mod rec;
pub mod record;
pub mod replay;
#[cfg(all(feature = "unix", unix))]
mod unix;

#[cfg(all(not(test), feature = "panic-handler"))]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    // winevulkan has no stderr here; a panic is a bug in this crate: stop at once.
    loop {
        core::hint::spin_loop();
        #[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
        // SAFETY: brk raises a breakpoint exception; the process' debugger or crash handler takes it.
        unsafe {
            core::arch::asm!("brk #0xf000")
        };
    }
}

/// The prebuilt `core` refers to the unwinding personality even with panic=abort; nothing here
/// unwinds, so it is never called.
#[cfg(all(not(test), feature = "panic-handler"))]
#[unsafe(no_mangle)]
pub extern "C" fn rust_eh_personality() {}
