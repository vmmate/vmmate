//! Shader translation off the GPU executor thread (docs/designs/shader-xlate.md).
//!
//! The executor (vmmate-gpu) translated every DXBC / DXIL shader to MSL inline at CreateShader, so
//! every command behind it in the ring waited. This crate holds the parts that need no Metal:
//!
//! - [`Task`]: one translation, run once by whichever thread claims it first (a pool worker, or the
//!   executor when it needs the result before a worker started it). A thread that needs a result a
//!   worker is producing waits on that one task, raising the worker's QoS for the wait, within a
//!   budget after which it runs the work itself (the first result wins).
//! - [`Pool`]: a process-wide, bounded set of worker threads at utility QoS. The queue holds weak
//!   references, so a task nobody needs any more is skipped.
//! - [`DiskCache`]: one authenticated file per translated shader in the environment
//!   (`$WINEPREFIX/.vmmate-xlate/<build>/`), HMAC-SHA256 under a key derived from the environment's
//!   secret; anything that does not verify or parse is a miss.
//! - [`ShaderRecord`]: what a cached file holds (MSL plus every reflection field the executor reads)
//!   and its bounded codec.
//!
//! Switches: `VMMATE_XLATE_POOL` (translate on the pool; on by default since the all-on build,
//! `=0` turns it off, [`POOL_DEFAULT`]) and `VMMATE_XLATE_CACHE` (the disk cache; default on since
//! DF3, `=0` turns it off). `VMMATE_XLATE_PUT_ASYNC` writes cache entries on one writer thread at
//! utility QoS instead of the translating thread ([`DiskCache::put_async`]) and `VMMATE_XLATE_PACK`
//! appends them to one pack file per build instead of a file each ([`DiskCache::enable_pack`]);
//! both default on, `=0` turns each off.

pub mod cache;
pub mod counters;
pub mod pool;
mod qos;
pub mod record;
pub mod task;

pub use cache::{DiskCache, Key, Refusal};
pub use counters::{COUNTERS, Counters, Snapshot};
pub use pool::{Job, Pool};
pub use record::ShaderRecord;
pub use task::{Got, Task};

/// Whether switch `name` is on: unless it is exactly "0".
fn switch(name: &str) -> bool {
    std::env::var_os(name).as_deref() != Some(std::ffi::OsStr::new("0"))
}

/// Whether the pool is on with `VMMATE_XLATE_POOL` unset: on by default
/// (docs/release/all-on-switches.md), `=0` the kill switch.
const POOL_DEFAULT: bool = true;

/// Translate on the pool. Default [`POOL_DEFAULT`]: while it is off only `VMMATE_XLATE_POOL=1` turns
/// the pool on; once it is on only `=0` turns it off (inline, as before). Read once.
pub fn pool_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        if POOL_DEFAULT {
            return switch("VMMATE_XLATE_POOL");
        }
        std::env::var_os("VMMATE_XLATE_POOL").as_deref() == Some(std::ffi::OsStr::new("1"))
    })
}

/// Keep translated shaders on disk (default on; `VMMATE_XLATE_CACHE=0`: off). Read once.
pub fn cache_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| switch("VMMATE_XLATE_CACHE"))
}

/// Write cache entries on the cache's writer thread (`VMMATE_XLATE_PUT_ASYNC`;
/// default on, `=0` the kill switch): [`DiskCache::put_async`]. Read once.
pub fn put_async_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| switch("VMMATE_XLATE_PUT_ASYNC"))
}

/// Keep the build's cache entries in one pack file (`VMMATE_XLATE_PACK`; default
/// on, `=0` the kill switch): [`DiskCache::enable_pack`]. Read once.
pub fn pack_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| switch("VMMATE_XLATE_PACK"))
}

#[cfg(test)]
mod default_tests {
    #[test]
    fn the_pool_is_on_by_default_since_the_all_on_build() {
        const { assert!(super::POOL_DEFAULT) };
    }

    #[test]
    fn switches_are_on_unless_exactly_zero() {
        assert!(super::switch("VMMATE_XLATE_UNSET_939"));
    }
}
