//! Single-producer/single-consumer command ring in one shared mapping.
//!
//! Layout (little-endian; offsets in bytes from the mapping base, which must be 8-aligned):
//!
//! | offset | size | field | owner |
//! |---|---|---|---|
//! | 0   | 4 | magic `"MVGQ"` | init |
//! | 4   | 2 | version major | init |
//! | 6   | 2 | version minor | init |
//! | 8   | 4 | header size (384) | init |
//! | 12  | 4 | data capacity (power of two) | init |
//! | 128 | 8 | write cursor (atomic) | producer |
//! | 136 | 4 | read-cursor sleepers (atomic count, G21 [`crate::waitword`]; 0 from producers before it) | producer side |
//! | 140 | 4 | completed-fence sleepers (atomic count, G21; 0 from producers before it) | producer side |
//! | 144 | 4 | sleep flags ([`sleep_flags`], G21; 0 from producers before it) | producer side |
//! | 256 | 8 | read cursor (atomic) | consumer |
//! | 264 | 4 | consumer status (atomic; 0 ok, else [`RingError::code`]) | consumer |
//! | 272 | 8 | completed fence (atomic) | consumer |
//! | 280 | 4 | consumer minor version (1.4) | consumer |
//! | 288 | 8 | consumer progress: bytes of records taken (atomic; 0 from consumers before it) | consumer |
//! | 296 | 4 | GPU hung (atomic; 1 while a bounded GPU wait timed out and nothing completed since; [`GPU_REMOVED`] once the consumer latched device-removed, which never clears; 0 from consumers before it) | consumer |
//! | 304 | 40 | GPU hello and live words (1.22, [`GpuHello`]) | consumer |
//! | 344 | 32 | display vblank clock ([`crate::vsync::VBlankCell`], seqlock; zeros from consumers before it) | consumer |
//! | 376 | 4 | wake flags ([`wake_flags`], G21; 0 from consumers before it) | consumer |
//! | 384 | capacity | record data | |
//!
//! Cursors are monotonic byte counts (never wrap in practice: 2^64 bytes); the data
//! offset is `cursor & (capacity - 1)`. Cursors sit on separate 128-byte lines (Apple
//! Silicon's coherence granule) so producer and consumer never false-share.
//!
//! Records are 8-aligned (`len` rounded up; pad bytes zeroed) and may span the end of
//! the data area: both sides copy in two pieces. The producer publishes the write cursor
//! with Release only on [`Producer::commit`] (batching: once per Flush/Present), the
//! consumer reads it with Acquire; symmetrically for the read cursor, which the consumer
//! publishes when it drains or every quarter ring (less with [`Consumer::set_release_every`]).
//!
//! Trust: one wire format, two modes, chosen per consumer ([`Consumer::set_trusted`]).
//! - Copy-out (the default; the GPU process, `VMMATE_GPU_PROCESS=1`, whose producer is another
//!   process): the consumer copies each record out of shared memory exactly once, then
//!   validates and decodes the private copy (no double fetch).
//! - In process (`VMMATE_GPU_TRUST_INPROC`, G13): the producer shares this address space, so a
//!   double fetch protects nothing; the consumer decodes a record in place from the ring (records
//!   spanning the end of the data area still go through the private copy). Lengths, cursors and
//!   every field read stay bounds-checked against the borrowed bytes. The borrow is covered by the
//!   read cursor: mid-drain it is published only up to the start of the record the caller holds,
//!   never past it, and the producer writes only below the published read cursor plus capacity.
//!
//! Both modes validate cursors. A framing error (bad cursor, bad length) poisons the consumer:
//! later calls keep returning it, and it is written to the status word for the producer to see.

use crate::VERSION_MAJOR;
use crate::VERSION_MINOR;
use crate::cmd::{Any, Cmd, Command, RECORD_HEADER};
use crate::wire::{DecodeError, Sink};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ptr;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub const MAGIC: u32 = u32::from_le_bytes(*b"MVGQ");
pub const HEADER_SIZE: usize = 384;
pub const MIN_CAPACITY: usize = 4096;
pub const MAX_CAPACITY: usize = 1 << 30;
pub const RECORD_ALIGN: usize = 8;
const OFF_MAGIC: usize = 0;
const OFF_MAJOR: usize = 4;
const OFF_MINOR: usize = 6;
const OFF_HEADER_SIZE: usize = 8;
const OFF_CAPACITY: usize = 12;
const OFF_WRITE: usize = 128;
/// G21: threads of the producer's process sleeping on the read cursor ([`WaitWords`]). On the
/// producer's line: written only while someone waits, read by the consumer at each publish.
const OFF_READ_WAITERS: usize = 136;
/// G21: threads of the producer's process sleeping on the completed-fence word.
const OFF_FENCE_WAITERS: usize = 140;
/// G21: how the producer's process sleeps ([`sleep_flags`]).
const OFF_SLEEP_FLAGS: usize = 144;
const OFF_READ: usize = 256;
const OFF_STATUS: usize = 264;
const OFF_FENCE: usize = 272;
/// 1.4: the consumer's minor version, written when it attaches (0: a 1.3-or-older
/// consumer, or none yet). Lets the producer use commands only newer consumers know.
const OFF_CONSUMER_MINOR: usize = 280;
/// The consumer's progress: its read position, stored after every record it takes (unlike
/// the read cursor, which is published only when it drains or every quarter ring). A
/// producer tells a busy executor (compiling the shaders of a first frame for seconds) from
/// a stuck one by it. Consumers that predate the field leave it 0.
const OFF_PROGRESS: usize = 288;
/// The consumer's GPU-hung flag (u32, 0 / 1): set while its GPU stopped finishing work (a
/// bounded wait timed out), so a producer removes its device at once instead of after its
/// own fence timeout. Consumers that predate the field leave it 0. Read through
/// [`ProgressCell::gpu_hung`] (the word sits [`HUNG_FROM_PROGRESS`] bytes after progress).
const OFF_GPU_HUNG: usize = 296;
/// The GPU-hung word's value once the consumer latched device-removed (a watchdog kill or lost
/// GPU access): permanent, and still "hung" to producers that only test for non-zero.
pub const GPU_REMOVED: u32 = 2;
const HUNG_FROM_PROGRESS: usize = OFF_GPU_HUNG - OFF_PROGRESS;
const _: () = assert!(OFF_GPU_HUNG + 4 <= HEADER_SIZE && OFF_GPU_HUNG.is_multiple_of(4));
/// 1.22: the consumer's GPU hello ([`GpuHello`]): what the executor's GPU can do, written once
/// when it attaches (the version word last, Release), and two live words it refreshes (memory
/// pressure, bytes allocated). Zero (an older consumer, or none): no hello.
const OFF_HELLO_VERSION: usize = 304;
const OFF_HELLO_FAMILY: usize = 308;
const OFF_HELLO_FLAGS: usize = 312;
const OFF_LIVE_PRESSURE: usize = 316;
const OFF_HELLO_WORKING_SET: usize = 320;
const OFF_HELLO_MAX_BUFFER: usize = 328;
const OFF_LIVE_ALLOCATED: usize = 336;
const _: () =
    assert!(OFF_LIVE_ALLOCATED + 8 <= HEADER_SIZE && OFF_HELLO_WORKING_SET.is_multiple_of(8));
/// The hello layout above.
pub const HELLO_VERSION: u32 = 1;
/// [`crate::vsync::MINOR_VSYNC`] (VS1): the display's vblank clock ([`crate::vsync::VBlankCell`]),
/// written by the consumer at each drain that carried a Present, read by the producer's pacer.
pub const OFF_VBLANK: usize = 344;
const _: () = assert!(
    OFF_VBLANK >= OFF_LIVE_ALLOCATED + 8
        && OFF_VBLANK + crate::vsync::CELL_BYTES <= HEADER_SIZE
        && OFF_VBLANK.is_multiple_of(8)
);
/// G21: what the consumer wakes ([`wake_flags`]), set by [`Consumer::set_read_wake`].
const OFF_WAKE_FLAGS: usize = 376;
const _: () = assert!(
    OFF_WAKE_FLAGS >= OFF_VBLANK + crate::vsync::CELL_BYTES
        && OFF_WAKE_FLAGS + 4 <= HEADER_SIZE
        && OFF_READ_WAITERS >= OFF_WRITE + 8
        && OFF_FENCE_WAITERS + 4 <= OFF_SLEEP_FLAGS
        && OFF_SLEEP_FLAGS + 4 <= OFF_READ
);

