// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! Background hive saves (docs/designs/registry.md section 5): the request thread only takes
//! a snapshot of the arena ([`Reg::begin_save`]); one saver thread at utility QoS hashes,
//! formats, writes and fsyncs it. At most one save is in flight: a timer or a flush that
//! arrives meanwhile only marks the next one pending, so a write storm costs at most one
//! more save and one copy of the keys it wrote (and of their 64-slot arena chunks).
//! The request thread's step is O(branches + keys / 64): the snapshot clones the chunk list,
//! the clean bumps the save epoch (section 5.2; ~4 us at 50,000 keys, 0.08 ms on the
//! 11.7 MB wv2-pbi-ref1 hive).
//!
//! ```text
//!  request thread                         saver thread (QOS_CLASS_UTILITY)
//!  timer / flush --> begin_save (epoch+1,   --job-->  hash, format, tmp + fsync,
//!                    chunk-list clone)                rename, fsync dir
//!  SaveDone event <-- finish_save (hash,   <--done--  (then wakes the request thread)
//!                     re-dirty on error,
//!                     answer flushes, start pending)
//! ```

use super::reg::{Reg, SaveDone, SaveJob};
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};

/// Wakes the request thread once a job's result is ready (posts `Ev::SaveDone`).
pub type Notify = Arc<dyn Fn() + Send + Sync>;

pub struct Saver {
    /// the saver thread's queues, started with the first save
    worker: Option<(Sender<SaveJob>, Receiver<SaveDone>)>,
    notify: Notify,
    /// VMMATE_SRV_SAVE_SYNC=1: save on the request thread as before (A/B and rollback)
    sync: bool,
    inflight: bool,
    /// a save was asked for while one was in flight
    pending: bool,
    /// flushes answered when the save in flight is done
    waiters_now: u32,
    /// flushes that came during it: answered after the pending save
    waiters_next: u32,
}

impl Saver {
    pub fn new(sync: bool, notify: Notify) -> Saver {
        Saver {
            worker: None,
            notify,
            sync,
            inflight: false,
            pending: false,
            waiters_now: 0,
            waiters_next: 0,
        }
    }

    pub fn inflight(&self) -> bool {
        self.inflight
    }

    /// Start a save of the dirty branches unless one is in flight (then it is pending).
    /// True when a job is now in flight.
    fn start(&mut self, reg: &mut Reg, dir: &Path) -> bool {
        if self.inflight {
            self.pending = true;
            return true;
        }
        let Some(job) = reg.begin_save(dir) else {
            return false;
        };
        if self.sync {
            reg.finish_save(job.run());
            return false;
        }
        let job = match self.sender() {
            Some(tx) => match tx.send(job) {
                Ok(()) => {
                    self.inflight = true;
                    return true;
                }
                Err(e) => e.0,
            },
            None => job,
        };
        // no saver thread (could not start or gone): save here rather than not at all
        self.worker = None;
        reg.finish_save(job.run());
        false
    }

    fn sender(&mut self) -> Option<&Sender<SaveJob>> {
        if self.worker.is_none() {
            let (jtx, jrx) = channel::<SaveJob>();
            let (dtx, drx) = channel::<SaveDone>();
            let notify = self.notify.clone();
            let spawned = std::thread::Builder::new()
                .name("hive-saver".into())
                .spawn(move || {
                    if std::env::var("VMMATE_SRV_QOS").as_deref() != Ok("0") {
                        // SAFETY: sets this thread's QoS class (an E-core is fine for a save).
                        unsafe {
                            super::pthread_set_qos_class_self_np(
                                0x11, /* QOS_CLASS_UTILITY */
                                0,
                            )
                        };
                    }
                    while let Ok(job) = jrx.recv() {
                        let done = job.run(); // (the snapshot is dropped here, off the loop)
                        if dtx.send(done).is_err() {
                            break;
                        }
                        notify();
                    }
                });
            if spawned.is_err() {
                return None;
            }
            self.worker = Some((jtx, drx));
        }
        self.worker.as_ref().map(|w| &w.0)
    }

