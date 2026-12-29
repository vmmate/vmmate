//! GPU work that has to wait for a CPU step, with a time limit on every wait.
//!
//! # Sources
//!
//! - <https://developer.apple.com/documentation/metal/mtlsharedevent>
//! - <https://developer.apple.com/documentation/metal/mtlsharedevent/signaledvalue>
//! - <https://developer.apple.com/documentation/metal/mtlsharedeventlistener>
//! - <https://developer.apple.com/documentation/metal/synchronizing-events-between-a-gpu-and-the-cpu>
//! - <https://developer.apple.com/documentation/metal/mtlcommandbuffer/addcompletedhandler(_:)>
//! - <https://developer.apple.com/documentation/metal/mtlcommandbuffer/encodesignalevent(_:value:)>
//!
//! A command buffer that waits for an event stops its queue until somebody signals the event. If
//! the thread that should signal is gone, the queue never moves again. [`HeldCommits`] avoids GPU
//! waits altogether: the command buffer stays uncommitted on the CPU until its step is done, and
//! later work on the queue lines up behind it, so a process that is killed leaves nothing waiting
//! on the GPU. [`EndOrder`] and [`Serials`] order CPU-side signals emitted from completion
//! handlers across parts and queues. [`EndWatch`] observes GPU-signalled part ends on a dedicated
//! thread so [`EndOrder`] entries can finish earlier than Metal's completion handler.
//!
//! [`HeldCommits`] is built on a [`Timeline`]: numbered steps that are released strictly in order.
//! A step is settled exactly once, by the first of these:
//!
//! | what happened | [`Release`] |
//! |---|---|
//! | its [`Signaller`] signalled | `Signalled` |
//! | its time limit passed | `Expired` |
//! | its signaller or [`Owner`] was dropped, as in a panic | `Abandoned` |
//! | the watchdog shut down | `Shutdown` |
//!
//! Only `Signalled` means the CPU step ran. [`frame_end`] turns the releases of a frame's waits into
//! what may be reported for the frame.
//!
//! Steps of one timeline are released in order because an event has one value: reaching 5 also
//! releases a wait for 4. A signal for step 5 is therefore kept until step 4 is settled. The time
//! limit still holds: when step 5's limit passes, the steps before it expire as well.

mod ends;
mod held;
#[cfg(target_os = "macos")]
pub mod metal;
mod order;
mod progress;
mod timeline;

pub use ends::{EndWatch, Reach};
pub use held::HeldCommits;
pub use order::{Action, EndOrder, Grace, Serials};
pub use progress::{Alive, Mark, Progress};
pub use timeline::{EventSink, Owner, Refused, Release, Signaller, Ticket, Timeline, Watchdog};

use std::time::Duration;

/// A limit for waits with no better number of their own.
pub const DEFAULT_LIMIT: Duration = Duration::from_secs(2);

/// The longest limit a wait can have. A longer request is cut to this.
pub const MAX_LIMIT: Duration = Duration::from_secs(5);

/// What may be reported for a frame whose command buffer has finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameEnd {
    /// The GPU finished it and every CPU step it waited for ran.
    Normal,
    /// The GPU finished it, but a wait ended without its CPU step. The contents may be incomplete:
    /// drop the frame or show it late, never report it as finished normally.
    Incomplete(Release),
    /// The GPU reported an error, or a wait of the frame is still open.
    Failed,
}

/// Judges a finished command buffer. `completed`: its status is "completed" rather than "error".
/// `waits`: every step the command buffer, or work it reads from, waited for.
pub fn frame_end<'a>(completed: bool, waits: impl IntoIterator<Item = &'a Ticket>) -> FrameEnd {
    if !completed {
        return FrameEnd::Failed;
    }
    let mut end = FrameEnd::Normal;
    for wait in waits {
        match wait.release() {
            Some(Release::Signalled) => {}
            Some(other) => end = FrameEnd::Incomplete(other),
            None => return FrameEnd::Failed,
        }
    }
    end
}