/// [`OFF_SLEEP_FLAGS`] bits, set by the producer's process.
pub mod sleep_flags {
    /// Its fence sleepers register in the fence sleeper count, so the consumer's host may wake
    /// the fence word only while that count is non-zero; clear: it wakes on every advance.
    pub const FENCE: u32 = 1 << 0;
}

/// [`OFF_WAKE_FLAGS`] bits.
pub mod wake_flags {
    /// The consumer wakes the read cursor's sleepers ([`super::Consumer::set_read_wake`]), and
    /// the host's executor wait (`vmm_gpu_wait`) takes [`super::WAIT_READ`] requests.
    pub const READ: u32 = 1 << 0;
}

/// G21: in `vmm_gpu_wait`'s value (`magic_gpu_wait`), this bit asks for a wait until the read
/// cursor reaches the rest of the value (a byte position, far below 2^63), instead of a fence.
/// The return value is then the read cursor (`u64::MAX`: the executor is gone). Sent only to a
/// consumer that sets [`wake_flags::READ`].
pub const WAIT_READ: u64 = 1 << 63;

/// What a fence wait (`vmm_gpu_wait`, `magic_gpu_wait`) returns once the consumer removed the
/// device and the fence did not complete: it may never, and the GPU may still use what it guards.
/// Not `u64::MAX` (the executor is gone, nothing is in use any more).
pub const WAIT_REMOVED: u64 = u64::MAX - 1;

/// What the consumer's GPU can do (protocol 1.22): the app side answers chip-dependent D3D
/// capabilities from it (vmmate-d3d12 `caps`), never from a chip name. Untrusted on the
/// producer side only in that a hostile consumer could lie about its own GPU.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuHello {
    /// Highest MTLGPUFamilyAppleN (7 = M1 ...); 0 means no hello.
    pub apple_family: u32,
    /// [`hello_flags`] bits.
    pub flags: u32,
    /// `recommendedMaxWorkingSetSize` (bytes).
    pub working_set: u64,
    /// `maxBufferLength` (bytes).
    pub max_buffer: u64,
}

/// [`GpuHello::flags`] bits.
pub mod hello_flags {
    pub const METAL3: u32 = 1 << 0;
    pub const METAL4: u32 = 1 << 1;
    pub const RAYTRACING: u32 = 1 << 2;
    pub const UNIFIED_MEMORY: u32 = 1 << 3;
    /// The GPU has Metal read-write texture tier 2 (`readWriteTextureSupport`; every Apple
    /// GPU from the M1 on): typed UAV loads of D3D's 18 TypedUAVLoadAdditionalFormats work, so
    /// D3D11 may answer them under `VMMATE_D3D11_CAPS=next` (docs/designs/d3d11-caps.md).
    pub const READ_WRITE_TIER2: u32 = 1 << 8;
    /// The consumer copies overlapping regions of one buffer, or of one texture subresource,
    /// through staging (vmmate-gpu `transfer`), so D3D11's CopyWithOverlap may be answered
    /// TRUE.
    pub const COPY_OVERLAP: u32 = 1 << 9;
    /// MTLGPUFamilyMac2 (ulong atomic min/max needs Apple9, or Apple8 with Mac2).
    pub const MAC2: u32 = 1 << 4;
    /// The GPU process's ulong atomic min/max self-test passed (vmmate-gpu `selftest`):
    /// D3D12 64-bit atomics (OPTIONS9 / OPTIONS11) may be answered TRUE. Producers that do
    /// not know the bit ignore it (same 1.22 layout).
    pub const ATOMIC64: u32 = 1 << 5;
    /// The consumer runs `Ext::DepthBounds` on this GPU (`VMMATE_D3D12_RASTER=1` and
    /// `setDepthTestMinBound:maxBound:` on its render encoders, macOS 26+): D3D12's
    /// DepthBoundsTestSupported may be answered TRUE and the producer may send the command.
    pub const DEPTH_BOUNDS: u32 = 1 << 6;
    /// The consumer runs with `VMMATE_D3D12_RASTER=1`: its DXIL translator puts
    /// rasterizer-ordered views in raster order groups and it keeps viewports and scissors
    /// past the first, so D3D12's ROVsSupported and VPAndRTArrayIndex may be answered TRUE.
    /// One bit covers both features (one switch turns both on); split it if a GPU process
    /// could ever run one without the other.
    pub const RASTER_ORDER: u32 = 1 << 7;
    /// The GPU process maps reserved textures (Metal placement sparse textures: macOS 26.4+
    /// `supportsPlacementSparse`, and the `Ext::TilePool` / `ReserveTexture` /
    /// `TileMappings` records, minor `crate::tiles::MINOR`). Producers that do not know the
    /// bit ignore it (same layout).
    pub const PLACEMENT_SPARSE: u32 = 1 << 10;
    /// The consumer built its ExecuteIndirect root fill kernel (vmmate-gpu `exec/roots.rs`,
    /// at executor start): a producer sends `Ext::IndirectCall` with root ops only when this
    /// is set, and takes the CPU route otherwise (minor `crate::MINOR_INDIRECT_CALL`).
    /// Producers that do not know the bit ignore
    /// it (same layout).
    pub const INDIRECT_ROOTS: u32 = 1 << 11;
    /// The consumer runs async compute lanes (`VMMATE_D3D12_ASYNC_COMPUTE=1`, a second Metal queue and
    /// event, and the bounded GPU event wait; `crate::asyncq`): the producer may send
    /// `Ext::QueueLane`, `Ext::LaneSignal` and `Ext::LaneWait`
    /// (docs/designs/d3d12-async-compute.md). Producers that do not know the bit ignore it.
    pub const ASYNC_COMPUTE: u32 = 1 << 12;
    /// The consumer runs D3D12 command lists natively on Metal 4 (`crate::cmd12`, the
    /// `Ext::ListClosed` family, minor `crate::MINOR_D3D12_MTL4`): it set this only
    /// with `VMMATE_D3D12_MTL4` on, a Metal 4 queue, allocator and argument tables created, and
    /// producer memory in reach (not the GPU process). Producers that do not know the bit
    /// ignore it.
    pub const D3D12_MTL4: u32 = 1 << 13;
    /// With [`D3D12_MTL4`]: the consumer runs Cmd12 `BeginQuery`, `EndQuery` and
    /// `ResolveQuery` (GPU occlusion queries and timestamps), so lists holding them
    /// may go native. Set with [`D3D12_MTL4`] once the executor's counter heap passed its clock
    /// bracket self-test (S5 part 2). Producers that do not know the bit
    /// ignore it.
    pub const D3D12_MTL4_QUERIES: u32 = 1 << 14;
    /// With [`D3D12_MTL4`]: the consumer runs Cmd12 `Predicate` (SetPredication, S5). Set with
    /// [`D3D12_MTL4`].
    pub const D3D12_MTL4_PREDICATION: u32 = 1 << 15;
    /// With [`D3D12_MTL4`]: the consumer runs Cmd12 `BeginPass` with the suspending and
    /// resuming flags (a render pass split across lists, S5). Set with
    /// [`D3D12_MTL4`].
    pub const D3D12_MTL4_SUSPEND: u32 = 1 << 16;
    /// With [`D3D12_MTL4`]: the consumer encodes a native list ahead from its `ListClosed`
    /// (S3b, docs/designs/d3d12-mtl4.md §5.7), so a producer wakes it at Close (a wake only: no
    /// pass ends, nothing is submitted). No consumer sets it yet.
    pub const D3D12_MTL4_EARLY: u32 = 1 << 17;
    /// With [`D3D12_MTL4`] and [`ASYNC_COMPUTE`]: the consumer orders an `Ext::Execute12` inside
    /// a lane-1 `Ext::QueueLane` bracket with that lane's work (the
    /// group waits for lane 1's work before it, lane 1's later work and signal points wait for
    /// the group), so a COMPUTE queue's lists may go native while async lanes run. Without it a
    /// producer replays every list of a queue on lane 1. Producers that do not know the bit
    /// ignore it.
    pub const D3D12_MTL4_LANES: u32 = 1 << 18;
}
/// Offset of the completed-fence word (8-aligned u64) from the ring base: the word a
/// producer in another process sleeps on (`os_sync_wait_on_address`, shared).
pub const FENCE_OFFSET: usize = OFF_FENCE;