    /// Replace the saver thread's result queue with one whose sender is gone (host tests: a
    /// saver thread that died with its job).
    #[cfg(test)]
    pub fn lose_worker_for_test(&mut self) {
        // The real thread must be gone too, as a dead saver thread is: else the job it still
        // holds writes its older snapshot after a later save (seen once under check.sh load).
        // Its result is dropped here: the Saver never sees it, as with a thread that died.
        if let Some((old_jtx, old_drx)) = self.worker.take() {
            drop(old_jtx);
            while old_drx.recv().is_ok() {}
        }
        let (jtx, _) = channel::<SaveJob>();
        let (_, drx) = channel::<SaveDone>();
        self.worker = Some((jtx, drx));
    }

    /// The save timer fired.
    pub fn save(&mut self, reg: &mut Reg, dir: &Path) {
        self.start(reg, dir);
    }

    /// The wineserver asked for a flush: the number of answers due now (0 when it is answered
    /// later, by [`Saver::done`], once everything changed before it is on disk).
    pub fn flush(&mut self, reg: &mut Reg, dir: &Path) -> u32 {
        if self.inflight {
            // the save in flight may predate changes made before this flush
            self.pending = true;
            self.waiters_next += 1;
            0
        } else if self.start(reg, dir) {
            self.waiters_now += 1;
            0
        } else {
            1
        }
    }

    /// A result may be ready (`Ev::SaveDone`): take it, start the pending save. The number of
    /// flush answers due now.
    pub fn done(&mut self, reg: &mut Reg, dir: &Path) -> u32 {
        let r = match self.worker.as_ref() {
            Some(w) => w.1.try_recv(),
            None => return 0,
        };
        match r {
            Ok(done) => self.complete(reg, dir, done),
            Err(TryRecvError::Empty) => 0,
            Err(TryRecvError::Disconnected) if self.inflight => self.lost(reg, dir),
            Err(TryRecvError::Disconnected) => {
                self.worker = None; // (a new saver thread starts with the next save)
                0
            }
        }
    }

    /// The saver thread is gone with its job (not with panic=abort): whether that job reached
    /// the disk is unknown, so every branch is saved here; the flushes waiting are answered.
    fn lost(&mut self, reg: &mut Reg, dir: &Path) -> u32 {
        self.worker = None;
        self.inflight = false;
        self.pending = false;
        for b in reg.branches.clone() {
            reg.mark_dirty(b.key);
        }
        reg.flush(dir);
        std::mem::take(&mut self.waiters_now) + std::mem::take(&mut self.waiters_next)
    }

    fn complete(&mut self, reg: &mut Reg, dir: &Path, done: SaveDone) -> u32 {
        reg.finish_save(done);
        self.inflight = false;
        let mut answers = std::mem::take(&mut self.waiters_now);
        if std::mem::take(&mut self.pending) {
            let next = std::mem::take(&mut self.waiters_next);
            if self.start(reg, dir) {
                self.waiters_now = next;
            } else {
                answers += next;
            }
        }
        answers
    }

    /// Block until the save in flight (and any pending one) is done. The flush answers due.
    pub fn wait(&mut self, reg: &mut Reg, dir: &Path) -> u32 {
        let mut answers = 0;
        while self.inflight {
            let done = self.worker.as_ref().and_then(|w| w.1.recv().ok());
            match done {
                Some(d) => answers += self.complete(reg, dir, d),
                None => answers += self.lost(reg, dir),
            }
        }
        answers
    }

    /// Shutdown: finish the save in flight, then save what changed since, on this thread.
    pub fn shutdown(&mut self, reg: &mut Reg, dir: &Path) -> u32 {
        let answers = self.wait(reg, dir);
        reg.flush(dir);
        answers
    }
}
