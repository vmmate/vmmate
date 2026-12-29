// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Plain files bound to local completion ports (U4; docs/designs/k4-file-io.md "U4"): one
//! record per handle whose `FileCompletionInformation` named a local K3 port, read by the read pool
//! (`io/pool.rs`) and by U4's in-process completion posts (`io/post.rs`).
//!
//! The key is the file handle with its K2 generation (`track::BoundSet::key`), so a closed and
//! reused handle value never matches; the value is the port handle with the generation it had at
//! the bind (a closed and reused port handle never matches either) and the completion key. A
//! binding never changes once made (the server refuses a second one, and neither Wine tree
//! implements FileReplaceCompletionInformation), so a generation-checked record cannot go stale.
//! A duplicate made in this process gets a copy (`vmm_io_bind_dup`); other handles of the file
//! (inherited, from another process) have none and keep Wine's path.
//!
//! Open addressing: [`SLOTS`] records, a file's record within [`PROBE`] slots of its hash, all
//! under K3's dispatcher lock, so a post's lookup and its queue push take one lock. A record of a
//! closed handle is reused by the next bind that probes it.

use crate::io::track;
use crate::obj::{self, layout::ty};
use crate::stats::{self, pseudo};
use crate::sync::{Guard, pin};
use core::cell::UnsafeCell;

/// Records (32 KiB).
pub const SLOTS: usize = 1024;
/// Slots a file's record may be from its hash.
pub const PROBE: usize = 16;

/// One handle's binding to a local completion port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bind {
    /// `BoundSet::key` of the file handle (0: a free record).
    pub file: u64,
    pub port: u64,
    pub port_hgen: u32,
    pub key: u64,
}

const NO_BIND: Bind = Bind {
    file: 0,
    port: 0,
    port_hgen: 0,
    key: 0,
};

struct Table(UnsafeCell<[Bind; SLOTS]>);

// SAFETY: only touched under K3's dispatcher lock (`table` takes the guard).
unsafe impl Sync for Table {}

static TABLE: Table = Table(UnsafeCell::new([NO_BIND; SLOTS]));

#[allow(
    clippy::mut_from_ref,
    reason = "returns state behind the dispatcher lock, which the guard argument proves is held"
)]
fn table(_g: &Guard) -> &mut [Bind; SLOTS] {
    // SAFETY: the guard serialises every access.
    unsafe { &mut *TABLE.0.get() }
}

/// The record key of plain file handle `h` (None: not a live plain file).
pub fn file_key(h: u32) -> Option<u64> {
    let f = obj::live(h)?;
    (f.ty == ty::FILE).then(|| track::BoundSet::key(h, f.hgen))
}

fn home(file: u64) -> usize {
    (file.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 54) as usize % SLOTS
}

/// Whether bindings are recorded: U4's posts or the read pool use them.
pub fn wanted() -> bool {
    super::post::on() || super::pool::on()
}

/// `NtSetInformationFile`(FileCompletionInformation) bound plain file `h` to `port` with `key`
/// (after Wine's call succeeded). A port that is not a local K3 port drops any record.
pub fn bind(h: u64, port: u64, key: u64) {
    if !wanted() {
        return;
    }
    if let Some(file) = file_key(h as u32) {
        bind_key(file, port, key);
    }
}

/// [`bind`] for the file's record key.
pub fn bind_key(file: u64, port: u64, key: u64) {
    let port_hgen = pin::port_gen(port);
    let g = Guard::new();
    put(
        &g,
        file,
        port_hgen.map(|port_hgen| Bind {
            file,
            port,
            port_hgen,
            key,
        }),
    );
}

/// Writes `b` as `file`'s record (None: drops it). Counts a table with no room.
fn put(g: &Guard, file: u64, b: Option<Bind>) {
    let t = table(g);
    let stale = |b: &Bind| b.file == 0 || file_key(b.file as u32) != Some(b.file);
    let h = home(file);
    let slots = (0..PROBE).map(|k| (h + k) % SLOTS);
    let mine = slots.clone().find(|&i| t[i].file == file);
    match (mine, b) {
        (Some(i), Some(b)) => t[i] = b,
        (Some(i), None) => t[i] = NO_BIND,
        (None, Some(b)) => match slots.into_iter().find(|&i| stale(&t[i])) {
            Some(i) => t[i] = b,
            None => stats::pseudo_add(pseudo::IO_BIND_FULL, 1),
        },
        (None, None) => {}
    }
}

/// `file`'s record, under the caller's lock.
pub fn lookup(g: &Guard, file: u64) -> Option<Bind> {
    let t = table(g);
    let h = home(file);
    (0..PROBE)
        .map(|k| t[(h + k) % SLOTS])
        .find(|b| file != 0 && b.file == file)
}

/// `file`'s record.
pub fn bound(file: u64) -> Option<Bind> {
    lookup(&Guard::new(), file)
}

/// [`vmm_io_bind_dup`] for record keys: `dst` gets `src`'s record (or none).
pub fn dup_key(src: u64, dst: u64) {
    let g = Guard::new();
    let b = lookup(&g, src).map(|b| Bind { file: dst, ..b });
    if b.is_some() {
        stats::pseudo_add(pseudo::IO_BIND_DUP, 1);
    }
    put(&g, dst, b);
}

/// ntdll's NtDuplicateObject (engine patch arm64ec/0089): `dest`, a duplicate of `source` made in
/// this process, shares its file object and so its port: it gets a copy of the record.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_io_bind_dup(source: u32, dest: u32) {
    if !wanted() {
        return;
    }
    if let (Some(s), Some(d)) = (file_key(source), file_key(dest)) {
        dup_key(s, d);
    }
}