/// Bytes of shared memory a ring with `capacity` data bytes needs.
pub const fn ring_bytes(capacity: usize) -> usize {
    HEADER_SIZE + capacity
}

/// Largest record (header + payload) a ring of `capacity` accepts: half the ring, so a
/// producer can always keep writing while the consumer drains the other half.
pub const fn max_record(capacity: usize) -> usize {
    capacity / 2
}

/// Ring-level errors: setup problems and framing corruption (fatal for the consumer).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RingError {
    /// Base pointer not 8-aligned.
    Misaligned,
    /// Mapping length is not `HEADER_SIZE` + a power-of-two capacity in range.
    BadSize,
    BadMagic,
    BadVersion {
        major: u16,
        minor: u16,
    },
    /// Header fields disagree with the mapping.
    BadHeader,
    /// A cursor is impossible (beyond capacity, unaligned, or moved backwards).
    BadCursor,
    /// A record header is impossible (length < 8, > max record, or beyond the write cursor).
    BadRecord,
}

impl RingError {
    /// Nonzero code written to the header status word.
    pub fn code(self) -> u32 {
        match self {
            RingError::Misaligned => 1,
            RingError::BadSize => 2,
            RingError::BadMagic => 3,
            RingError::BadVersion { .. } => 4,
            RingError::BadHeader => 5,
            RingError::BadCursor => 6,
            RingError::BadRecord => 7,
        }
    }
}

/// What [`Consumer::next_cmd`] can fail with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Framing is broken: the consumer is poisoned, the ring must be reset.
    Ring(RingError),
    /// One record was rejected; it has been skipped, later records are fine.
    Decode(DecodeError),
}

/// Why [`Producer::try_push`] did not write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushError {
    /// Not enough free space now: commit, kick the consumer, retry.
    Full,
    /// The record exceeds [`max_record`]: move the bytes to the upload heap.
    TooLarge,
    /// The consumer published an impossible read cursor.
    Corrupt,
}

fn check_size(len: usize) -> Result<usize, RingError> {
    let cap = len.checked_sub(HEADER_SIZE).ok_or(RingError::BadSize)?;
    if !cap.is_power_of_two() || !(MIN_CAPACITY..=MAX_CAPACITY).contains(&cap) {
        return Err(RingError::BadSize);
    }
    Ok(cap)
}

/// Initializes a ring header over `len` bytes at `base` (cursors zero, status ok).
///
/// # Safety
/// `base` must be valid for writes of `len` bytes, and no producer/consumer may be
/// attached to it during the call.
pub unsafe fn init(base: *mut u8, len: usize) -> Result<(), RingError> {
    if !(base as usize).is_multiple_of(RECORD_ALIGN) {
        return Err(RingError::Misaligned);
    }
    let cap = check_size(len)?;
    // SAFETY: caller guarantees `len >= HEADER_SIZE` writable bytes (checked above) and
    // exclusive access; all offsets are < HEADER_SIZE and 8-aligned fields are 8-aligned.
    unsafe {
        ptr::write_bytes(base, 0, HEADER_SIZE);
        ptr::write_unaligned(base.add(OFF_MAGIC) as *mut u32, MAGIC.to_le());
        ptr::write_unaligned(base.add(OFF_MAJOR) as *mut u16, VERSION_MAJOR.to_le());
        ptr::write_unaligned(base.add(OFF_MINOR) as *mut u16, VERSION_MINOR.to_le());
        ptr::write_unaligned(
            base.add(OFF_HEADER_SIZE) as *mut u32,
            (HEADER_SIZE as u32).to_le(),
        );
        ptr::write_unaligned(base.add(OFF_CAPACITY) as *mut u32, (cap as u32).to_le());
    }
    Ok(())
}

/// Shared view of an initialized ring: validated geometry + atomics.
struct Shared {
    base: *mut u8,
    cap: usize,
}

impl Shared {
    /// # Safety
    /// `base` valid for reads/writes of `len` bytes for the lifetime of the result.
    unsafe fn attach(base: *mut u8, len: usize) -> Result<Shared, RingError> {
        if !(base as usize).is_multiple_of(RECORD_ALIGN) {
            return Err(RingError::Misaligned);
        }
        let cap = check_size(len)?;
        // SAFETY: `len >= HEADER_SIZE` checked; header fields are read once into locals
        // (volatile: the peer may share this memory), so later changes cannot affect us.
        let (magic, major, minor, hsize, hcap) = unsafe {
            (
                u32::from_le(ptr::read_volatile(base.add(OFF_MAGIC) as *const u32)),
                u16::from_le(ptr::read_volatile(base.add(OFF_MAJOR) as *const u16)),
                u16::from_le(ptr::read_volatile(base.add(OFF_MINOR) as *const u16)),
                u32::from_le(ptr::read_volatile(base.add(OFF_HEADER_SIZE) as *const u32)),
                u32::from_le(ptr::read_volatile(base.add(OFF_CAPACITY) as *const u32)),
            )
        };
        if magic != MAGIC {
            return Err(RingError::BadMagic);
        }
        if major != VERSION_MAJOR {
            return Err(RingError::BadVersion { major, minor });
        }
        if hsize as usize != HEADER_SIZE || hcap as usize != cap {
            return Err(RingError::BadHeader);
        }
        Ok(Shared { base, cap })
    }
    /// The same ring for a handle that outlives this borrow (its maker's contract says how long).
    fn view(&self) -> Shared {
        Shared {
            base: self.base,
            cap: self.cap,
        }
    }
    fn atomic64(&self, off: usize) -> &AtomicU64 {
        // SAFETY: off is one of the 8-aligned header offsets, base is 8-aligned and valid
        // for the attach lifetime; AtomicU64 has u64's layout and tolerates concurrent
        // access from the peer.
        unsafe { &*(self.base.add(off) as *const AtomicU64) }
    }
    fn write(&self) -> &AtomicU64 {
        self.atomic64(OFF_WRITE)
    }
    fn read(&self) -> &AtomicU64 {
        self.atomic64(OFF_READ)
    }
    fn fence(&self) -> &AtomicU64 {
        self.atomic64(OFF_FENCE)
    }
    fn progress(&self) -> &AtomicU64 {
        self.atomic64(OFF_PROGRESS)
    }
    fn status(&self) -> &AtomicU32 {
        // SAFETY: as atomic64; OFF_STATUS is 4-aligned.
        unsafe { &*(self.base.add(OFF_STATUS) as *const AtomicU32) }
    }
    fn gpu_hung(&self) -> &AtomicU32 {
        // SAFETY: as atomic64; OFF_GPU_HUNG is 4-aligned, inside the header.
        unsafe { &*(self.base.add(OFF_GPU_HUNG) as *const AtomicU32) }
    }
    fn consumer_minor(&self) -> &AtomicU32 {
        // SAFETY: as atomic64; OFF_CONSUMER_MINOR is 4-aligned, inside the header.
        unsafe { &*(self.base.add(OFF_CONSUMER_MINOR) as *const AtomicU32) }
    }
    fn vblank(&self) -> &crate::vsync::VBlankCell {
        // SAFETY: OFF_VBLANK is 8-aligned and the cell lies inside the header (asserted at
        // OFF_VBLANK), base is 8-aligned and valid for the attach lifetime; the cell is
        // all atomics, so concurrent access from the peer is defined.
        unsafe { &*(self.base.add(OFF_VBLANK) as *const crate::vsync::VBlankCell) }
    }
    fn read_waiters(&self) -> &AtomicU32 {
        self.word32(OFF_READ_WAITERS)
    }
    fn fence_waiters(&self) -> &AtomicU32 {
        self.word32(OFF_FENCE_WAITERS)
    }
    fn wake_flags(&self) -> &AtomicU32 {
        self.word32(OFF_WAKE_FLAGS)
    }
    fn sleep_flags(&self) -> &AtomicU32 {
        self.word32(OFF_SLEEP_FLAGS)
    }
    fn word32(&self, off: usize) -> &AtomicU32 {
        // SAFETY: as atomic64; `off` is one of the 4-aligned header offsets inside the header.
        unsafe { &*(self.base.add(off) as *const AtomicU32) }
    }
    fn data(&self) -> *mut u8 {
        // SAFETY: HEADER_SIZE < len, checked at attach.
        unsafe { self.base.add(HEADER_SIZE) }
    }
    /// Copies `src` into the data area at absolute position `pos`, wrapping at the end.
    ///
    /// # Safety
    /// The caller owns the byte range `[pos, pos + src.len())` (mod capacity), and
    /// `src.len() <= cap`.
    #[inline(always)]
    unsafe fn copy_in(&self, pos: u64, src: &[u8]) {
        let off = pos as usize & (self.cap - 1);
        let first = src.len().min(self.cap - off);
        // SAFETY: off + first <= cap and src.len() - first <= cap: both ranges are inside
        // the data area, which does not overlap `src` (caller-owned memory).
        unsafe {
            ptr::copy_nonoverlapping(src.as_ptr(), self.data().add(off), first);
            ptr::copy_nonoverlapping(src.as_ptr().add(first), self.data(), src.len() - first);
        }
    }
    /// Copies out of the data area at absolute position `pos` into `dst`, wrapping.
    ///
    /// # Safety
    /// `dst.len() <= cap`. (The range may race with a misbehaving producer; the copy is
    /// then garbage but in bounds, and only the private copy is ever interpreted.)
    #[inline(always)]
    unsafe fn copy_out(&self, pos: u64, dst: &mut [u8]) {
        let off = pos as usize & (self.cap - 1);
        let first = dst.len().min(self.cap - off);
        // SAFETY: as copy_in, reversed.
        unsafe {
            ptr::copy_nonoverlapping(self.data().add(off), dst.as_mut_ptr(), first);
            if first < dst.len() {
                ptr::copy_nonoverlapping(
                    self.data(),
                    dst.as_mut_ptr().add(first),
                    dst.len() - first,
                );
            }
        }
    }
}

