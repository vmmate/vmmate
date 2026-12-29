//! Early observation of GPU completion on a dedicated thread.
//!
//! [`EndWatch`] only makes ends known earlier. A missed or late entry costs time, never
//! correctness, because the completed handler ends the same [`EndOrder`] entry.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use crate::timeline::lock;
use crate::{EndOrder, MAX_LIMIT};

/// Blocks until a part's end was seen or the given time passed; true if it was seen.
pub type Reach = Box<dyn FnOnce(Duration) -> bool + Send>;

#[derive(Default)]
struct State {
    entries: VecDeque<(u64, Reach)>,
    closed: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

/// Watches GPU-signalled part ends on a dedicated thread and ends their [`EndOrder`] entries.
///
/// The watch only makes ends known earlier. A missed or late entry costs time, never correctness,
/// because the completed handler ends the same entry.
pub struct EndWatch {
    shared: Arc<Shared>,
}

impl EndWatch {
    /// Starts the thread (name `"vmmate-gpu-ends"`). It ends entries of `order`.
    pub fn start(order: Arc<EndOrder>) -> std::io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let watch = shared.clone();
        std::thread::Builder::new()
            .name("vmmate-gpu-ends".into())
            .stack_size(256 * 1024)
            .spawn(move || run(&watch, &order))?;
        Ok(Self { shared })
    }

    /// Adds the entry `id` of the order, in the order's order. Call before the part is committed.
    pub fn push(&self, id: u64, reach: Reach) {
        let mut s = lock(&self.shared.state);
        if s.closed {
            drop(s);
            drop(reach);
            return;
        }
        let empty = s.entries.is_empty();
        s.entries.push_back((id, reach));
        drop(s);
        if empty {
            self.shared.changed.notify_one();
        }
    }
}

impl Drop for EndWatch {
    fn drop(&mut self) {
        lock(&self.shared.state).closed = true;
        self.shared.changed.notify_all();
    }
}

fn run(shared: &Shared, order: &EndOrder) {
    #[cfg(target_os = "macos")]
    // SAFETY: changes only the calling thread's scheduling class; the arguments are valid.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
    }
    loop {
        let (id, reach) = {
            let mut s = lock(&shared.state);
            loop {
                if let Some(entry) = s.entries.pop_front() {
                    break entry;
                }
                if s.closed {
                    return;
                }
                s = shared
                    .changed
                    .wait(s)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        if matches!(
            catch_unwind(AssertUnwindSafe(|| reach(MAX_LIMIT))),
            Ok(true)
        ) {
            order.end(id);
        }
    }
}
