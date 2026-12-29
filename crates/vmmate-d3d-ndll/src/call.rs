//! The shared call vocabulary: HRESULTs and why a call stops before it completes. W3a's four-phase
//! skeleton (validate, decide, reserve, commit) turns a [Stop] into NDLL_TAIL (AV or wait stub).

use crate::guest::Fault;
use crate::table::Contended;

pub mod hr {
    pub const S_OK: u32 = 0;
    pub const S_FALSE: u32 = 1;
    pub const E_NOTIMPL: u32 = 0x8000_4001;
    pub const E_NOINTERFACE: u32 = 0x8000_4002;
    pub const E_POINTER: u32 = 0x8000_4003;
    pub const E_FAIL: u32 = 0x8000_4005;
    pub const E_OUTOFMEMORY: u32 = 0x8007_000e;
    pub const E_INVALIDARG: u32 = 0x8007_0057;
    pub const DXGI_ERROR_INVALID_CALL: u32 = 0x887a_0001;
    pub const DXGI_ERROR_NOT_FOUND: u32 = 0x887a_0002;
    pub const DXGI_ERROR_MORE_DATA: u32 = 0x887a_0003;
    pub const DXGI_ERROR_UNSUPPORTED: u32 = 0x887a_0004;
    pub const DXGI_ERROR_DEVICE_REMOVED: u32 = 0x887a_0005;
    pub const DXGI_ERROR_DEVICE_HUNG: u32 = 0x887a_0006;
    pub const DXGI_ERROR_WAS_STILL_DRAWING: u32 = 0x887a_000a;
    pub const DXGI_STATUS_OCCLUDED: u32 = 0x087a_0001;
    pub const DXGI_STATUS_MODE_CHANGED: u32 = 0x087a_0007;
}

/// Why a call did not complete. Nothing was committed: the retry (after the AV stub's touch or the
/// wait stub's wait) re-runs the whole call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// A guest access faulted (validate or the output probe): tail to the AV stub.
    Av(Fault),
    /// The domain lock stayed held past the spin budget: tail to the wait stub (LOCK token).
    Lock(Contended),
    /// Ring or upload-heap room is needed first: tail to the wait stub (ROOM token).
    Room,
    /// Rev 2.9: a [vmmate_d3d_w64abi::host_query] only the i686 side can answer, for window
    /// hwnd: tail to the wait stub (HOST token); the re-issue finds the answer ([host_answer]).
    Host { hwnd: u32, query: u32 },
    /// A Present's frame-latency throttle (design item 6): the fence value the recorder's own
    /// frame-latency loop would wait on. Tail to the wait stub (FENCE token); the retry records
    /// without waiting, since the fence has completed. Rev 2.9: with the device's executor handle
    /// (the wait stub's magic_gpu_wait handle; each native device has its own).
    Fence(u64, u64),
}

impl From<Fault> for Stop {
    fn from(f: Fault) -> Stop {
        Stop::Av(f)
    }
}

impl From<Contended> for Stop {
    fn from(c: Contended) -> Stop {
        Stop::Lock(c)
    }
}

/// A call's outcome: Ok(eax) or a stop.
pub type Res<T = u32> = Result<T, Stop>;