const fn align_up(n: usize) -> usize {
    (n + RECORD_ALIGN - 1) & !(RECORD_ALIGN - 1)
}

/// The producer end (vmmate-d3d, Windows side). Not thread-safe: one device thread (or
/// the device lock) owns it. No allocation.
pub struct Producer {
    ring: Shared,
    write: u64,
    published: u64,
    read_cache: u64,
}

// SAFETY: the producer only touches producer-owned ring bytes and atomics; moving it to
// another thread is fine (the raw pointer is the only !Send part).
unsafe impl Send for Producer {}

/// Writes into the ring at an absolute position, wrapping (one record at a time).
struct RingSink<'r> {
    ring: &'r Shared,
    pos: u64,
}

impl Sink for RingSink<'_> {
    #[inline(always)]
    fn put(&mut self, bytes: &[u8]) {
        // SAFETY: try_push reserved [start, start + stride) for this record and the
        // encoder writes exactly payload_len bytes after the header, within the stride.
        unsafe { self.ring.copy_in(self.pos, bytes) };
        self.pos += bytes.len() as u64;
    }
}

/// Writes at a raw pointer into a contiguous, reserved part of the data area.
struct LinearSink(*mut u8);

impl Sink for LinearSink {
    #[inline(always)]
    fn put(&mut self, bytes: &[u8]) {
        // SAFETY: try_push checked that the whole record (stride bytes) fits contiguously
        // from the start pointer, and encode_record writes exactly `stride` bytes.
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), self.0, bytes.len());
            self.0 = self.0.add(bytes.len());
        }
    }
}

impl Producer {
    /// Attaches to a ring initialized by [`init`], continuing at its current write cursor.
    ///
    /// # Safety
    /// `base` must stay valid for reads/writes of `len` bytes while the producer lives,
    /// and there must be at most one producer per ring.
    pub unsafe fn attach(base: *mut u8, len: usize) -> Result<Producer, RingError> {
        // SAFETY: forwarded caller contract.
        let ring = unsafe { Shared::attach(base, len)? };
        let write = ring.write().load(Ordering::Relaxed);
        let read_cache = ring.read().load(Ordering::Acquire);
        Ok(Producer {
            ring,
            write,
            published: write,
            read_cache,
        })
    }

    pub fn capacity(&self) -> usize {
        self.ring.cap
    }

    /// Appends one command (not yet visible to the consumer until [`commit`]).
    ///
    /// [`commit`]: Producer::commit
    #[inline]
    pub fn try_push<C: Command + ?Sized>(&mut self, cmd: &C) -> Result<(), PushError> {
        let len = RECORD_HEADER + cmd.payload_len();
        if len > max_record(self.ring.cap) {
            return Err(PushError::TooLarge);
        }
        let stride = align_up(len) as u64;
        let cap = self.ring.cap as u64;
        if self.write - self.read_cache + stride > cap {
            let read = self.ring.read().load(Ordering::Acquire);
            // A sane consumer never runs ahead of what we published nor goes backwards.
            if read < self.read_cache || read > self.published {
                return Err(PushError::Corrupt);
            }
            self.read_cache = read;
            if self.write - read + stride > cap {
                return Err(PushError::Full);
            }
        }
        let off = self.write as usize & (self.ring.cap - 1);
        if off + stride as usize <= self.ring.cap {
            // Fast path (all but records spanning the end): plain stores at a pointer.
            // SAFETY: [off, off + stride) is inside the data area and producer-owned.
            let mut s = LinearSink(unsafe { self.ring.data().add(off) });
            Self::encode_record(&mut s, cmd, len, stride as usize);
        } else {
            let mut s = RingSink {
                ring: &self.ring,
                pos: self.write,
            };
            Self::encode_record(&mut s, cmd, len, stride as usize);
        }
        self.write += stride;
        Ok(())
    }

    #[inline(always)]
    fn encode_record<S: Sink, C: Command + ?Sized>(s: &mut S, cmd: &C, len: usize, stride: usize) {
        s.u32(len as u32);
        s.put(&cmd.opcode().to_le_bytes());
        s.put(&0u16.to_le_bytes());
        cmd.encode_payload(s);
        s.put(&[0u8; RECORD_ALIGN][..stride - len]);
    }

    /// Like [`try_push`](Producer::try_push), but when the ring is full commits and calls
    /// `kick` (which must return once the consumer has made room — e.g. the synchronous
    /// unix call that drains), then retries once.
    pub fn push_or_kick<C: Command + ?Sized>(
        &mut self,
        cmd: &C,
        kick: impl FnOnce(),
    ) -> Result<(), PushError> {
        match self.try_push(cmd) {
            Err(PushError::Full) => {
                self.commit();
                kick();
                self.try_push(cmd)
            }
            r => r,
        }
    }

    /// Publishes everything pushed so far (one Release store). Returns whether there was
    /// anything new, i.e. whether the consumer needs a kick.
    #[inline]
    pub fn commit(&mut self) -> bool {
        if self.write == self.published {
            return false;
        }
        self.ring.write().store(self.write, Ordering::Release);
        self.published = self.write;
        true
    }

    /// Bytes pushed since the last [`commit`](Producer::commit): what the next commit publishes.
    pub fn unpublished_bytes(&self) -> u64 {
        self.write - self.published
    }

