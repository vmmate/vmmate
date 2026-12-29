//! W3a: the native context core. The immediate context ([imm]), deferred contexts and
//! command lists, queries' Begin/End/GetData and predication: a port of vmmate-d3d's i686
//! Context_Impl (com.rs), com/deferred.rs and com/queries.rs over table handles, so a call sequence
//! records the same gpucmd stream as today's i686 front (the stream differential, diffprog.rs).
//!
//! A call runs validate (guest reads, no lock: [call]), decide (the device lock, [call::Cx::locked]),
//! then the locked body over a [world::World]: the device's recorder and objects.

pub mod call;
pub mod cs;
#[cfg(test)]
mod cs_tests;
pub mod deferred;
#[cfg(test)]
mod deferred_tests;
pub mod hold;
pub mod imm;
pub mod methods;
pub mod query;
#[cfg(test)]
mod swap_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod w64diff;
pub mod world;
pub mod xfer;
mod xfer_methods;

/// An immediate or deferred context's native state (the table's Obj::Context payload).
pub struct Context {
    pub deferred: bool,
    /// Taken out for the length of a call ([world::World] borrows the device's other objects
    /// meanwhile), so None only while a call on this context runs.
    pub state: Option<Box<State>>,
}

impl Context {
    pub fn immediate() -> Context {
        Context {
            deferred: false,
            state: Some(Box::new(State::Immediate(imm::Imm::default()))),
        }
    }

    /// A deferred context (CreateDeferredContext): its Kind::Deferred object's payload.
    pub fn deferred() -> Context {
        Context {
            deferred: true,
            state: Some(Box::new(State::Deferred(Box::default()))),
        }
    }

    /// What the context holds of its own (given back when it is destroyed): a deferred context's
    /// unfinished list's objects, the immediate context's active ContextState.
    pub fn held(&self) -> &[crate::table::Handle] {
        match self.state.as_deref() {
            Some(State::Deferred(d)) => d.held(),
            Some(State::Immediate(c)) => c.state_object.as_slice(),
            None => &[],
        }
    }
}

/// What a context keeps between calls.
pub enum State {
    Immediate(imm::Imm),
    Deferred(Box<deferred::Def>),
}

pub use deferred::List;

pub use xfer::ResState;

pub use query::QueryState;

/// The contexts' per-device state.
#[derive(Debug, Default)]
pub struct DeviceCtx {
    /// The device's fences complete when the GPU is done (an executor's fence wait; com.rs
    /// Device::fence_wait). False on the in-process drain and the stand-in executor.
    pub fence_wait: bool,
    /// The executor handle FENCE and ROOM waits pass to magic_gpu_wait (WaitSlot.handle; W3b sets
    /// it at creation from the executor the recorder came from). 0 on the in-process drain.
    pub wait_handle: u64,
    /// The transfer family's device state: the immediate context's maps and read-ahead, the guest
    /// dynpool and readback regions, caps (one immediate context per device).
    pub xfer: xfer::Xfer,
}