    /// The write position: bytes of records pushed so far, published or not (a monotonic
    /// byte count, not an offset into the ring).
    pub fn written(&self) -> u64 {
        self.write
    }

    /// The ring's cursors and the consumer's health words as a handle another thread can read
    /// while this producer is used elsewhere ([`SpaceCell`]: atomic loads, no lock).
    ///
    /// # Safety
    /// The ring mapping must stay valid for as long as the cell (or any use of it) lives.
    pub unsafe fn space_cell(&self) -> SpaceCell {
        SpaceCell(Shared {
            base: self.ring.base,
            cap: self.ring.cap,
        })
    }

    /// Bytes pushed but not yet consumed (as of the last read-cursor refresh).
    pub fn pending_bytes(&self) -> u64 {
        self.write - self.read_cache
    }

    /// Last fence value the consumer reported complete.
    pub fn completed_fence(&self) -> u64 {
        self.ring.fence().load(Ordering::Acquire)
    }

    /// The consumer's published read cursor (one Acquire load).
    pub fn consumer_read(&self) -> u64 {
        self.ring.read().load(Ordering::Acquire)
    }

    /// G21: whether the consumer wakes the read cursor's sleepers, so the executor's wait takes
    /// [`WAIT_READ`] (one Acquire load; false from consumers before it).
    pub fn read_wake(&self) -> bool {
        self.ring.wake_flags().load(Ordering::Acquire) & wake_flags::READ != 0
    }

    /// The consumer's progress: bytes of records it has taken (one Relaxed load; 0 from
    /// consumers that predate the field). A full ring's wait tells a busy consumer from a stuck
    /// one by it (KA1).
    pub fn consumer_progress(&self) -> u64 {
        self.ring.progress().load(Ordering::Relaxed)
    }

    /// The consumer's progress word as a handle another thread can read while this producer
    /// is used elsewhere ([`ProgressCell::get`]).
    ///
    /// # Safety
    /// The ring mapping must stay valid for as long as the cell (or any use of it) lives.
    pub unsafe fn progress_cell(&self) -> ProgressCell {
        ProgressCell(self.ring.progress() as *const AtomicU64)
    }

    /// The completed-fence word as a handle another thread can read while this producer is
    /// used elsewhere ([`FenceCell::get`]: one Acquire load, no lock).
    ///
    /// # Safety
    /// The ring mapping must stay valid for as long as the cell (or any use of it) lives.
    pub unsafe fn fence_cell(&self) -> FenceCell {
        FenceCell(self.ring.view())
    }

    /// The attached consumer's protocol minor version (0: none yet, or older than 1.4).
    pub fn consumer_minor(&self) -> u16 {
        self.ring.consumer_minor().load(Ordering::Acquire) as u16
    }

    /// The consumer's GPU hello (protocol 1.22), or None (an older consumer, none attached
    /// yet, or one that published none: an in-process drain without a GPU).
    pub fn gpu_hello(&self) -> Option<GpuHello> {
        if self.consumer_minor() < 22
            || self.ring.word32(OFF_HELLO_VERSION).load(Ordering::Acquire) != HELLO_VERSION
        {
            return None;
        }
        let h = GpuHello {
            apple_family: self.ring.word32(OFF_HELLO_FAMILY).load(Ordering::Relaxed),
            flags: self.ring.word32(OFF_HELLO_FLAGS).load(Ordering::Relaxed),
            working_set: self
                .ring
                .atomic64(OFF_HELLO_WORKING_SET)
                .load(Ordering::Relaxed),
            max_buffer: self
                .ring
                .atomic64(OFF_HELLO_MAX_BUFFER)
                .load(Ordering::Relaxed),
        };
        (h.apple_family != 0).then_some(h)
    }

    /// The display's vblank clock the consumer last published (VS1), or None: an older
    /// consumer, none yet, no display link on its side, or no consistent read.
    pub fn vblank(&self) -> Option<crate::vsync::VBlank> {
        self.ring.vblank().load()
    }

    /// The consumer's live words: (memory pressure 0 normal / 1 warn / 2 critical, bytes its
    /// GPU device has allocated). (0, 0) without a hello.
    pub fn gpu_live(&self) -> (u32, u64) {
        if self.gpu_hello().is_none() {
            return (0, 0);
        }
        (
            self.ring.word32(OFF_LIVE_PRESSURE).load(Ordering::Relaxed),
            self.ring
                .atomic64(OFF_LIVE_ALLOCATED)
                .load(Ordering::Relaxed),
        )
    }

    /// Whether the consumer reports its GPU hung ([`Consumer::set_gpu_hung`]; false from
    /// consumers that predate the field).
    pub fn gpu_hung(&self) -> bool {
        self.ring.gpu_hung().load(Ordering::Relaxed) != 0
    }

    /// Whether the consumer latched device-removed ([`Consumer::set_gpu_removed`]): it runs no
    /// more draws or dispatches, so the API reports the device removed.
    pub fn gpu_removed(&self) -> bool {
        self.ring.gpu_hung().load(Ordering::Relaxed) == GPU_REMOVED
    }

    /// The consumer's status word: `None` if healthy, else its [`RingError::code`].
    pub fn consumer_status(&self) -> Option<u32> {
        match self.ring.status().load(Ordering::Acquire) {
            0 => None,
            c => Some(c),
        }
    }
}

/// The consumer end (Unix side, feeding vmmate-metal). Copy-out mode (the default) copies each
/// record into one private scratch buffer that grows to the largest record seen (no per-command
/// allocation after warm-up); trust mode ([`Consumer::set_trusted`]) decodes contiguous records in
/// place and uses the scratch buffer only for records spanning the end of the data area.
pub struct Consumer {
    ring: Shared,
    read: u64,
    published: u64,
    write_cache: u64,
    /// Bytes taken after which the read cursor is published mid-drain (a quarter ring unless
    /// [`Consumer::set_release_every`] says less).
    release_every: u64,
    scratch: Vec<u8>,
    poisoned: Option<RingError>,
    /// `read` again, in memory of this process a [`PeekRing`] of this consumer reads: stored
    /// after every record taken (one plain store; nothing the producer can write).
    peek_at: Arc<AtomicU64>,
    /// In-process trust mode ([`Consumer::set_trusted`]): records are decoded in place.
    trusted: bool,
    /// Payload bytes copied out of the ring ([`Consumer::copied_bytes`]).
    copied: u64,
    /// G21: wakes the read cursor's sleepers ([`Consumer::set_read_wake`]).
    read_wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// One framed record: its opcode, flags, payload length, and where the payload is (its offset
/// in the data area when decoded in place, `None` when copied to the consumer's scratch).
struct Record {
    opcode: u16,
    flags: u16,
    len: usize,
    at: Option<usize>,
}

// SAFETY: as Producer.
unsafe impl Send for Consumer {}

impl Consumer {
    /// Attaches to a ring initialized by [`init`], continuing at its current read cursor.
    ///
    /// # Safety
    /// `base` must stay valid for reads/writes of `len` bytes while the consumer lives,
    /// and there must be at most one consumer per ring. (The bytes may be written
    /// concurrently by a misbehaving producer; that yields errors, not UB in our code.)
    pub unsafe fn attach(base: *mut u8, len: usize) -> Result<Consumer, RingError> {
        // SAFETY: forwarded caller contract.
        let ring = unsafe { Shared::attach(base, len)? };
        let read = ring.read().load(Ordering::Relaxed);
        if !(read as usize).is_multiple_of(RECORD_ALIGN) {
            return Err(RingError::BadCursor);
        }
        ring.consumer_minor()
            .store(u32::from(VERSION_MINOR), Ordering::Release);
        ring.wake_flags().store(0, Ordering::Release);
        let release_every = (ring.cap / 4) as u64;
        Ok(Consumer {
            ring,
            read,
            published: read,
            write_cache: read,
            release_every,
            scratch: Vec::new(),
            poisoned: None,
            peek_at: Arc::new(AtomicU64::new(read)),
            trusted: false,
            copied: 0,
            read_wake: None,
        })
    }

    /// In-process trust mode (G13, `VMMATE_GPU_TRUST_INPROC`): `true` decodes records in place
    /// from the ring instead of copying each one out first. Only for a producer in this process
    /// (it can write any of this process's memory anyway); a producer in another process keeps the
    /// copy-out (the default), which is what stops it changing bytes between validation and use.
    pub fn set_trusted(&mut self, on: bool) {
        self.trusted = on;
    }

    /// Whether records are decoded in place ([`Consumer::set_trusted`]).
    pub fn trusted(&self) -> bool {
        self.trusted
    }

    /// Payload bytes this consumer copied out of the ring so far (the 8-byte header, loaded once
    /// into a local in both modes, is not counted): every payload byte in copy-out mode, only
    /// those of records spanning the end of the data area in trust mode.
    pub fn copied_bytes(&self) -> u64 {
        self.copied
    }

    /// G21 (`VMMATE_D3D_WAIT_WORD`): `wake` wakes every thread sleeping on the read cursor; it
    /// runs after a publish of the cursor, an error or a GPU hang change, and only while a
    /// sleeper is registered in the header ([`crate::waitword`]). Advertised to the producer
    /// ([`wake_flags::READ`], [`Producer::read_wake`]); `None` withdraws it.
    pub fn set_read_wake(&mut self, wake: Option<Arc<dyn Fn() + Send + Sync>>) {
        let flags = self.ring.wake_flags();
        if wake.is_some() {
            flags.fetch_or(wake_flags::READ, Ordering::Release);
        } else {
            flags.fetch_and(!wake_flags::READ, Ordering::Release);
        }
        self.read_wake = wake;
    }

    fn wake_readers(&self) {
        if let Some(w) = &self.read_wake {
            crate::waitword::wake_waiters(self.ring.read_waiters(), || w());
        }
    }

    /// The consumer found the ring broken outside `next_cmd`/`next_any` (the compile lookahead's
    /// check of a record it ran ahead): the producer sees `e` in the status word, as for any ring
    /// error.
    pub fn fail(&mut self, e: RingError) {
        self.poison(e);
    }

    fn poison(&mut self, e: RingError) -> Error {
        self.poisoned = Some(e);
        self.ring.status().store(e.code(), Ordering::Release);
        self.wake_readers();
        Error::Ring(e)
    }

    /// Publishes the read cursor, freeing consumed space for the producer.
    #[inline]
    pub fn release(&mut self) {
        self.publish(self.read);
    }

    #[inline]
    fn publish(&mut self, to: u64) {
        if to > self.published {
            self.ring.read().store(to, Ordering::Release);
            self.published = to;
            self.wake_readers();
        }
    }

    /// Publishes the read cursor mid-drain every `bytes` taken (clamped to 8 bytes .. a quarter
    /// ring, the default): a producer blocked on a full ring resumes once that much was
    /// consumed instead of a quarter ring (KA1, `VMMATE_GPU_KICK_ASYNC`). Each publish is one
    /// Release store to the consumer's own line.
    pub fn set_release_every(&mut self, bytes: u64) {
        self.release_every = bytes.clamp(RECORD_ALIGN as u64, (self.ring.cap / 4) as u64);
    }

    /// Advertises an older protocol minor than this build decodes (stored where the
    /// producer reads [`Producer::consumer_minor`]): a consumer that cannot serve newer
    /// opcodes keeps the producer from sending them, e.g. an executor in another process
    /// cannot reach producer memory (1.4 `BufferMemory`, 1.5 `ReadbackMemory`).
    pub fn advertise_minor(&self, minor: u16) {
        let minor = minor.min(VERSION_MINOR);
        self.ring
            .consumer_minor()
            .store(u32::from(minor), Ordering::Release);
    }

    /// Publishes this consumer's GPU hello (protocol 1.22): the fields first, the version word
    /// last (Release), so a producer that sees the version sees the fields.
    pub fn publish_hello(&self, h: &GpuHello) {
        let r = &self.ring;
        r.word32(OFF_HELLO_FAMILY)
            .store(h.apple_family, Ordering::Relaxed);
        r.word32(OFF_HELLO_FLAGS).store(h.flags, Ordering::Relaxed);
        r.atomic64(OFF_HELLO_WORKING_SET)
            .store(h.working_set, Ordering::Relaxed);
        r.atomic64(OFF_HELLO_MAX_BUFFER)
            .store(h.max_buffer, Ordering::Relaxed);
        r.word32(OFF_HELLO_VERSION)
            .store(HELLO_VERSION, Ordering::Release);
    }

    /// Publishes the display's vblank clock for the producer (VS1). The consumer is the only
    /// writer of its ring's cell (its drains are serialized), as the seqlock requires.
    pub fn publish_vblank(&self, v: &crate::vsync::VBlank) {
        self.ring.vblank().store(v);
    }

    /// Refreshes the live words (memory pressure 0 / 1 / 2, bytes allocated on the GPU).
    pub fn set_gpu_live(&self, pressure: u32, allocated: u64) {
        self.ring
            .word32(OFF_LIVE_PRESSURE)
            .store(pressure, Ordering::Relaxed);
        self.ring
            .atomic64(OFF_LIVE_ALLOCATED)
            .store(allocated, Ordering::Relaxed);
    }

    /// Reports whether this consumer's GPU is hung (the producer reads it through
    /// [`ProgressCell::gpu_hung`]). Stored only on a change (one Relaxed load otherwise).
    pub fn set_gpu_hung(&self, hung: bool) {
        let w = self.ring.gpu_hung();
        let v = u32::from(hung);
        let now = w.load(Ordering::Relaxed);
        if now != v
            && now != GPU_REMOVED
            && w.compare_exchange(now, v, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            self.wake_readers();
        }
    }

    /// Latches device-removed ([`GPU_REMOVED`]): this consumer runs no more draws or dispatches.
    /// Never cleared, not even by [`Self::set_gpu_hung`].
    pub fn set_gpu_removed(&self) {
        self.ring.gpu_hung().store(GPU_REMOVED, Ordering::Release);
        self.wake_readers();
    }

    /// Whether the producer has committed records not consumed yet (one Acquire load).
    pub fn has_pending(&self) -> bool {
        self.ring.write().load(Ordering::Acquire) != self.read
    }

    /// Reports `value` complete (the producer recycles upload-heap space up to it).
    /// Monotonic: a value below the one already reported is ignored (the executor thread
    /// and a completion thread may both report, see [`Consumer::fence_cell`]).
    pub fn signal_fence(&self, value: u64) {
        self.ring.fence().fetch_max(value, Ordering::AcqRel);
    }

    /// The completed-fence word as a handle another thread can report through while this
    /// consumer keeps running (an executor's GPU-completion thread: fences then complete
    /// when the GPU finishes, without waiting for the producer's next kick).
    ///
    /// # Safety
    /// The ring mapping must stay valid for as long as the cell (or any use of it) lives;
    /// the attach contract covers only the consumer's own lifetime.
    pub unsafe fn fence_cell(&self) -> FenceCell {
        FenceCell(self.ring.view())
    }

    /// The ring position of the next record this consumer takes (its private read cursor; the
    /// compile lookahead tells a record it ran ahead by it).
    pub fn position(&self) -> u64 {
        self.read
    }

    /// A read-only cursor over the records ahead of this consumer (compile lookahead).
    ///
    /// # Safety
    /// The ring mapping must stay valid for as long as the handle is used. (Its window starts at
    /// this consumer's own position, which the handle reads from this process's memory, so use
    /// it on the thread that drives this consumer: there it is exact.)
    pub unsafe fn peek_ring(&self) -> PeekRing {
        PeekRing {
            base: self.ring.base,
            cap: self.ring.cap,
            at: self.peek_at.clone(),
        }
    }

    /// The next 1.0 command, `None` when the ring is empty (the read cursor is then
    /// published). A `Decode` error skips one record (1.1 opcodes are `UnknownOpcode`
    /// here); a `Ring` error is permanent.
    ///
    /// The command borrows this consumer: in trust mode its slices point into the ring, whose
    /// bytes stay the consumer's only until its next call (never keep them past the command).
    #[inline]
    pub fn next_cmd(&mut self) -> Option<Result<Cmd<'_>, Error>> {
        let rec = match self.next_record()? {
            Ok(r) => r,
            Err(e) => return Some(Err(e)),
        };
        Some(Cmd::decode(rec.opcode, rec.flags, self.payload(&rec)).map_err(Error::Decode))
    }

    /// Like [`next_cmd`](Consumer::next_cmd), decoding every known protocol version.
    #[inline]
    pub fn next_any(&mut self) -> Option<Result<Any<'_>, Error>> {
        let rec = match self.next_record()? {
            Ok(r) => r,
            Err(e) => return Some(Err(e)),
        };
        Some(Any::decode(rec.opcode, rec.flags, self.payload(&rec)).map_err(Error::Decode))
    }

    /// The payload of `rec`, the record [`next_record`](Self::next_record) just framed.
    #[inline(always)]
    fn payload(&self, rec: &Record) -> &[u8] {
        match rec.at {
            // SAFETY: next_record checked that [at, at + len) lies inside the data area (one
            // contiguous piece) and holds a whole committed record the consumer has not
            // released: the published read cursor stays at or below its start until the next
            // call to next_record or release, which needs `&mut self` and so ends this borrow.
            // The producer writes only below the published read cursor plus capacity, and the
            // mapping outlives the consumer (attach contract). Trust mode only: the producer is in
            // this process and follows that protocol.
            Some(at) => unsafe { core::slice::from_raw_parts(self.ring.data().add(at), rec.len) },
            None => &self.scratch[..rec.len],
        }
    }

    /// Frames the next record: in trust mode a contiguous one is left in place, otherwise its
    /// payload is copied into `scratch[..len]`.
    #[inline(always)]
    fn next_record(&mut self) -> Option<Result<Record, Error>> {
        if let Some(e) = self.poisoned {
            return Some(Err(Error::Ring(e)));
        }
        let cap = self.ring.cap as u64;
        if self.read == self.write_cache {
            self.release();
            let w = self.ring.write().load(Ordering::Acquire);
            if w < self.read || w - self.read > cap || !(w as usize).is_multiple_of(RECORD_ALIGN) {
                return Some(Err(self.poison(RingError::BadCursor)));
            }
            self.write_cache = w;
            if w == self.read {
                return None;
            }
        }
        let avail = self.write_cache - self.read;
        let mut hdr = [0u8; RECORD_HEADER];
        // SAFETY: RECORD_HEADER <= cap. avail >= 8 since cursors are 8-aligned and differ.
        unsafe { self.ring.copy_out(self.read, &mut hdr) };
        let len = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        let opcode = u16::from_le_bytes([hdr[4], hdr[5]]);
        let flags = u16::from_le_bytes([hdr[6], hdr[7]]);
        if len < RECORD_HEADER || len > max_record(self.ring.cap) || align_up(len) as u64 > avail {
            return Some(Err(self.poison(RingError::BadRecord)));
        }
        let payload_len = len - RECORD_HEADER;
        let start = self.read;
        let off = start as usize & (self.ring.cap - 1);
        let at = if self.trusted && off + len <= self.ring.cap {
            Some(off + RECORD_HEADER)
        } else {
            if self.scratch.len() < payload_len {
                self.scratch.resize(payload_len, 0);
            }
            // SAFETY: payload_len < max_record <= cap; the payload follows the header.
            unsafe {
                self.ring.copy_out(
                    start + RECORD_HEADER as u64,
                    &mut self.scratch[..payload_len],
                )
            };
            self.copied += payload_len as u64;
            None
        };
        self.read += align_up(len) as u64;
        // a store to a line only the consumer writes (the producer reads it when a fence
        // waits long): cheap per record
        self.ring.progress().store(self.read, Ordering::Relaxed);
        self.peek_at.store(self.read, Ordering::Relaxed);
        if self.read - self.published >= self.release_every {
            // a record decoded in place is the caller's until the next call: free only the
            // space before it (the next call or the empty-ring release frees the rest)
            self.publish(if at.is_some() { start } else { self.read });
        }
        Some(Ok(Record {
            opcode,
            flags,
            len: payload_len,
            at,
        }))
    }
}

/// A second, read-only cursor over the records the producer committed and the consumer has not
/// taken yet (compile lookahead, docs/designs/compile-lookahead.md). It never moves the consumer's
/// cursors, never writes to the ring and never poisons it: whatever it reads is a hint, and the
/// consumer still validates and decodes every record itself when it takes it (from its own copy in
/// copy-out mode, in place in trust mode, [`Consumer::set_trusted`]). A framing
/// violation ends the peek (None) and nothing else. Where its window starts is the consumer's own
/// word, not one in the ring: the producer chooses what the peek reads only by what it commits.
#[derive(Clone)]
pub struct PeekRing {
    base: *mut u8,
    cap: usize,
    /// The consumer's read position ([`Consumer::peek_ring`]).
    at: Arc<AtomicU64>,
}

/// One record framed by [`PeekRing::frame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeekRecord {
    pub opcode: u16,
    pub flags: u16,
    /// Ring position of the record's header.
    pub at: u64,
    /// Ring position of the record after it.
    pub next: u64,
    payload_len: usize,
}

impl PeekRecord {
    pub fn payload_len(&self) -> usize {
        self.payload_len
    }
}

impl PeekRing {
    /// Which ring this is (its mapping's address): positions of two rings are not comparable.
    pub fn id(&self) -> usize {
        self.base as usize
    }

    fn shared(&self) -> Shared {
        Shared {
            base: self.base,
            cap: self.cap,
        }
    }

    /// The window a peek may read: (the consumer's position, the committed write cursor). The
    /// position is the consumer's private read cursor, which it stores after every record it
    /// takes (where it attached, before the first), so on the consumer's own thread this is
    /// exactly the record after the one it is executing, whatever the ring's shared words say.
    /// None when the write cursor does not make a valid window with it (the consumer reports
    /// that itself).
    pub fn bounds(&self) -> Option<(u64, u64)> {
        let at = self.at.load(Ordering::Relaxed);
        let w = self.shared().write().load(Ordering::Acquire);
        let aligned = |v: u64| (v as usize).is_multiple_of(RECORD_ALIGN);
        (w >= at && w - at <= self.cap as u64 && aligned(at) && aligned(w)).then_some((at, w))
    }

    /// Frames the record at `at`, which must lie in a window [`bounds`](Self::bounds) returned
    /// (`end` its write cursor), with the checks the consumer makes. None: no whole record there.
    pub fn frame(&self, at: u64, end: u64) -> Option<PeekRecord> {
        if at >= end || end - at > self.cap as u64 || !(at as usize).is_multiple_of(RECORD_ALIGN) {
            return None;
        }
        let mut hdr = [0u8; RECORD_HEADER];
        // SAFETY: RECORD_HEADER <= cap; copy_out wraps inside the data area.
        unsafe { self.shared().copy_out(at, &mut hdr) };
        let len = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        if len < RECORD_HEADER || len > max_record(self.cap) || align_up(len) as u64 > end - at {
            return None;
        }
        Some(PeekRecord {
            opcode: u16::from_le_bytes([hdr[4], hdr[5]]),
            flags: u16::from_le_bytes([hdr[6], hdr[7]]),
            at,
            next: at + align_up(len) as u64,
            payload_len: len - RECORD_HEADER,
        })
    }

    /// The first 8 bytes of `rec`'s payload (zeros past its end): where a create record keeps its
    /// ids (`lookahead::created_ids`), read without copying the rest.
    pub fn payload_head(&self, rec: &PeekRecord) -> [u8; 8] {
        let mut head = [0u8; 8];
        let n = rec.payload_len.min(8);
        // SAFETY: as `payload`: n <= payload_len, which frame checked.
        unsafe {
            self.shared()
                .copy_out(rec.at + RECORD_HEADER as u64, &mut head[..n])
        };
        head
    }

    /// Copies `rec`'s payload once into `scratch` (grown to the largest payload asked for) and returns
    /// that private copy: decode it, never the ring.
    pub fn payload<'s>(&self, rec: &PeekRecord, scratch: &'s mut Vec<u8>) -> &'s [u8] {
        if scratch.len() < rec.payload_len {
            scratch.resize(rec.payload_len, 0);
        }
        // SAFETY: payload_len < max_record <= cap (checked by frame); the payload follows the header.
        unsafe {
            self.shared().copy_out(
                rec.at + RECORD_HEADER as u64,
                &mut scratch[..rec.payload_len],
            )
        };
        &scratch[..rec.payload_len]
    }
}

/// The consumer's completed-fence word, shared with another thread
/// ([`Consumer::fence_cell`]).
pub struct FenceCell(Shared);

// SAFETY: the pointer addresses an atomic in shared memory (valid per `fence_cell`'s
// contract); only atomic operations go through it.
unsafe impl Send for FenceCell {}
// SAFETY: as above.
unsafe impl Sync for FenceCell {}

impl FenceCell {
    /// Reports `value` complete (monotonic, like [`Consumer::signal_fence`]).
    pub fn signal(&self, value: u64) {
        self.0.fence().fetch_max(value, Ordering::AcqRel);
    }

    /// The last value reported complete.
    pub fn get(&self) -> u64 {
        self.0.fence().load(Ordering::Acquire)
    }

    /// Latches device-removed ([`GPU_REMOVED`]) on the ring header's hung word, for a
    /// completion thread.
    pub fn set_gpu_removed(&self) {
        self.0.gpu_hung().store(GPU_REMOVED, Ordering::Release);
    }
}

/// The ring's published cursors and the consumer's health words, readable from another thread
/// without the producer ([`Producer::space_cell`]): how much room the ring has, for a thread that
/// waits for room before it takes the lock that owns the producer (`VMMATE_RING_SPACE_WAIT`).
/// Cursors are monotonic byte counts, so a comparison of two of them never sees a wrapped value.
pub struct SpaceCell(Shared);

// SAFETY: the base addresses a ring header valid per `space_cell`'s contract; only atomic loads
// of its words go through it.
unsafe impl Send for SpaceCell {}
// SAFETY: as above.
unsafe impl Sync for SpaceCell {}

impl SpaceCell {
    /// Data bytes the ring holds.
    pub fn capacity(&self) -> u64 {
        self.0.cap as u64
    }

    /// The consumer's published read cursor (one Acquire load): everything below it was taken.
    pub fn read(&self) -> u64 {
        self.0.read().load(Ordering::Acquire)
    }

    /// The producer's published write cursor (one Acquire load): what the last commit published.
    pub fn published(&self) -> u64 {
        self.0.write().load(Ordering::Acquire)
    }

    /// The consumer's status word: `None` if healthy, else its [`RingError::code`].
    pub fn consumer_status(&self) -> Option<u32> {
        match self.0.status().load(Ordering::Acquire) {
            0 => None,
            c => Some(c),
        }
    }

    /// Whether the consumer reports its GPU hung.
    pub fn gpu_hung(&self) -> bool {
        self.0.gpu_hung().load(Ordering::Relaxed) != 0
    }

    /// Whether the consumer latched device-removed.
    pub fn gpu_removed(&self) -> bool {
        self.0.gpu_hung().load(Ordering::Relaxed) == GPU_REMOVED
    }

    /// [`Producer::read_wake`].
    pub fn read_wake(&self) -> bool {
        self.0.wake_flags().load(Ordering::Acquire) & wake_flags::READ != 0
    }
}

/// G21: the words a host-side waiter sleeps on and their sleeper counts ([`crate::waitword`]):
/// the executor's wait in the producer's process registers and sleeps through it, the consumer's
/// host (in-process or the GPU process) wakes through it.
pub struct WaitWords(Shared);

// SAFETY: only atomics of the header are reached through it, valid per `WaitWords::new`.
unsafe impl Send for WaitWords {}
// SAFETY: as above.
unsafe impl Sync for WaitWords {}

impl WaitWords {
    /// # Safety
    /// `base` is the 8-aligned base of a ring mapping of at least [`HEADER_SIZE`] bytes that
    /// stays valid while the result (or any use of it) lives.
    pub unsafe fn new(base: *mut u8) -> WaitWords {
        WaitWords(Shared { base, cap: 0 })
    }

    /// The consumer's read cursor.
    pub fn read(&self) -> &AtomicU64 {
        self.0.read()
    }

    /// Sleepers on [`Self::read`].
    pub fn read_waiters(&self) -> &AtomicU32 {
        self.0.read_waiters()
    }

    /// The completed-fence word.
    pub fn fence(&self) -> &AtomicU64 {
        self.0.fence()
    }

    /// Sleepers on [`Self::fence`].
    pub fn fence_waiters(&self) -> &AtomicU32 {
        self.0.fence_waiters()
    }

    /// The producer process's [`sleep_flags`].
    pub fn sleep_flags(&self) -> &AtomicU32 {
        self.0.sleep_flags()
    }

    /// Whether the consumer latched device-removed ([`GPU_REMOVED`]).
    pub fn gpu_removed(&self) -> bool {
        self.0.gpu_hung().load(Ordering::Acquire) == GPU_REMOVED
    }
}

/// The consumer's progress word, readable from another thread ([`Producer::progress_cell`]).
pub struct ProgressCell(*const AtomicU64);

// SAFETY: the pointer addresses an atomic in shared memory (valid per `progress_cell`'s
// contract); only atomic loads go through it.
unsafe impl Send for ProgressCell {}
// SAFETY: as above.
unsafe impl Sync for ProgressCell {}

impl ProgressCell {
    /// Bytes of records the consumer has taken so far (monotonic; 0 from consumers that
    /// predate the field). A value that moves means the consumer is working through the
    /// ring, however long its GPU work takes to complete.
    pub fn get(&self) -> u64 {
        // SAFETY: valid per the `progress_cell` contract.
        unsafe { &*self.0 }.load(Ordering::Relaxed)
    }

    /// Whether the consumer reports its GPU hung (a bounded wait timed out and nothing
    /// completed since; false from consumers that predate the field).
    pub fn gpu_hung(&self) -> bool {
        // SAFETY: the progress word lies at OFF_PROGRESS of a ring header (HEADER_SIZE bytes,
        // valid per the `progress_cell` contract); the hung word is HUNG_FROM_PROGRESS bytes
        // after it, 4-aligned, inside that header.
        let w = unsafe { &*((self.0 as *const u8).add(HUNG_FROM_PROGRESS) as *const AtomicU32) };
        w.load(Ordering::Relaxed) != 0
    }

    /// Whether the consumer latched device-removed ([`GPU_REMOVED`]).
    pub fn gpu_removed(&self) -> bool {
        // SAFETY: as in gpu_hung.
        let w = unsafe { &*((self.0 as *const u8).add(HUNG_FROM_PROGRESS) as *const AtomicU32) };
        w.load(Ordering::Relaxed) == GPU_REMOVED
    }
}

/// A heap-allocated ring for in-process use and tests (8-aligned).
pub struct OwnedRing {
    mem: Vec<u64>,
}

impl OwnedRing {
    /// A ring with `capacity` data bytes (power of two in range), initialized.
    pub fn new(capacity: usize) -> Result<OwnedRing, RingError> {
        check_size(ring_bytes(capacity))?;
        let mut r = OwnedRing {
            mem: alloc::vec![0u64; ring_bytes(capacity) / 8],
        };
        // SAFETY: freshly allocated, exclusively owned, `len()` bytes valid.
        unsafe { init(r.as_mut_ptr(), r.len())? };
        Ok(r)
    }
    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.mem.as_mut_ptr() as *mut u8
    }
    pub fn len(&self) -> usize {
        self.mem.len() * 8
    }
    pub fn is_empty(&self) -> bool {
        self.mem.is_empty()
    }
}
