// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-bstats/LICENSE)
//! Boundary counters (BC1, docs/designs/boundary-counters.md): how often a process
//! crosses vmmate's boundaries (unix calls, system calls, wineserver requests, x86 thunks, gpucmd
//! kicks, GPU->CPU readbacks and fence waits, copies, Metal object creations, presents), per
//! thread, behind `VMMATE_BOUNDARY_STATS=1`.
//!
//! One file per process, laid out like `VMMATE_NT_STATS` (crates/vmmate-nt/src/stats.rs): every
//! thread of every module that counts owns a row (claimed on first use from a bitmap, returned when
//! the thread exits) and bumps its own counters with a relaxed load and store, no read-modify-write
//! and no shared cache line (rows are 128-byte aligned, twelve lines each). Row 0 is the overflow
//! row, shared with atomic adds. A sampler thread (one per process, [`unix`]) sums the rows once a
//! second and writes one `boundary:` line of per-second deltas to stderr (engine.log).
//!
//! This crate is the layout and the row logic, no platform code beyond [`unix`] (mapping the file,
//! per-thread rows through a pthread key, the sampler). The Windows side (the Direct3D face, a PE
//! DLL) maps its own file of the same layout, `C:\\windows\\vmmate\\bstats\\w<pid>.bstats`, which
//! the sampler adds to its process's line.
//!
//! Layout (little endian, version 5; [`SIZE`] bytes):
//!
//! | offset | contents |
//! |---|---|
//! | 0 | magic `VMBSTAT1`, u32 version, u32 state (0 new, 1 initialising, 2 ready), u32 pid, u32 rows, u32 cols, u32 kind, u64 start (ns), u32 win_pid, u32 sampler, u32 info_off, u32 rows_off, u32 app pid (the GPU host's app process) |
//! | 64 | u64 x 16: bitmap of claimed rows |
//! | 512 | column names, NUL-separated, in column order |
//! | 4096 | u64 per row: owner thread id (low 56 bits) and module ([`module`], high 8 bits) |
//! | 12288 | [`SITES`] readback call sites of [`SITE_BYTES`] each ([`Table::site`]) |
//! | 16384 | rows x [`COLS`] u64 counters |
#![no_std]

#[cfg(unix)]
pub mod unix;

use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};

pub const MAGIC: &[u8; 8] = b"VMBSTAT1";
pub const VERSION: u32 = 5;
/// Rows per file: about four modules (ntdll, the x86 emulator, the display core, audio) times a
/// few hundred threads. A thread that finds none counts into the overflow row.
pub const ROWS: usize = 1024;
/// Counters per row (u64): twelve 128-byte cache lines (version 5; 128 before).
pub const COLS: usize = 192;
pub const ROW_BYTES: usize = COLS * 8;
pub const BITMAP_OFF: usize = 64;
pub const NAMES_OFF: usize = 512;
pub const INFO_OFF: usize = 4096;
/// Readback call sites (version 3): fixed slots between the row info and the rows.
pub const SITES_OFF: usize = 12288;
pub const SITES: usize = 32;
pub const SITE_BYTES: usize = 128;
/// A site's label: the bytes after its four u64 fields (NUL-padded, printable ASCII when shown).
pub const SITE_LABEL: usize = SITE_BYTES - 32;
pub const ROWS_OFF: usize = 16384;
pub const SIZE: usize = ROWS_OFF + ROWS * ROW_BYTES;

const H_VERSION: usize = 8;
const H_STATE: usize = 12;
const H_PID: usize = 16;
const H_ROWS: usize = 20;
const H_COLS: usize = 24;
const H_KIND: usize = 28;
const H_START: usize = 32;
const H_WIN_PID: usize = 40;
const H_SAMPLER: usize = 44;
const H_INFO_OFF: usize = 48;
const H_ROWS_OFF: usize = 52;
const H_APP: usize = 56;

const _: () = assert!(ROW_BYTES.is_multiple_of(128) && ROWS_OFF.is_multiple_of(128));
const _: () = assert!(BITMAP_OFF + ROWS / 8 <= NAMES_OFF && INFO_OFF + ROWS * 8 <= SITES_OFF);
const _: () = assert!(SITES_OFF + SITES * SITE_BYTES <= ROWS_OFF && SITE_BYTES.is_multiple_of(128));

/// File kinds (header `kind`).
pub const KIND_PROCESS: u32 = 0;
/// The Windows side's file (`w<pid>.bstats`): `pid` is the Windows pid.
pub const KIND_PE: u32 = 1;

/// Which module copy owns a row (row info, high 8 bits).
pub mod module {
    pub const NTDLL: u8 = 1;
    pub const XTAJIT: u8 = 2;
    pub const DISPLAY: u8 = 3;
    pub const AUDIO: u8 = 4;
    pub const D3D: u8 = 5;
    pub const PRESENT: u8 = 6;
    /// winevulkan.so's Vulkan recorder (crates/vmmate-vkrec, VMMATE_VK_BATCH).
    pub const VULKAN: u8 = 7;
    /// The input pump (vmmate-helper `input`, a Windows program: its own `w<pid>.bstats`).
    pub const HELPER: u8 = 8;

    /// A module's short name on the `boundary-top:` line (None: unknown, printed as a number).
    pub fn name(m: u8) -> Option<&'static str> {
        Some(match m {
            NTDLL => "nt",
            XTAJIT => "xt",
            DISPLAY => "disp",
            AUDIO => "audio",
            D3D => "d3d",
            PRESENT => "present",
            VULKAN => "vk",
            HELPER => "helper",
            _ => return None,
        })
    }
}

/// Counter columns. Times are nanoseconds and sizes bytes; the line prints µs and KiB.
pub mod col {
    /// Unix calls into our Rust unix entries: the executor bridge's `vmm_gpu_attach`, `_kick`,
    /// `_kick_async`, `_wait` (Wine's own dispatcher and other libraries: §6 of the design).
    pub const UNIX: usize = 0;
    /// NT system calls (with the dispatcher hook on: `VMMATE_NT_COUNT=1` or
    /// `VMMATE_BOUNDARY_SYS=1`).
    pub const SYS: usize = 1;
    /// Wineserver requests over the vmmate-server ring, answered within the spin, after a sleep,
    /// and the time waited.
    pub const SRV: usize = 2;
    pub const SRV_FAST: usize = 3;
    pub const SRV_SLOW: usize = 4;
    pub const SRV_NS: usize = 5;
    /// Requests on Wine's pipe transport (time: `SRV_PIPE_NS`): fed by the engine glue through
    /// vmmate-nt's `vmm_nt_srv_pipe_begin`/`_end` (docs/designs/stall-counters.md), 0 until that
    /// glue is in the engine (docs/designs/boundary-counters.md §6).
    pub const SRV_PIPE: usize = 6;
    /// x64 -> ARM64EC: inline `ec_call` entries into a thunk, and x64 code reaching native code
    /// through the dispatcher (calls and returns). ARM64EC -> x64: emulator entries (`xt_run`:
    /// callbacks and returns through the dispatcher; an inline call's return stays in the JIT).
    pub const X64EC: usize = 7;
    pub const EC64: usize = 8;
    /// i386 exits: system calls (BOP) and unix calls.
    pub const BOP: usize = 9;
    pub const I386_UNIX: usize = 10;
    /// Native-DLL calls: T1 (JIT call into Rust), T2 (run-loop exit).
    pub const T1: usize = 11;
    pub const T2: usize = 12;
    /// gpucmd kicks: asynchronous, synchronous (the caller waits for the drain).
    pub const KICK: usize = 13;
    pub const KICK_SYNC: usize = 14;
    /// Commands and bytes committed to the gpucmd ring.
    pub const CMDS: usize = 15;
    pub const RING_BYTES: usize = 16;
    /// Synchronous GPU->CPU readbacks by cause, and the time they waited.
    pub const RB_IND: usize = 17;
    pub const RB_MAP: usize = 18;
    pub const RB_BUF: usize = 19;
    pub const RB_D12: usize = 20;
    pub const RB_NS: usize = 21;
    /// App-thread fence waits: count, then time by cause.
    pub const FW: usize = 22;
    pub const FW_PRESENT_NS: usize = 23;
    pub const FW_MAPDYN_NS: usize = 24;
    pub const FW_HEAP_NS: usize = 25;
    pub const FW_RB_NS: usize = 26;
    pub const FW_OTHER_NS: usize = 27;
    /// Executor-side waits for the GPU (`waitUntilCompleted`).
    pub const FW_EXEC_NS: usize = 28;
    /// CPU bytes copied on boundaries (upload staging, anti double-fetch copies, renames).
    pub const COPY_BYTES: usize = 29;
    /// Metal object creations (buffers, textures).
    pub const IOKIT: usize = 30;
    pub const PRESENT: usize = 31;
    pub const PRESENT_BYTES: usize = 32;
    /// GPU-process control messages (`VMMATE_GPU_PROCESS=1`).
    pub const GPUPROC: usize = 33;
    /// The Vulkan recorder (crates/vmmate-vkrec, VMMATE_VK_BATCH=1|count): vkCmd* calls, recorded
    /// (count mode: recordable), fallen back, replay unix calls, record bytes, vkQueuePresentKHR calls.
    pub const VK_CMDS: usize = 34;
    pub const VK_REC: usize = 35;
    pub const VK_FALLBACK: usize = 36;
    pub const VK_REPLAYS: usize = 37;
    pub const VK_ARENA_BYTES: usize = 38;
    pub const VK_PRESENT: usize = 39;
    /// Present waits by cause (PC1 present-cap, vmmate-gpucmd `presentwait`): face and
    /// display pacing, the frame-latency and publication-backlog waits, the frame seqlock, the
    /// waitable object armed late, frame and layer feeds, the rest of the Present call; then
    /// sync-0 Presents and Presents dropped by `VMMATE_PRESENT_CAP=1`.
    pub const PW_PACE_NS: usize = 40;
    pub const PW_QUEUE_NS: usize = 41;
    pub const PW_SEQ_NS: usize = 42;
    pub const PW_WAITABLE_NS: usize = 43;
    pub const PW_FEED_NS: usize = 44;
    pub const PW_OTHER_NS: usize = 45;
    pub const PW_SYNC0: usize = 46;
    pub const PRESENT_DROP: usize = 47;
    /// App-thread fence waits for the D3D11 retire cap (`VMMATE_D3D11_RETIRE2=1`, time; counted
    /// in `FW`).
    pub const FW_RETIRE_NS: usize = 48;
    /// The frame copy queue (FQ1, `VMMATE_FRAME_COPY_QUEUE=1`, vmmate-gpu `FrameCopies`): gated
    /// copies run on the copy queue, snapshot writes that waited on the GPU for an earlier copy
    /// (render-queue waits, 0 while the Present throttle holds), Presents left on the old route
    /// without the bounded GPU wait, and staged ones.
    pub const FQ_COPIES: usize = 49;
    pub const FQ_RENDER_WAITS: usize = 50;
    pub const FQ_FB_NO_WAIT: usize = 51;
    pub const FQ_FB_STAGED: usize = 52;
    /// winemagic OpenGL presents that copied the image (blit, GPU copy or readback; 0 for a
    /// zero-blit present, `VMMATE_GL_ZEROBLIT=1`), and the time the app thread waited for a
    /// present surface (a copy still reading it, or the feed still drawing it).
    pub const GL_COPIES: usize = 53;
    pub const GL_WAIT_NS: usize = 54;
    /// In-process present (PR1, `VMMATE_PRESENT_INPROC=1`): presents into a layer the presenter
    /// hosts, and link transitions (offer, host, stale, refuse, withdraw, fail).
    pub const PRESENT_LAYER: usize = 55;
    pub const PRESENT_LINK: usize = 56;
    /// D3D12 parallel list replay (`VMMATE_D3D12_PARALLEL`, switch on only): lists replayed on
    /// workers and on the queue thread, chunk bytes spliced, the queue thread's waits for workers.
    pub const D12_PAR: usize = 57;
    pub const D12_SER: usize = 58;
    pub const D12_SPLICE_BYTES: usize = 59;
    pub const D12_SPWAIT_NS: usize = 60;
    /// D3D11 deferred contexts recorded in parallel (`VMMATE_D3D11_DEFERRED_PAR`, switch on only):
    /// command lists spliced from their chunks, lists replayed serially, chunk bytes spliced.
    pub const D11DL_PAR: usize = 61;
    pub const D11DL_SER: usize = 62;
    pub const D11DL_SPLICE_BYTES: usize = 63;
    /// Version 3 (SC1, docs/designs/stall-counters.md): the stall audit's counters
    /// (docs/designs/stall-audit.md §4).
    ///
    /// Executor whole-queue syncs (vmmate-gpu `Executor::sync`): count, time waited, and the
    /// time from the GPU's completion of the last command buffer (GPUEndTime) to the wake.
    pub const EXEC_SYNC: usize = 64;
    pub const EXEC_SYNC_NS: usize = 65;
    pub const EXEC_SYNC_LATE_NS: usize = 66;
    /// Syncs by cause: in a draw or dispatch (the CPU reads an index or short constant buffer
    /// the GPU wrote, audit E2), of which the writer was a buffer copy run as a blit because the
    /// GPU was busy; readbacks; stream output; texture readbacks; Present's CPU copy; descriptor
    /// heap budget; the rest (wait_idle, dumps).
    pub const EXEC_SYNC_DRAW: usize = 67;
    pub const EXEC_SYNC_DRAW_COPY: usize = 68;
    pub const EXEC_SYNC_RB: usize = 69;
    pub const EXEC_SYNC_SO: usize = 70;
    pub const EXEC_SYNC_TEX: usize = 71;
    pub const EXEC_SYNC_PRESENT: usize = 72;
    pub const EXEC_SYNC_HEAP: usize = 73;
    pub const EXEC_SYNC_OTHER: usize = 74;
    /// Buffer copies the executor ran as an ordered blit because the GPU was busy.
    pub const BLIT_BUSY_COPIES: usize = 75;
    /// Contended acquisitions of the device locks and the time waited: the D3D11/D3D12
    /// recorder mutex, the D3D12 replay lock, the D3D9 device mutex (an uncontended
    /// acquisition is a `try_lock` and counts nothing).
    pub const LOCK_WAITS_D11: usize = 76;
    pub const LOCK_WAIT_D11_NS: usize = 77;
    pub const LOCK_WAITS_D12: usize = 78;
    pub const LOCK_WAIT_D12_NS: usize = 79;
    pub const LOCK_WAITS_D9: usize = 80;
    pub const LOCK_WAIT_D9_NS: usize = 81;
    /// Recorder submissions (a command-buffer split for the executor) by cause: a readback or
    /// wait, a GetData poll, an app Flush, the upload heap full, a dynamic Map, Present, other.
    pub const SUBMIT_RB: usize = 82;
    pub const SUBMIT_GD: usize = 83;
    pub const SUBMIT_FLUSH: usize = 84;
    pub const SUBMIT_HEAP: usize = 85;
    pub const SUBMIT_DYN: usize = 86;
    pub const SUBMIT_PRESENT: usize = 87;
    pub const SUBMIT_OTHER: usize = 88;
    /// Render passes the recorder ended for a readback, wait or flush rather than for the app.
    pub const PASS_SPLIT: usize = 89;
    /// D3D11 GetData calls (both query paths, `VMMATE_D3D11_QUERIES` on or off), and those
    /// that submitted work (each also counts as a `SUBMIT_GD`, which D3D9's
    /// D3DGETDATA_FLUSH polls add to).
    pub const GD_POLLS: usize = 90;
    pub const GD_FLUSHES: usize = 91;
    /// Time of requests on Wine's pipe transport (count: `SRV_PIPE`), fed by the engine glue.
    pub const SRV_PIPE_NS: usize = 92;
    /// Version 4 (CEN1, the boundary census).
    ///
    /// Every acquisition of the D3D11/D3D12 recorder mutex (contended or not; the contended
    /// ones are also `LOCK_WAITS_D11`).
    pub const LOCK_TAKES_D11: usize = 93;
    /// Metal command buffers the executor committed (prologue buffers included) and encoders
    /// it opened.
    pub const CB: usize = 94;
    pub const ENC: usize = 95;
    /// Pipeline builds on the executor thread (a cache miss, or a wait for a prewarm job's
    /// build) and their time.
    pub const PSO_BUILD: usize = 96;
    pub const PSO_BUILD_NS: usize = 97;
    /// Shader translations run inline on the executor thread (pool off or full) and their time.
    pub const XLATE_INLINE: usize = 98;
    pub const XLATE_INLINE_NS: usize = 99;
    /// Executor-thread pickups of a kick, and the time from the oldest unserved kick to the
    /// pickup (a drain still in progress when the kick came is part of it).
    pub const WAKE: usize = 100;
    pub const WAKE_NS: usize = 101;
    /// Window placement lookups that left the cache (the Wine glue's server trips, or the GPU
    /// process's request) and their time.
    pub const PLACE_CALLS: usize = 102;
    pub const PLACE_NS: usize = 103;
    /// The presenter process: frame bytes it `pread`s from the shared frame files.
    pub const PRESENT_PREAD_BYTES: usize = 104;
    /// Input: events the presenter sent to the pump and the time from each NSEvent's timestamp
    /// to its record written; records the pump replayed and the time of their SendInput calls.
    pub const INPUT_EVENTS: usize = 105;
    pub const INPUT_LAT_NS: usize = 106;
    pub const INPUT_PUMPED: usize = 107;
    pub const INPUT_SEND_NS: usize = 108;
    /// x86 emulator: returns from generated code to the Rust dispatcher (the run loop).
    pub const XT_EXITS: usize = 109;
    /// K3 (vmmate-nt): waits served in process, the sleeps they made and the time slept.
    pub const K3_WAITS: usize = 110;
    pub const K3_SLEEPS: usize = 111;
    pub const K3_SLEEP_NS: usize = 112;
    /// Contended acquisitions and their wait: the emulator's `SharedJit` lock, K3's dispatcher
    /// lock.
    pub const JIT_LOCK_WAITS: usize = 113;
    pub const JIT_LOCK_WAIT_NS: usize = 114;
    pub const DISP_LOCK_WAITS: usize = 115;
    pub const DISP_LOCK_WAIT_NS: usize = 116;
    /// CNT1 (the stall audit's missing counters), appended in the
    /// free columns: the file layout and the version stay those of version 4, and a module
    /// built before CNT1 leaves these columns 0.
    ///
    /// A DISCARD map of a D3D11 dynamic buffer that had to wait for a region (every version in
    /// flight): the region's last use was not submitted yet, so the wait flushed mid-frame
    /// first (`DYN_WAIT_UNSUB`), or it was (`DYN_WAIT_SUB`). The time is in `FW_MAPDYN_NS`.
    /// A D3D9 dynamic buffer's Lock DISCARD with every region in flight counts here too, its
    /// time in `FW_D9LOCK_NS`.
    pub const DYN_WAIT_UNSUB: usize = 117;
    pub const DYN_WAIT_SUB: usize = 118;
    /// D3D9 fence waits of a Lock: `Buffer9::lock` of memory queued draws read and the
    /// dynamic buffer's DISCARD with every region in flight (a part of `fw_us`, no longer of
    /// `fw_other_ns`), and the D3D9 query's bounded spin wait (`Query9::get_data`).
    pub const FW_D9LOCK_NS: usize = 119;
    pub const Q9_WAIT_NS: usize = 120;
    /// The D3D12 replay's staging reads (`RB_D12`) by origin: ExecuteIndirect's count and
    /// arguments, a predicate the Execute did not write itself, a CopyTextureRegion into a
    /// readback footprint that cannot be read in place. `RB_D12` also counts a copy into a
    /// readback buffer that is not in place, which has no column of its own (the rest).
    pub const RB_D12_IND: usize = 121;
    pub const RB_D12_PRED: usize = 122;
    pub const RB_D12_TEX: usize = 123;
    /// D3D12 queue thread waits of the app's thread: a drain for every queued job (CPU access
    /// to a resource, ResizeBuffers, synchronous Presents) and the Present back-pressure
    /// while the queue thread holds the maximum of queued Presents (`present_room`).
    pub const QDRAIN_NS: usize = 124;
    pub const PW_D12Q_NS: usize = 125;
    /// BET-STALL (version 5, docs/designs/bet-stall.md): the stall rows that had no column.
    /// A gpucmd ring with no room for a command (`Tx::push` commits, kicks and yields until the
    /// executor frees some): how often and how long the producer waited.
    pub const RING_FULL: usize = 126;
    pub const RING_FULL_NS: usize = 127;
    /// D3D12 fence waits on the CPU that block the app's own thread inside our code
    /// (SetEventOnCompletion with a null event, stall audit S11). Not a part of `fw_us`: the app
    /// asked for the wait, as it does on Windows.
    pub const FW_D12EV_NS: usize = 128;
    /// D3D12 gates opened for work held behind a cross-queue Wait (`queue_settle`, S7: ResizeBuffers
    /// and synchronous Presents); the drain of the queue thread itself is `QDRAIN_NS`.
    pub const QSETTLE_NS: usize = 129;
    /// The rest of `RB_D12`: a CopyBufferRegion into a readback buffer that cannot be read in place
    /// (S3).
    pub const RB_D12_COPY: usize = 130;
    /// Long waits by class ([`long_class`]): the first column of class `k` is
    /// `LONG_BASE + 2 * k` and counts waits of at least [`crate::LONG_NS`] (12 ms), the second
    /// waits of at least [`crate::HITCH_NS`] (25 ms, the hitch threshold of
    /// docs/compat/games-list.md). The time stays in the wait's own column: these say whether
    /// that time came as a few frame-sized stalls (hitches, 1 % lows) or as many short ones.
    pub const LONG_BASE: usize = 131;
    /// Long-wait classes, in column order.
    pub const LONG_CLASSES: [&str; 13] = [
        "fw_present",
        "fw_rb",
        "fw_mem",
        "fw_other",
        "lock",
        "jit",
        "compile",
        "xsync",
        "pw",
        "pace",
        "d12q",
        "ring",
        "srv",
    ];
    /// The column after the long-wait classes.
    pub const LONG_END: usize = LONG_BASE + 2 * LONG_CLASSES.len();
    /// BET-PRESENT S1 (present feedback, `VMMATE_PRESENT_FEEDBACK`, appended in the free columns
    /// of version 5): what the display did with each image a layer feed presented. Drawables
    /// shown and never shown, the summed post-to-display time of those shown, display intervals
    /// longer than 1.5 refreshes plus one per generated image between (a refresh shown twice),
    /// and the summed animation error (the post-to-post delta against the display-to-display
    /// delta). Only layer feeds (winemac and PR1-hosted layers) report: the frame feed (Vulkan,
    /// D3D during frame generation) and D3D zero-copy presents do not, so disp_frames and
    /// disp_drop both 0 means no feedback, never nothing shown.
    pub const DISP_FRAMES: usize = LONG_END;
    pub const DISP_DROP: usize = LONG_END + 1;
    pub const P2D_NS: usize = LONG_END + 2;
    pub const DISP_LATE: usize = LONG_END + 3;
    pub const ANIM_ERR_NS: usize = LONG_END + 4;
    /// BET-PRESENT S1, gap 16: `COPY_BYTES` by cause (each also counts in `COPY_BYTES`). Buffers
    /// created with initial data; UpdateSubresource data (the recorder's ring copy and the
    /// executor's write); inline constant buffers; the untouched part of a renamed buffer; heap
    /// ranges copied out with zero-copy uploads off; frame bytes the presenter's staged copy
    /// writes.
    pub const COPY_INIT_BYTES: usize = LONG_END + 5;
    pub const COPY_UPDATE_BYTES: usize = LONG_END + 6;
    pub const COPY_CB_BYTES: usize = LONG_END + 7;
    pub const COPY_RENAME_BYTES: usize = LONG_END + 8;
    pub const COPY_RESOLVE_BYTES: usize = LONG_END + 9;
    pub const COPY_PRESENT_BYTES: usize = LONG_END + 10;
    /// D3D12 upload and readback buffers the executor reads in place, and those refused (their
    /// memory does not start on a 16 KiB page or its pages run past the heap: copied per use).
    pub const D12_INPLACE: usize = LONG_END + 11;
    pub const D12_INPLACE_REFUSED: usize = LONG_END + 12;
    /// Resources declared to render encoders with `useResources` (residency per encoder).
    pub const USE_RES_IDS: usize = LONG_END + 13;
    /// BET-SHADER C2 (vmmate-gpu air.rs): compute shaders built from AIR (vmmate-air, loaded
    /// with newLibraryWithData) instead of MSL, in columns 171-179 after BET-PRESENT S1's: a
    /// Windows side file of the same version has zeros here. `AIR_LIB_NS`: translation, library
    /// load and pipeline of those shaders; `AIR_SAVED_NS`: the estimated compile time they saved
    /// (the process's mean MSL compute build so far, less the AIR build; 0 until one MSL compute
    /// build has been timed). Fallbacks to MSL by reason: the translator does not emit the
    /// shader yet (or not a compute shader), refuses it, fails its own checks, its MSL differs
    /// from the executor's (the bindings would not match), or AIR is off for the process (the
    /// self-test failed, or an AIR build saw Metal's compiler service interrupted).
    /// `AIR_LOAD_FAIL`: Metal refused the library, the function or the pipeline (the shader then
    /// builds from MSL).
    pub const AIR_BASE: usize = USE_RES_IDS + 1;
    pub const AIR_LIBS: usize = AIR_BASE;
    pub const AIR_LIB_NS: usize = AIR_BASE + 1;
    pub const AIR_SAVED_NS: usize = AIR_BASE + 2;
    pub const AIR_FB_UNSUP: usize = AIR_BASE + 3;
    pub const AIR_FB_REFUSED: usize = AIR_BASE + 4;
    pub const AIR_FB_INTERNAL: usize = AIR_BASE + 5;
    pub const AIR_FB_BIND: usize = AIR_BASE + 6;
    pub const AIR_FB_SELFTEST: usize = AIR_BASE + 7;
    pub const AIR_LOAD_FAIL: usize = AIR_BASE + 8;
    /// vmmate-gpu `loophits`: compute threads whose loops the per-thread loop budget
    /// cut (`VMMATE_SHADER_LOOP_BUDGET`), counted when their command buffer completes. Each one
    /// ran short of what the app's shader asked for, so a non-zero value means a wrong result
    /// somewhere (engine.log names the shader).
    pub const LOOP_BUDGET_HITS: usize = AIR_BASE + 9;
    /// vmmate-gpu d12n: D3D12 native lists on Metal 4. MTL4 groups committed (one
    /// `commit:count:` and one event signal each) and the lists in them, Execute12 records
    /// coalesced into the group before them (one commit fewer each), and the groups' queue
    /// barriers (one per encoder open), encoder barriers and barriers elided (read-only
    /// transitions, or no work in their producer stages).
    pub const D12N_GROUPS: usize = AIR_BASE + 10;
    pub const D12N_LISTS: usize = AIR_BASE + 11;
    pub const D12N_COALESCED: usize = AIR_BASE + 12;
    pub const D12N_QBAR: usize = AIR_BASE + 13;
    pub const D12N_EBAR: usize = AIR_BASE + 14;
    pub const D12N_BAR_ELIDED: usize = AIR_BASE + 15;
    /// Columns in use.
    pub const N: usize = AIR_BASE + 16;

    /// The long-wait class of time column `c` (an index into [`LONG_CLASSES`]); None for a count,
    /// a size, or a time that is not a wait (sleeps the app asked for, encode and present times).
    pub const fn long_class(c: usize) -> Option<usize> {
        Some(match c {
            FW_PRESENT_NS => 0,
            FW_RB_NS => 1,
            FW_MAPDYN_NS | FW_HEAP_NS | FW_RETIRE_NS | FW_D9LOCK_NS => 2,
            FW_OTHER_NS | Q9_WAIT_NS | FW_D12EV_NS => 3,
            LOCK_WAIT_D11_NS | LOCK_WAIT_D12_NS | LOCK_WAIT_D9_NS | DISP_LOCK_WAIT_NS => 4,
            JIT_LOCK_WAIT_NS => 5,
            PSO_BUILD_NS | XLATE_INLINE_NS => 6,
            EXEC_SYNC_NS => 7,
            PW_QUEUE_NS | PW_SEQ_NS | PW_FEED_NS | PW_OTHER_NS | GL_WAIT_NS => 8,
            PW_PACE_NS | PW_WAITABLE_NS => 9,
            QDRAIN_NS | PW_D12Q_NS | QSETTLE_NS => 10,
            RING_FULL_NS => 11,
            SRV_NS | SRV_PIPE_NS => 12,
            _ => return None,
        })
    }

    pub const NAMES: [&str; N] = [
        "unix",
        "sys",
        "srv",
        "srv_fast",
        "srv_slow",
        "srv_ns",
        "srv_pipe",
        "x64ec",
        "ec64",
        "bop",
        "i386_unix",
        "t1",
        "t2",
        "kick",
        "kick_sync",
        "cmds",
        "ring_bytes",
        "rb_ind",
        "rb_map",
        "rb_buf",
        "rb_d12",
        "rb_ns",
        "fw",
        "fw_present_ns",
        "fw_mapdyn_ns",
        "fw_heap_ns",
        "fw_rb_ns",
        "fw_other_ns",
        "fw_exec_ns",
        "copy_bytes",
        "iokit",
        "present",
        "present_bytes",
        "gpuproc",
        "vk_cmds",
        "vk_rec",
        "vk_fallback",
        "vk_replays",
        "vk_arena_bytes",
        "vk_present",
        "pw_pace_ns",
        "pw_queue_ns",
        "pw_seq_ns",
        "pw_waitable_ns",
        "pw_feed_ns",
        "pw_other_ns",
        "pw_sync0",
        "present_drop",
        "fw_retire_ns",
        "fq_copies",
        "fq_render_waits",
        "fq_fb_no_wait",
        "fq_fb_staged",
        "gl_present_copies",
        "gl_present_wait_ns",
        "present_layer",
        "present_link",
        "d12_par",
        "d12_ser",
        "d12_splice_bytes",
        "d12_spwait_ns",
        "d11dl_par",
        "d11dl_ser",
        "d11dl_splice_bytes",
        "exec_sync",
        "exec_sync_ns",
        "exec_sync_late_ns",
        "exec_sync_draw",
        "exec_sync_draw_copy",
        "exec_sync_rb",
        "exec_sync_so",
        "exec_sync_tex",
        "exec_sync_present",
        "exec_sync_heap",
        "exec_sync_other",
        "blit_busy_copies",
        "lock_waits_d11",
        "lock_wait_d11_ns",
        "lock_waits_d12",
        "lock_wait_d12_ns",
        "lock_waits_d9",
        "lock_wait_d9_ns",
        "submit_rb",
        "submit_gd",
        "submit_flush",
        "submit_heap",
        "submit_dyn",
        "submit_present",
        "submit_other",
        "pass_split",
        "gd_polls",
        "gd_flushes",
        "srv_pipe_ns",
        "lock_takes_d11",
        "cb",
        "enc",
        "pso_build",
        "pso_build_ns",
        "xlate_inline",
        "xlate_inline_ns",
        "wake",
        "wake_ns",
        "place_calls",
        "place_ns",
        "present_pread_bytes",
        "input_events",
        "input_lat_ns",
        "input_pumped",
        "input_send_ns",
        "xt_exits",
        "k3_waits",
        "k3_sleeps",
        "k3_sleep_ns",
        "jit_lock_waits",
        "jit_lock_wait_ns",
        "disp_lock_waits",
        "disp_lock_wait_ns",
        "dyn_wait_unsub",
        "dyn_wait_sub",
        "fw_d9lock_ns",
        "q9_wait_ns",
        "rb_d12_ind",
        "rb_d12_pred",
        "rb_d12_tex",
        "qdrain_ns",
        "pw_d12q_ns",
        "ring_full",
        "ring_full_ns",
        "fw_d12ev_ns",
        "qsettle_ns",
        "rb_d12_copy",
        "wait12_fw_present",
        "wait25_fw_present",
        "wait12_fw_rb",
        "wait25_fw_rb",
        "wait12_fw_mem",
        "wait25_fw_mem",
        "wait12_fw_other",
        "wait25_fw_other",
        "wait12_lock",
        "wait25_lock",
        "wait12_jit",
        "wait25_jit",
        "wait12_compile",
        "wait25_compile",
        "wait12_xsync",
        "wait25_xsync",
        "wait12_pw",
        "wait25_pw",
        "wait12_pace",
        "wait25_pace",
        "wait12_d12q",
        "wait25_d12q",
        "wait12_ring",
        "wait25_ring",
        "wait12_srv",
        "wait25_srv",
        "disp_frames",
        "disp_drop",
        "p2d_ns",
        "disp_late",
        "anim_err_ns",
        "copy_init_bytes",
        "copy_update_bytes",
        "copy_cb_bytes",
        "copy_rename_bytes",
        "copy_resolve_bytes",
        "copy_present_bytes",
        "d12_inplace",
        "d12_inplace_refused",
        "use_res_ids",
        "air_libs",
        "air_lib_ns",
        "air_saved_ns",
        "air_fb_unsup",
        "air_fb_refused",
        "air_fb_internal",
        "air_fb_bind",
        "air_fb_selftest",
        "air_load_fail",
        "loop_budget_hits",
        "d12n_groups",
        "d12n_lists",
        "d12n_coalesced",
        "d12n_qbar",
        "d12n_ebar",
        "d12n_bar_elided",
    ];
}

/// A wait of at least this long (ns) counts in its class's first long-wait column
/// ([`col::LONG_BASE`]).
pub const LONG_NS: u64 = 12_000_000;
/// ... and from this long in the second: a frame over 25 ms is a hitch when it is also twice
/// the median (docs/compat/games-list.md).
pub const HITCH_NS: u64 = 25_000_000;

const _: () = assert!(col::N <= COLS);

/// One thread's row (or the overflow row), or none (counting off).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    p: *const AtomicU64,
    shared: bool,
}

// SAFETY: a row points into a process-lifetime mapping; the writer rules are per row (below).
unsafe impl Send for Row {}
// SAFETY: as above.
unsafe impl Sync for Row {}

impl Row {
    pub const NONE: Row = Row {
        p: core::ptr::null(),
        shared: false,
    };

    pub fn is_none(&self) -> bool {
        self.p.is_null()
    }

    /// Adds `n` to column `c`. An owned row is written only by its thread: a relaxed load and
    /// store (ldr/add/str), which a concurrent reader sees whole (single-copy atomic u64).
    #[inline(always)]
    pub fn add(self, c: usize, n: u64) {
        if self.p.is_null() || c >= COLS {
            return;
        }
        // SAFETY: `p` is a row of COLS counters inside a live mapping and `c < COLS`.
        let a = unsafe { &*self.p.add(c) };
        if self.shared {
            a.fetch_add(n, Ordering::Relaxed);
        } else {
            a.store(a.load(Ordering::Relaxed).wrapping_add(n), Ordering::Relaxed);
        }
        if n >= LONG_NS {
            self.long_wait(c, n);
        }
    }

    /// A time of `n` ns added to column `c`: if `c` is a wait, one more long wait of its class.
    #[cold]
    fn long_wait(self, c: usize, n: u64) {
        if let Some(k) = col::long_class(c) {
            let base = col::LONG_BASE + 2 * k;
            self.add(base, 1);
            if n >= HITCH_NS {
                self.add(base + 1, 1);
            }
        }
    }

    /// The address of column `c` (the x86 emulator's `ec_call` stub bumps it from generated
    /// code); None for no row or the shared row.
    pub fn cell(self, c: usize) -> Option<*const AtomicU64> {
        // SAFETY: as in `add`.
        (!self.p.is_null() && !self.shared && c < COLS).then(|| unsafe { self.p.add(c) })
    }
}

/// A mapped counters file of [`SIZE`] bytes.
#[derive(Clone, Copy, Debug)]
pub struct Table {
    base: *mut u8,
}

// SAFETY: the mapping lives for the process; every field has its own writer rule (module docs).
unsafe impl Send for Table {}
// SAFETY: as above.
unsafe impl Sync for Table {}

impl Table {
    /// # Safety
    /// `base` is a writable mapping of at least [`SIZE`] bytes, 8-aligned, that outlives every
    /// use of the table and its rows.
    pub unsafe fn from_raw(base: *mut u8) -> Table {
        Table { base }
    }

    pub fn base(&self) -> *mut u8 {
        self.base
    }

    fn a32(&self, off: usize) -> &AtomicU32 {
        // SAFETY: header offsets are inside the mapping and 4-aligned.
        unsafe { &*(self.base.add(off) as *const AtomicU32) }
    }

    fn a64(&self, off: usize) -> &AtomicU64 {
        // SAFETY: 8-aligned offsets inside the mapping.
        unsafe { &*(self.base.add(off) as *const AtomicU64) }
    }

    /// Initialises a fresh (zeroed) file once, whoever maps it first; others wait for it.
    /// Returns false if the file holds another layout, or the initialiser never finished.
    pub fn init(&self, kind: u32, pid: u32, start: u64) -> bool {
        let state = self.a32(H_STATE);
        if state
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Acquire)
            .is_ok()
        {
            // SAFETY: only this thread passed 0 -> 1; the header is ours to write.
            unsafe {
                core::ptr::copy_nonoverlapping(MAGIC.as_ptr(), self.base, 8);
                let mut at = NAMES_OFF;
                for n in col::NAMES {
                    core::ptr::copy_nonoverlapping(n.as_ptr(), self.base.add(at), n.len());
                    at += n.len() + 1;
                }
            }
            self.a32(H_VERSION).store(VERSION, Ordering::Relaxed);
            self.a32(H_PID).store(pid, Ordering::Relaxed);
            self.a32(H_ROWS).store(ROWS as u32, Ordering::Relaxed);
            self.a32(H_COLS).store(COLS as u32, Ordering::Relaxed);
            self.a32(H_KIND).store(kind, Ordering::Relaxed);
            self.a64(H_START).store(start, Ordering::Relaxed);
            self.a32(H_INFO_OFF)
                .store(INFO_OFF as u32, Ordering::Relaxed);
            self.a32(H_ROWS_OFF)
                .store(ROWS_OFF as u32, Ordering::Relaxed);
            // row 0: the overflow row, always claimed
            self.a64(BITMAP_OFF).fetch_or(1, Ordering::Relaxed);
            state.store(2, Ordering::Release);
            return true;
        }
        for _ in 0..1_000_000 {
            if state.load(Ordering::Acquire) == 2 {
                return self.valid();
            }
            core::hint::spin_loop();
        }
        false
    }

    /// The header says ready, this layout.
    pub fn valid(&self) -> bool {
        // SAFETY: 8 header bytes.
        let magic = unsafe { core::slice::from_raw_parts(self.base, 8) };
        self.a32(H_STATE).load(Ordering::Acquire) == 2
            && magic == MAGIC
            && self.a32(H_VERSION).load(Ordering::Relaxed) == VERSION
            && self.a32(H_ROWS).load(Ordering::Relaxed) == ROWS as u32
            && self.a32(H_COLS).load(Ordering::Relaxed) == COLS as u32
    }

    /// The file's layout version when it carries our magic and finished initialising, whatever
    /// the version (a mismatch with [`VERSION`] is a mixed deploy, reported by the callers).
    pub fn found_version(&self) -> Option<u32> {
        // SAFETY: 8 header bytes.
        let magic = unsafe { core::slice::from_raw_parts(self.base, 8) };
        (magic == MAGIC && self.a32(H_STATE).load(Ordering::Acquire) == 2)
            .then(|| self.a32(H_VERSION).load(Ordering::Relaxed))
    }

    pub fn pid(&self) -> u32 {
        self.a32(H_PID).load(Ordering::Relaxed)
    }

    pub fn kind(&self) -> u32 {
        self.a32(H_KIND).load(Ordering::Relaxed)
    }

    pub fn start(&self) -> u64 {
        self.a64(H_START).load(Ordering::Relaxed)
    }

    pub fn win_pid(&self) -> u32 {
        self.a32(H_WIN_PID).load(Ordering::Relaxed)
    }

    pub fn set_win_pid(&self, pid: u32) {
        self.a32(H_WIN_PID).store(pid, Ordering::Relaxed);
    }

    /// The app process this one serves (the GPU host's parent; 0: none).
    pub fn app_pid(&self) -> u32 {
        self.a32(H_APP).load(Ordering::Relaxed)
    }

    pub fn set_app_pid(&self, pid: u32) {
        self.a32(H_APP).store(pid, Ordering::Relaxed);
    }

    /// True for the one caller that becomes the file's sampler.
    pub fn claim_sampler(&self) -> bool {
        self.a32(H_SAMPLER)
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    }

    fn row_ptr(&self, r: usize) -> *const AtomicU64 {
        // SAFETY: r < ROWS: inside the rows area.
        unsafe { self.base.add(ROWS_OFF + r * ROW_BYTES) as *const AtomicU64 }
    }

    /// The shared overflow row.
    pub fn overflow(&self) -> Row {
        Row {
            p: self.row_ptr(0),
            shared: true,
        }
    }

    /// Claims a free row for the calling thread (`tid`, `module`); the overflow row when none
    /// is free. A claimed row keeps the counts of its earlier owners (the sampler sums deltas).
    pub fn claim(&self, tid: u64, module: u8) -> Row {
        for w in 0..ROWS / 64 {
            let word = self.a64(BITMAP_OFF + 8 * w);
            let mut cur = word.load(Ordering::Relaxed);
            while cur != u64::MAX {
                let bit = (!cur).trailing_zeros();
                match word.compare_exchange_weak(
                    cur,
                    cur | 1 << bit,
                    Ordering::Acquire,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        let r = w * 64 + bit as usize;
                        self.a64(INFO_OFF + 8 * r).store(
                            (tid & ((1 << 56) - 1)) | (module as u64) << 56,
                            Ordering::Relaxed,
                        );
                        return Row {
                            p: self.row_ptr(r),
                            shared: false,
                        };
                    }
                    Err(c) => cur = c,
                }
            }
        }
        self.overflow()
    }

    /// Returns a thread's row (its counts stay in it).
    pub fn release(&self, row: Row) {
        if row.p.is_null() || row.shared {
            return;
        }
        let r = (row.p as usize - self.row_ptr(0) as usize) / ROW_BYTES;
        if r == 0 || r >= ROWS {
            return;
        }
        self.a64(BITMAP_OFF + 8 * (r / 64))
            .fetch_and(!(1u64 << (r % 64)), Ordering::Release);
    }

    /// Adds every row's counters to `out` (relaxed reads: each counter is read whole, the set
    /// is not a snapshot, which per-second deltas do not need).
    pub fn sum_into(&self, out: &mut [u64; COLS]) {
        for r in 0..ROWS {
            let p = self.row_ptr(r);
            for (c, o) in out.iter_mut().enumerate() {
                // SAFETY: c < COLS within row r.
                *o = o.wrapping_add(unsafe { &*p.add(c) }.load(Ordering::Relaxed));
            }
        }
    }
}

/// One readback call site as [`Table::sites_top`] reads it.
#[derive(Clone, Copy)]
pub struct Site {
    pub count: u64,
    pub ns: u64,
    pub bytes: u64,
    pub label: [u8; SITE_LABEL],
}

impl Site {
    pub const EMPTY: Site = Site {
        count: 0,
        ns: 0,
        bytes: 0,
        label: [0; SITE_LABEL],
    };
}

/// The key of a call site: FNV-1a over `parts`, never 0 (a free slot) or `u64::MAX` (the
/// slot of the sites that found no free slot).
pub fn site_key(parts: &[&[u8]]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for p in parts {
        for &b in *p {
            h = (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3);
        }
        h = (h ^ 0xff).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h.clamp(1, u64::MAX - 1)
}

/// The key of the last slot, which takes every site that found no free slot.
const SITE_OTHER: u64 = u64::MAX;

impl Table {
    fn site_word(&self, slot: usize, w: usize) -> &AtomicU64 {
        self.a64(SITES_OFF + slot * SITE_BYTES + 8 * w)
    }

    /// Counts one synchronous readback of `bytes` that took `ns` at call site `key`
    /// ([`site_key`]), labelled `label` (what the call was and on which resource; the first
    /// caller's label stays). Slots are claimed first come; once all but the last are taken,
    /// new sites count into the last one, labelled `other`. Readbacks are rare and slow, so
    /// shared atomic adds are fine here.
    pub fn site(&self, key: u64, label: &[u8], bytes: u64, ns: u64) {
        let key = key.clamp(1, SITE_OTHER - 1);
        let slot = (0..SITES - 1)
            .find(|&i| self.claim_site(i, key, label))
            .unwrap_or_else(|| {
                self.claim_site(SITES - 1, SITE_OTHER, b"other");
                SITES - 1
            });
        self.site_word(slot, 1).fetch_add(1, Ordering::Relaxed);
        self.site_word(slot, 2).fetch_add(ns, Ordering::Relaxed);
        self.site_word(slot, 3).fetch_add(bytes, Ordering::Relaxed);
    }

    /// Whether slot `i` is (now) `key`'s: it held it, or was free and is claimed for it here.
    fn claim_site(&self, i: usize, key: u64, label: &[u8]) -> bool {
        let k = self.site_word(i, 0);
        match k.compare_exchange(0, key, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                let mut w = [0u8; SITE_LABEL];
                let n = label.len().min(SITE_LABEL - 1);
                w[..n].copy_from_slice(&label[..n]);
                for (j, c) in w.as_chunks::<8>().0.iter().enumerate() {
                    self.site_word(i, 4 + j)
                        .store(u64::from_le_bytes(*c), Ordering::Relaxed);
                }
                true
            }
            Err(cur) => cur == key,
        }
    }

    /// The used sites, most time first, into `out`; returns how many. Every field may come
    /// from a Windows program (the Windows side's file): the label is shown sanitised.
    pub fn sites_top(&self, out: &mut [Site]) -> usize {
        let mut all = [Site::EMPTY; SITES];
        let mut n = 0;
        for i in 0..SITES {
            if self.site_word(i, 0).load(Ordering::Acquire) == 0 {
                continue;
            }
            let s = &mut all[n];
            s.count = self.site_word(i, 1).load(Ordering::Relaxed);
            s.ns = self.site_word(i, 2).load(Ordering::Relaxed);
            s.bytes = self.site_word(i, 3).load(Ordering::Relaxed);
            for j in 0..SITE_LABEL / 8 {
                let v = self.site_word(i, 4 + j).load(Ordering::Relaxed);
                s.label[8 * j..8 * j + 8].copy_from_slice(&v.to_le_bytes());
            }
            if s.count != 0 {
                n += 1;
            }
        }
        all[..n].sort_unstable_by(|a, b| b.ns.cmp(&a.ns).then(b.count.cmp(&a.count)));
        let n = n.min(out.len());
        out[..n].copy_from_slice(&all[..n]);
        n
    }
}

/// Keys of the `boundary-top:` line: the threads with the most readback time, fence-wait time,
/// kicks and x64 -> ARM64EC transfers in a second (the critical thread, not only the process sum).
pub const TOP_KEYS: [&str; 4] = ["rb", "fw", "kick", "x64ec"];
/// Threads shown per key.
pub const TOP_N: usize = 3;
/// A row's values the top line ranks: rb count, rb ns, fw count, fw ns, kicks, x64ec.
pub const TOP_VALS: usize = 6;

/// One thread's deltas over a sample ([`Table::thread_top`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThreadRow {
    pub tid: u64,
    pub module: u8,
    /// [`TOP_VALS`] deltas: rb count, rb ns, fw count, fw ns, kicks, x64ec.
    pub v: [u64; TOP_VALS],
}

impl ThreadRow {
    /// The (rank, shown count, shown µs) of key `k` ([`TOP_KEYS`]); rb and fw rank by time.
    fn key(&self, k: usize) -> (u64, u64, Option<u64>) {
        let v = &self.v;
        match k {
            0 => (v[1], v[0], Some(v[1] / 1000)),
            1 => (v[3], v[2], Some(v[3] / 1000)),
            2 => (v[4], v[4], None),
            _ => (v[5], v[5], None),
        }
    }
}

/// The top [`TOP_N`] threads per key of one sample, gathered over one or more tables.
#[derive(Clone, Copy, Debug, Default)]
pub struct Top {
    pub rows: [[ThreadRow; TOP_N]; 4],
    pub n: [usize; 4],
}

impl Top {
    /// Offers one thread's deltas to every key's list (kept sorted, most first; a zero is not
    /// shown).
    pub fn offer(&mut self, r: ThreadRow) {
        for k in 0..TOP_KEYS.len() {
            let rank = r.key(k).0;
            if rank == 0 {
                continue;
            }
            let list = &mut self.rows[k];
            let n = self.n[k];
            let at = list[..n]
                .iter()
                .position(|x| x.key(k).0 < rank)
                .unwrap_or(n);
            if at >= TOP_N {
                continue;
            }
            let end = n.min(TOP_N - 1);
            list.copy_within(at..end, at + 1);
            list[at] = r;
            self.n[k] = (n + 1).min(TOP_N);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.n.iter().all(|&n| n == 0)
    }
}

/// A row's top values from its counters (saturating: the Windows side's rows are hostile).
fn top_vals(p: *const AtomicU64) -> [u64; TOP_VALS] {
    // SAFETY: p is a row of COLS counters inside the mapping; every index below is < COLS.
    let g = |c: usize| unsafe { &*p.add(c) }.load(Ordering::Relaxed);
    let sum = |cs: &[usize]| cs.iter().fold(0u64, |a, &c| a.saturating_add(g(c)));
    use col::*;
    [
        sum(&[RB_IND, RB_MAP, RB_BUF]),
        g(RB_NS),
        g(FW),
        sum(&[
            FW_PRESENT_NS,
            FW_MAPDYN_NS,
            FW_HEAP_NS,
            FW_RB_NS,
            FW_OTHER_NS,
            FW_RETIRE_NS,
        ]),
        sum(&[KICK, KICK_SYNC]),
        g(X64EC),
    ]
}

impl Table {
    /// Each row's top values since `prev` (then updated) offered to `top`, labelled with the
    /// row's current owner. A reused row keeps its earlier owners' counts, so its delta is the
    /// new owner's; the overflow row shows as thread 0.
    pub fn thread_top(&self, prev: &mut [[u64; TOP_VALS]; ROWS], top: &mut Top) {
        for (r, pv) in prev.iter_mut().enumerate() {
            let cur = top_vals(self.row_ptr(r));
            let mut d = [0u64; TOP_VALS];
            for i in 0..TOP_VALS {
                d[i] = cur[i].saturating_sub(pv[i]);
            }
            *pv = cur;
            if d.iter().all(|&x| x == 0) {
                continue;
            }
            let info = if r == 0 {
                0
            } else {
                self.a64(INFO_OFF + 8 * r).load(Ordering::Relaxed)
            };
            top.offer(ThreadRow {
                tid: info & ((1 << 56) - 1),
                module: (info >> 56) as u8,
                v: d,
            });
        }
    }
}

/// Formats `boundary-top: pid=.. wpid=.. s=.. rb=<tid>@<module>:<n>:<us>,.. fw=.. kick=<tid>@<module>:<n>,.. x64ec=..\n`:
/// up to [`TOP_N`] threads per key, most first, `-` for none (docs/designs/boundary-counters.md).
pub fn format_top(out: &mut LineBuf, pid: u32, wpid: u32, secs: u64, top: &Top) {
    out.len = 0;
    out.push(b"boundary-top: pid=");
    out.num(pid as u64);
    out.push(b" wpid=");
    out.num(wpid as u64);
    out.push(b" s=");
    out.num(secs);
    for (k, name) in TOP_KEYS.iter().enumerate() {
        out.push(b" ");
        out.push(name.as_bytes());
        out.push(b"=");
        if top.n[k] == 0 {
            out.push(b"-");
        }
        for (i, r) in top.rows[k][..top.n[k]].iter().enumerate() {
            if i > 0 {
                out.push(b",");
            }
            out.num(r.tid);
            out.push(b"@");
            match module::name(r.module) {
                Some(m) => out.push(m.as_bytes()),
                None => out.num(r.module as u64),
            }
            let (_, n, us) = r.key(k);
            out.push(b":");
            out.num(n);
            if let Some(us) = us {
                out.push(b":");
                out.num(us);
            }
        }
    }
    out.push(b"\n");
}

/// Formats `boundary-site: pid=.. wpid=.. rank=.. n=.. us=.. kb=.. site=<label>\n`: one call
/// site of the exit dump (docs/designs/stall-counters.md). The label ends the line; bytes
/// outside printable ASCII show as `?`.
pub fn format_site(out: &mut LineBuf, pid: u32, wpid: u32, rank: usize, s: &Site) {
    out.len = 0;
    out.push(b"boundary-site: pid=");
    out.num(pid as u64);
    out.push(b" wpid=");
    out.num(wpid as u64);
    out.push(b" rank=");
    out.num(rank as u64);
    out.push(b" n=");
    out.num(s.count);
    out.push(b" us=");
    out.num(s.ns / 1000);
    out.push(b" kb=");
    out.num(s.bytes / 1024);
    out.push(b" site=");
    for &c in s.label.iter().take_while(|&&c| c != 0) {
        out.push(&[if (0x20..0x7f).contains(&c) { c } else { b'?' }]);
    }
    out.push(b"\n");
}

/// The one line a module copy writes when the counters it meets have another layout (a v2 and a
/// v3 module in one process, or a face file of the other version): those counters are not
/// counted, so a run must not read their columns as zeros. `found`: the other layout's version
/// (None: unknown, e.g. a shared object sized by an older module).
pub fn format_mismatch(out: &mut LineBuf, what: &[u8], found: Option<u32>) {
    out.len = 0;
    out.push(b"vmmate-bstats: boundary counters off for ");
    out.push(what);
    out.push(b": layout version ");
    match found {
        Some(v) => out.num(v as u64),
        None => out.push(b"older"),
    }
    out.push(b" met, this module has ");
    out.num(VERSION as u64);
    out.push(
        b" (mixed builds: run the engine with the d3d DLL and display library of the same build)\n",
    );
}

/// Sites the exit dump prints per table.
pub const SITES_SHOWN: usize = 16;

/// Wineserver request codes the pipe census keeps apart (OPT-LAUNCH, `boundary-req:`); a higher
/// code counts in the last slot. Wine's protocol has about 330 with vmmate's own.
pub const REQ_CODES: usize = 1024;
/// Request codes one census dump prints, most time first.
pub const REQS_SHOWN: usize = 24;

/// One request code's pipe requests as the census reads them.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Req {
    pub code: u32,
    pub count: u64,
    pub ns: u64,
}

/// The codes with the most pipe time (then the most requests), most first, from `get(code)` =
/// (count, ns) over [`REQ_CODES`] codes, into `out`; returns how many. A selection into `out`,
/// no sort of every code: the sampler thread and the exit hook call it with a small stack.
pub fn reqs_top(get: impl Fn(usize) -> (u64, u64), out: &mut [Req]) -> usize {
    if out.is_empty() {
        return 0;
    }
    let mut n = 0;
    for code in 0..REQ_CODES {
        let (count, ns) = get(code);
        if count == 0 {
            continue;
        }
        let r = Req {
            code: code as u32,
            count,
            ns,
        };
        let Some(at) = (0..n.min(out.len()))
            .find(|&i| (r.ns, r.count) > (out[i].ns, out[i].count))
            .or((n < out.len()).then_some(n))
        else {
            continue;
        };
        let end = n.min(out.len() - 1);
        out.copy_within(at..end, at + 1);
        out[at] = r;
        n = (n + 1).min(out.len());
    }
    n
}

/// Formats `boundary-req: pid=.. wpid=.. at=<launch|exit> rank=.. req=<code> n=.. us=..\n`: one
/// request code of the pipe census (docs/designs/opt-launch-pipe-census.md). `req` is Wine's
/// request number of this engine's protocol; scripts/boundary-stats.py names it.
pub fn format_req(out: &mut LineBuf, pid: u32, wpid: u32, at: &[u8], rank: usize, r: &Req) {
    out.len = 0;
    out.push(b"boundary-req: pid=");
    out.num(pid as u64);
    out.push(b" wpid=");
    out.num(wpid as u64);
    out.push(b" at=");
    out.push(at);
    out.push(b" rank=");
    out.num(rank as u64);
    out.push(b" req=");
    out.num(r.code as u64);
    out.push(b" n=");
    out.num(r.count);
    out.push(b" us=");
    out.num(r.ns / 1000);
    out.push(b"\n");
}

/// This module copy's table (null: counting off).
static TABLE: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());

/// The table this module copy counts into, once [`set_table`] published one.
#[inline(always)]
pub fn table() -> Option<Table> {
    let p = TABLE.load(Ordering::Acquire);
    (!p.is_null()).then_some(Table { base: p })
}

/// The switch's environment variable name.
pub const SWITCH: &str = "VMMATE_BOUNDARY_STATS";
/// System calls counted as well (vmmate-nt).
pub const SWITCH_SYS: &str = "VMMATE_BOUNDARY_SYS";

/// Whether a switch is on (`1`, surrounding ASCII whitespace ignored) given a lookup. Every
/// reader of [`SWITCH`] and [`SWITCH_SYS`] goes through it (the unix side's getenv, vmmate-nt's
/// config, the Direct3D face's environment).
pub fn switch_on_in<V: AsRef<[u8]>>(name: &str, get: impl Fn(&str) -> Option<V>) -> bool {
    get(name).is_some_and(|v| v.as_ref().trim_ascii() == b"1")
}

/// Counting is on in this module copy.
#[inline(always)]
pub fn enabled() -> bool {
    !TABLE.load(Ordering::Relaxed).is_null()
}

/// Publishes the table this module copy counts into (a valid, ready table).
pub fn set_table(t: Table) {
    TABLE.store(t.base, Ordering::Release);
}

/// Stops this module copy counting (a forked child: the table is its parent's).
pub fn clear_table() {
    TABLE.store(core::ptr::null_mut(), Ordering::Release);
}

/// One line's values: per-second deltas of the summed counters, in line order (`(key, value)`).
/// Times print in µs, sizes in KiB; `rb` and `fw_us` are the sums of their causes (`rb_d12`, the
/// D3D12 replay's staging reads, is a part of `rb_buf`/`rb_map` and not added again; `lock_waits`,
/// `lock_wait_us` and `submit` sum their parts too). Every value may come from the Windows side's
/// file, which a Windows program can write: saturating sums only.
pub fn line_values(d: &[u64; COLS]) -> [(&'static str, u64); LINE_KEYS] {
    use col::*;
    let us = |c: usize| d[c] / 1000;
    let kb = |c: usize| d[c] / 1024;
    let sum = |cs: &[usize]| cs.iter().fold(0u64, |a, &c| a.saturating_add(d[c]));
    let rb = sum(&[RB_IND, RB_MAP, RB_BUF]);
    let lock_waits = sum(&[LOCK_WAITS_D11, LOCK_WAITS_D12, LOCK_WAITS_D9]);
    let lock_wait_ns = sum(&[LOCK_WAIT_D11_NS, LOCK_WAIT_D12_NS, LOCK_WAIT_D9_NS]);
    let submit = sum(&[
        SUBMIT_RB,
        SUBMIT_GD,
        SUBMIT_FLUSH,
        SUBMIT_HEAP,
        SUBMIT_DYN,
        SUBMIT_PRESENT,
        SUBMIT_OTHER,
    ]);
    let fw_ns = sum(&[
        FW_PRESENT_NS,
        FW_MAPDYN_NS,
        FW_HEAP_NS,
        FW_RB_NS,
        FW_OTHER_NS,
        FW_RETIRE_NS,
        FW_D9LOCK_NS,
    ]);
    [
        ("unix", d[UNIX]),
        ("sys", d[SYS]),
        ("srv", d[SRV]),
        ("srv_fast", d[SRV_FAST]),
        ("srv_slow", d[SRV_SLOW]),
        ("srv_us", us(SRV_NS)),
        ("srv_pipe", d[SRV_PIPE]),
        ("srv_pipe_us", us(SRV_PIPE_NS)),
        ("x64ec", d[X64EC]),
        ("ec64", d[EC64]),
        ("bop", d[BOP]),
        ("i386_unix", d[I386_UNIX]),
        ("t1", d[T1]),
        ("t2", d[T2]),
        ("kick", d[KICK]),
        ("kick_sync", d[KICK_SYNC]),
        ("cmds", d[CMDS]),
        ("ring_kb", kb(RING_BYTES)),
        ("rb", rb),
        ("rb_ind", d[RB_IND]),
        ("rb_map", d[RB_MAP]),
        ("rb_buf", d[RB_BUF]),
        ("rb_d12", d[RB_D12]),
        ("rb_us", us(RB_NS)),
        ("fw", d[FW]),
        ("fw_us", fw_ns / 1000),
        ("fw_present_us", us(FW_PRESENT_NS)),
        ("fw_mapdyn_us", us(FW_MAPDYN_NS)),
        ("fw_heap_us", us(FW_HEAP_NS)),
        ("fw_rb_us", us(FW_RB_NS)),
        ("fw_other_us", us(FW_OTHER_NS)),
        ("fw_retire_us", us(FW_RETIRE_NS)),
        ("fw_exec_us", us(FW_EXEC_NS)),
        ("copy_kb", kb(COPY_BYTES)),
        ("iokit", d[IOKIT]),
        ("present", d[PRESENT]),
        ("present_kb", kb(PRESENT_BYTES)),
        ("gpuproc", d[GPUPROC]),
        ("vk_cmds", d[VK_CMDS]),
        ("vk_rec", d[VK_REC]),
        ("vk_fallback", d[VK_FALLBACK]),
        ("vk_replays", d[VK_REPLAYS]),
        ("vk_arena_kb", kb(VK_ARENA_BYTES)),
        ("vk_present", d[VK_PRESENT]),
        ("pw_pace_us", us(PW_PACE_NS)),
        ("pw_queue_us", us(PW_QUEUE_NS)),
        ("pw_seq_us", us(PW_SEQ_NS)),
        ("pw_waitable_us", us(PW_WAITABLE_NS)),
        ("pw_feed_us", us(PW_FEED_NS)),
        ("pw_other_us", us(PW_OTHER_NS)),
        ("pw_sync0", d[PW_SYNC0]),
        ("present_drop", d[PRESENT_DROP]),
        ("fq_copies", d[FQ_COPIES]),
        ("fq_render_waits", d[FQ_RENDER_WAITS]),
        ("fq_fb_no_wait", d[FQ_FB_NO_WAIT]),
        ("fq_fb_staged", d[FQ_FB_STAGED]),
        ("gl_present_copies", d[GL_COPIES]),
        ("gl_present_wait_us", us(GL_WAIT_NS)),
        ("present_layer", d[PRESENT_LAYER]),
        ("present_link", d[PRESENT_LINK]),
        ("d12par", d[D12_PAR]),
        ("d12ser", d[D12_SER]),
        ("d12splice_kb", kb(D12_SPLICE_BYTES)),
        ("d12spwait_us", us(D12_SPWAIT_NS)),
        ("d11dl_par", d[D11DL_PAR]),
        ("d11dl_ser", d[D11DL_SER]),
        ("d11dl_kb", kb(D11DL_SPLICE_BYTES)),
        ("exec_sync", d[EXEC_SYNC]),
        ("exec_sync_us", us(EXEC_SYNC_NS)),
        ("exec_sync_late_us", us(EXEC_SYNC_LATE_NS)),
        ("exec_sync_draw", d[EXEC_SYNC_DRAW]),
        ("exec_sync_draw_copy", d[EXEC_SYNC_DRAW_COPY]),
        ("exec_sync_rb", d[EXEC_SYNC_RB]),
        ("exec_sync_so", d[EXEC_SYNC_SO]),
        ("exec_sync_tex", d[EXEC_SYNC_TEX]),
        ("exec_sync_present", d[EXEC_SYNC_PRESENT]),
        ("exec_sync_heap", d[EXEC_SYNC_HEAP]),
        ("exec_sync_other", d[EXEC_SYNC_OTHER]),
        ("blit_busy_copies", d[BLIT_BUSY_COPIES]),
        ("lock_waits", lock_waits),
        ("lock_wait_us", lock_wait_ns / 1000),
        ("lock_waits_d11", d[LOCK_WAITS_D11]),
        ("lock_wait_d11_us", us(LOCK_WAIT_D11_NS)),
        ("lock_waits_d12", d[LOCK_WAITS_D12]),
        ("lock_wait_d12_us", us(LOCK_WAIT_D12_NS)),
        ("lock_waits_d9", d[LOCK_WAITS_D9]),
        ("lock_wait_d9_us", us(LOCK_WAIT_D9_NS)),
        ("submit", submit),
        ("submit_rb", d[SUBMIT_RB]),
        ("submit_gd", d[SUBMIT_GD]),
        ("submit_flush", d[SUBMIT_FLUSH]),
        ("submit_heap", d[SUBMIT_HEAP]),
        ("submit_dyn", d[SUBMIT_DYN]),
        ("submit_present", d[SUBMIT_PRESENT]),
        ("submit_other", d[SUBMIT_OTHER]),
        ("pass_split", d[PASS_SPLIT]),
        ("gd_polls", d[GD_POLLS]),
        ("gd_flushes", d[GD_FLUSHES]),
        ("lock_takes_d11", d[LOCK_TAKES_D11]),
        ("cb", d[CB]),
        ("enc", d[ENC]),
        ("pso_build", d[PSO_BUILD]),
        ("pso_build_us", us(PSO_BUILD_NS)),
        ("xlate_inline", d[XLATE_INLINE]),
        ("xlate_inline_us", us(XLATE_INLINE_NS)),
        ("wake", d[WAKE]),
        ("wake_us", us(WAKE_NS)),
        ("place_calls", d[PLACE_CALLS]),
        ("place_us", us(PLACE_NS)),
        ("present_pread_kb", kb(PRESENT_PREAD_BYTES)),
        ("input_events", d[INPUT_EVENTS]),
        ("input_lat_us", us(INPUT_LAT_NS)),
        ("input_pumped", d[INPUT_PUMPED]),
        ("input_send_us", us(INPUT_SEND_NS)),
        ("xt_exits", d[XT_EXITS]),
        ("k3_waits", d[K3_WAITS]),
        ("k3_sleeps", d[K3_SLEEPS]),
        ("k3_sleep_us", us(K3_SLEEP_NS)),
        ("jit_lock_waits", d[JIT_LOCK_WAITS]),
        ("jit_lock_wait_us", us(JIT_LOCK_WAIT_NS)),
        ("disp_lock_waits", d[DISP_LOCK_WAITS]),
        ("disp_lock_wait_us", us(DISP_LOCK_WAIT_NS)),
        ("dyn_wait_unsub", d[DYN_WAIT_UNSUB]),
        ("dyn_wait_sub", d[DYN_WAIT_SUB]),
        ("fw_d9lock_us", us(FW_D9LOCK_NS)),
        ("q9_wait_us", us(Q9_WAIT_NS)),
        ("rb_d12_ind", d[RB_D12_IND]),
        ("rb_d12_pred", d[RB_D12_PRED]),
        ("rb_d12_tex", d[RB_D12_TEX]),
        ("qdrain_us", us(QDRAIN_NS)),
        ("pw_d12q_us", us(PW_D12Q_NS)),
        ("ring_full", d[RING_FULL]),
        ("ring_full_us", us(RING_FULL_NS)),
        ("fw_d12ev_us", us(FW_D12EV_NS)),
        ("qsettle_us", us(QSETTLE_NS)),
        ("rb_d12_copy", d[RB_D12_COPY]),
        ("wait12_fw_present", d[LONG_BASE]),
        ("wait25_fw_present", d[LONG_BASE + 1]),
        ("wait12_fw_rb", d[LONG_BASE + 2]),
        ("wait25_fw_rb", d[LONG_BASE + 3]),
        ("wait12_fw_mem", d[LONG_BASE + 4]),
        ("wait25_fw_mem", d[LONG_BASE + 5]),
        ("wait12_fw_other", d[LONG_BASE + 6]),
        ("wait25_fw_other", d[LONG_BASE + 7]),
        ("wait12_lock", d[LONG_BASE + 8]),
        ("wait25_lock", d[LONG_BASE + 9]),
        ("wait12_jit", d[LONG_BASE + 10]),
        ("wait25_jit", d[LONG_BASE + 11]),
        ("wait12_compile", d[LONG_BASE + 12]),
        ("wait25_compile", d[LONG_BASE + 13]),
        ("wait12_xsync", d[LONG_BASE + 14]),
        ("wait25_xsync", d[LONG_BASE + 15]),
        ("wait12_pw", d[LONG_BASE + 16]),
        ("wait25_pw", d[LONG_BASE + 17]),
        ("wait12_pace", d[LONG_BASE + 18]),
        ("wait25_pace", d[LONG_BASE + 19]),
        ("wait12_d12q", d[LONG_BASE + 20]),
        ("wait25_d12q", d[LONG_BASE + 21]),
        ("wait12_ring", d[LONG_BASE + 22]),
        ("wait25_ring", d[LONG_BASE + 23]),
        ("wait12_srv", d[LONG_BASE + 24]),
        ("wait25_srv", d[LONG_BASE + 25]),
        ("disp_frames", d[DISP_FRAMES]),
        ("disp_drop", d[DISP_DROP]),
        ("p2d_us", us(P2D_NS)),
        ("disp_late", d[DISP_LATE]),
        ("anim_err_us", us(ANIM_ERR_NS)),
        ("copy_init_kb", kb(COPY_INIT_BYTES)),
        ("copy_update_kb", kb(COPY_UPDATE_BYTES)),
        ("copy_cb_kb", kb(COPY_CB_BYTES)),
        ("copy_rename_kb", kb(COPY_RENAME_BYTES)),
        ("copy_resolve_kb", kb(COPY_RESOLVE_BYTES)),
        ("copy_present_kb", kb(COPY_PRESENT_BYTES)),
        ("d12_inplace", d[D12_INPLACE]),
        ("d12_inplace_refused", d[D12_INPLACE_REFUSED]),
        ("use_res_ids", d[USE_RES_IDS]),
        ("air_libs", d[AIR_LIBS]),
        ("air_lib_us", us(AIR_LIB_NS)),
        ("air_saved_us", us(AIR_SAVED_NS)),
        ("air_fb_unsup", d[AIR_FB_UNSUP]),
        ("air_fb_refused", d[AIR_FB_REFUSED]),
        ("air_fb_internal", d[AIR_FB_INTERNAL]),
        ("air_fb_bind", d[AIR_FB_BIND]),
        ("air_fb_selftest", d[AIR_FB_SELFTEST]),
        ("air_load_fail", d[AIR_LOAD_FAIL]),
        ("loop_budget_hits", d[LOOP_BUDGET_HITS]),
        ("d12n_groups", d[D12N_GROUPS]),
        ("d12n_lists", d[D12N_LISTS]),
        ("d12n_coalesced", d[D12N_COALESCED]),
        ("d12n_qbar", d[D12N_QBAR]),
        ("d12n_ebar", d[D12N_EBAR]),
        ("d12n_bar_elided", d[D12N_BAR_ELIDED]),
    ]
}

/// Keys on one line.
pub const LINE_KEYS: usize = 192;

/// A fixed buffer for one line (no allocation: the sampler may run in no_std code). Large enough
/// for a line of the largest values (about 6 KB since version 5), which a hostile Windows-side file can produce.
pub struct LineBuf {
    pub buf: [u8; 8192],
    pub len: usize,
}

impl Default for LineBuf {
    fn default() -> Self {
        LineBuf {
            buf: [0; 8192],
            len: 0,
        }
    }
}

impl LineBuf {
    pub fn push(&mut self, b: &[u8]) {
        let n = b.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&b[..n]);
        self.len += n;
    }

    pub fn num(&mut self, mut v: u64) {
        let mut tmp = [0u8; 20];
        let mut i = tmp.len();
        loop {
            i -= 1;
            tmp[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        self.push(&tmp[i..]);
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

/// Formats `boundary: pid=.. wpid=.. s=.. t=.. key=value ...\n` (docs/designs/boundary-counters.md):
/// `s` seconds since the sampler started, `t` the wall clock (Unix seconds).
/// `app`: the app process a GPU host serves (printed as `app=` only when not 0).
pub fn format_line(
    out: &mut LineBuf,
    pid: u32,
    wpid: u32,
    app: u32,
    secs: u64,
    epoch: u64,
    d: &[u64; COLS],
) {
    out.len = 0;
    out.push(b"boundary: pid=");
    out.num(pid as u64);
    out.push(b" wpid=");
    out.num(wpid as u64);
    if app != 0 {
        out.push(b" app=");
        out.num(app as u64);
    }
    out.push(b" s=");
    out.num(secs);
    out.push(b" t=");
    out.num(epoch);
    for (k, v) in line_values(d) {
        out.push(b" ");
        out.push(k.as_bytes());
        out.push(b"=");
        out.num(v);
    }
    out.push(b"\n");
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec;

    fn fresh() -> (std::vec::Vec<u64>, Table) {
        let mut mem = vec![0u64; SIZE / 8];
        // SAFETY: SIZE bytes, 8-aligned, outlive the table in each test.
        let t = unsafe { Table::from_raw(mem.as_mut_ptr().cast()) };
        assert!(t.init(KIND_PROCESS, 42, 7));
        (mem, t)
    }

    #[test]
    fn switch_turns_on_only_for_exact_one() {
        let on = |vars: &[(&str, &'static str)]| {
            switch_on_in(SWITCH, |n| {
                vars.iter()
                    .find(|(k, _)| *k == n)
                    .map(|(_, v)| v.as_bytes())
            })
        };
        assert!(!on(&[]));
        assert!(on(&[("VMMATE_BOUNDARY_STATS", "1")]));
        assert!(on(&[(
            "VMMATE_BOUNDARY_STATS",
            " 1
"
        )]));
        assert!(!on(&[("VMMATE_BOUNDARY_STATS", "0")]));
        assert!(!on(&[("VMMATE_BOUNDARY_STATS", "yes")]));
        assert!(!on(&[("VMMATE_BOUNDARY_SYS", "1")]));
        assert!(switch_on_in(SWITCH_SYS, |n| (n == "VMMATE_BOUNDARY_SYS")
            .then_some(&b"1"[..])));
    }

    #[test]
    fn layout() {
        assert_eq!(col::NAMES.len(), col::N);
        assert_eq!(ROW_BYTES % 128, 0);
        assert_eq!(SIZE, 16384 + 1024 * 1536);
        assert_eq!(VERSION, 5);
        assert_eq!(line_values(&[0; COLS]).len(), LINE_KEYS);
        let mut keys: std::vec::Vec<_> = line_values(&[0; COLS]).iter().map(|k| k.0).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), LINE_KEYS, "line keys are unique");
        // the version 2 columns keep their numbers (append only)
        assert_eq!((col::D11DL_SPLICE_BYTES, col::EXEC_SYNC), (63, 64));
        assert_eq!(col::NAMES[col::EXEC_SYNC], "exec_sync");
        assert_eq!(col::NAMES[col::SRV_PIPE_NS], "srv_pipe_ns");
        // the version 3 columns keep their numbers too
        assert_eq!((col::SRV_PIPE_NS, col::LOCK_TAKES_D11), (92, 93));
        assert_eq!(col::NAMES[col::DISP_LOCK_WAIT_NS], "disp_lock_wait_ns");
        // CNT1 appends in the free columns
        assert_eq!((col::DISP_LOCK_WAIT_NS, col::DYN_WAIT_UNSUB), (116, 117));
        assert_eq!(col::NAMES[col::DYN_WAIT_SUB], "dyn_wait_sub");
        assert_eq!(col::NAMES[col::Q9_WAIT_NS], "q9_wait_ns");
        assert_eq!(col::NAMES[col::RB_D12_TEX], "rb_d12_tex");
        assert_eq!(col::PW_D12Q_NS, 125);
        assert_eq!(col::NAMES[col::PW_D12Q_NS], "pw_d12q_ns");
        // version 5 (BET-STALL) appends after CNT1
        assert_eq!(
            (col::RING_FULL, col::RB_D12_COPY, col::LONG_BASE),
            (126, 130, 131)
        );
        assert_eq!(col::NAMES[col::RB_D12_COPY], "rb_d12_copy");
        assert_eq!(col::LONG_END, 157);
        // BET-PRESENT S1 appends after the long-wait classes
        assert_eq!((col::DISP_FRAMES, col::USE_RES_IDS), (157, 170));
        assert_eq!(col::NAMES[col::DISP_FRAMES], "disp_frames");
        assert_eq!(col::NAMES[col::USE_RES_IDS], "use_res_ids");
        // BET-SHADER C2 appends the AIR columns after BET-PRESENT S1's (same version)
        assert_eq!(col::AIR_BASE, col::USE_RES_IDS + 1);
        assert_eq!((col::AIR_LIBS, col::AIR_LOAD_FAIL), (171, 179));
        // the loop budget's column is appended after the AIR ones (same version)
        assert_eq!(col::LOOP_BUDGET_HITS, 180);
        // the D3D12-on-Metal-4 columns are appended (same version)
        assert_eq!(
            (col::D12N_GROUPS, col::D12N_BAR_ELIDED, col::N),
            (181, 186, 187)
        );
        // every appended column names its own slot: two constants on one column fail here
        let appended = [
            (col::DISP_FRAMES, "disp_frames"),
            (col::DISP_DROP, "disp_drop"),
            (col::P2D_NS, "p2d_ns"),
            (col::DISP_LATE, "disp_late"),
            (col::ANIM_ERR_NS, "anim_err_ns"),
            (col::COPY_INIT_BYTES, "copy_init_bytes"),
            (col::COPY_UPDATE_BYTES, "copy_update_bytes"),
            (col::COPY_CB_BYTES, "copy_cb_bytes"),
            (col::COPY_RENAME_BYTES, "copy_rename_bytes"),
            (col::COPY_RESOLVE_BYTES, "copy_resolve_bytes"),
            (col::COPY_PRESENT_BYTES, "copy_present_bytes"),
            (col::D12_INPLACE, "d12_inplace"),
            (col::D12_INPLACE_REFUSED, "d12_inplace_refused"),
            (col::USE_RES_IDS, "use_res_ids"),
            (col::AIR_LIBS, "air_libs"),
            (col::AIR_LIB_NS, "air_lib_ns"),
            (col::AIR_SAVED_NS, "air_saved_ns"),
            (col::AIR_FB_UNSUP, "air_fb_unsup"),
            (col::AIR_FB_REFUSED, "air_fb_refused"),
            (col::AIR_FB_INTERNAL, "air_fb_internal"),
            (col::AIR_FB_BIND, "air_fb_bind"),
            (col::AIR_FB_SELFTEST, "air_fb_selftest"),
            (col::AIR_LOAD_FAIL, "air_load_fail"),
            (col::LOOP_BUDGET_HITS, "loop_budget_hits"),
            (col::D12N_GROUPS, "d12n_groups"),
            (col::D12N_LISTS, "d12n_lists"),
            (col::D12N_COALESCED, "d12n_coalesced"),
            (col::D12N_QBAR, "d12n_qbar"),
            (col::D12N_EBAR, "d12n_ebar"),
            (col::D12N_BAR_ELIDED, "d12n_bar_elided"),
        ];
        let mut cols: std::vec::Vec<_> = appended.iter().map(|&(c, _)| c).collect();
        cols.sort_unstable();
        cols.dedup();
        assert_eq!(cols.len(), appended.len(), "two columns share an index");
        for (c, n) in appended {
            assert_eq!(col::NAMES[c], n, "column {c}");
        }
        let mut names: std::vec::Vec<_> = col::NAMES.to_vec();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), col::N, "column names are unique");
        for (k, cls) in col::LONG_CLASSES.iter().enumerate() {
            assert_eq!(
                col::NAMES[col::LONG_BASE + 2 * k],
                std::format!("wait12_{cls}")
            );
            assert_eq!(
                col::NAMES[col::LONG_BASE + 2 * k + 1],
                std::format!("wait25_{cls}")
            );
            let keys = line_values(&[0; COLS]);
            assert!(keys.iter().any(|&(n, _)| n == std::format!("wait12_{cls}")));
        }
        // every wait class has a column that feeds it, and no long-wait column feeds one
        for k in 0..col::LONG_CLASSES.len() {
            assert!(
                (0..col::N).any(|c| col::long_class(c) == Some(k)),
                "class {k}"
            );
        }
        for c in col::LONG_BASE..col::N {
            assert_eq!(col::long_class(c), None);
        }
        for (k, n) in col::NAMES[col::LONG_END..].iter().enumerate() {
            assert!(!n.starts_with("wait"), "column {}", col::LONG_END + k);
        }
        let mut names = 0;
        for n in col::NAMES {
            names += n.len() + 1;
        }
        assert!(NAMES_OFF + names <= INFO_OFF);
    }

    #[test]
    fn init_claim_count_sum_release() {
        let (_mem, t) = fresh();
        assert!(t.valid() && t.pid() == 42 && t.start() == 7);
        assert!(
            t.init(KIND_PROCESS, 1, 1),
            "a second init sees a ready table"
        );
        assert_eq!(t.pid(), 42);
        let a = t.claim(100, module::NTDLL);
        let b = t.claim(101, module::DISPLAY);
        assert_ne!(a, b);
        assert_ne!(a, t.overflow());
        a.add(col::SRV, 3);
        b.add(col::SRV, 4);
        t.overflow().add(col::SRV, 5);
        a.add(COLS, 1); // out of range: ignored
        Row::NONE.add(col::SRV, 1);
        let mut s = [0; COLS];
        t.sum_into(&mut s);
        assert_eq!(s[col::SRV], 12);
        t.release(a);
        let c = t.claim(102, module::XTAJIT);
        assert_eq!(c, a, "the lowest free row is reused");
        c.add(col::SRV, 1);
        let mut s = [0; COLS];
        t.sum_into(&mut s);
        assert_eq!(s[col::SRV], 13, "a reused row keeps its counts");
        assert!(t.claim_sampler() && !t.claim_sampler());
    }

    #[test]
    fn long_waits_count_by_class_and_threshold() {
        let (_mem, t) = fresh();
        let a = t.claim(100, module::D3D);
        let ms = 1_000_000;
        a.add(col::FW_PRESENT_NS, 5 * ms);
        a.add(col::FW_PRESENT_NS, 12 * ms);
        a.add(col::FW_PRESENT_NS, 40 * ms);
        a.add(col::PSO_BUILD_NS, 30 * ms);
        a.add(col::RING_FULL_NS, 13 * ms);
        // a size or a count over the threshold is not a wait
        a.add(col::PRESENT_BYTES, 40 * ms);
        a.add(col::K3_SLEEP_NS, 40 * ms);
        t.overflow().add(col::LOCK_WAIT_D12_NS, 26 * ms);
        let mut s = [0; COLS];
        t.sum_into(&mut s);
        let at = |cls: &str| {
            let k = col::LONG_CLASSES.iter().position(|&c| c == cls).unwrap();
            (s[col::LONG_BASE + 2 * k], s[col::LONG_BASE + 2 * k + 1])
        };
        assert_eq!(at("fw_present"), (2, 1));
        assert_eq!(at("compile"), (1, 1));
        assert_eq!(at("ring"), (1, 0));
        assert_eq!(at("lock"), (1, 1), "the shared row counts too");
        assert_eq!(
            s[col::FW_PRESENT_NS],
            57 * ms,
            "the time stays in its own column"
        );
        let long: u64 = s[col::LONG_BASE..col::LONG_END].iter().sum();
        assert_eq!(long, 2 + 1 + 1 + 1 + 1 + 1 + 1, "nothing else counted");
    }

    #[test]
    fn full_table_overflows() {
        let (_mem, t) = fresh();
        for i in 1..ROWS {
            assert!(!t.claim(i as u64, 1).shared);
        }
        let o = t.claim(9999, 1);
        assert_eq!(o, t.overflow());
        o.add(col::SYS, 2);
        t.release(o); // never frees row 0
        assert!(t.claim(1, 1).shared);
    }

    #[test]
    fn reqs_top_most_time_first_and_bounded() {
        let get = |c: usize| match c {
            3 => (10, 5_000),
            7 => (2, 90_000),
            9 => (40, 5_000),
            REQ_CODES_LAST => (1, 1_000),
            _ => (0, 0),
        };
        const REQ_CODES_LAST: usize = REQ_CODES - 1;
        let mut out = [Req::default(); 3];
        assert_eq!(reqs_top(get, &mut out), 3);
        let codes: [u32; 3] = core::array::from_fn(|i| out[i].code);
        assert_eq!(codes, [7, 9, 3], "time first, then count");
        let mut two = [Req::default(); 2];
        assert_eq!(reqs_top(get, &mut two), 2);
        assert_eq!((two[0].code, two[1].code), (7, 9));
        let mut all = [Req::default(); REQS_SHOWN];
        assert_eq!(reqs_top(get, &mut all), 4);
        assert_eq!(
            all[3],
            Req {
                code: REQ_CODES_LAST as u32,
                count: 1,
                ns: 1_000
            }
        );
        assert_eq!(reqs_top(get, &mut []), 0);
        assert_eq!(reqs_top(|_| (0, 0), &mut all), 0);
    }

    #[test]
    fn req_format() {
        let mut out = LineBuf::default();
        let r = Req {
            code: 41,
            count: 812,
            ns: 66_700_000,
        };
        format_req(&mut out, 4, 9, b"launch", 1, &r);
        assert_eq!(
            out.as_bytes(),
            b"boundary-req: pid=4 wpid=9 at=launch rank=1 req=41 n=812 us=66700\n"
        );
    }

    #[test]
    fn line_format() {
        let mut d = [0u64; COLS];
        d[col::SRV_NS] = 12_345_678;
        d[col::RING_BYTES] = 4096;
        d[col::RB_IND] = 2;
        d[col::RB_MAP] = 1;
        d[col::FW_PRESENT_NS] = 1_000_000;
        d[col::FW_MAPDYN_NS] = 500_000;
        d[col::FW_EXEC_NS] = 7_000;
        d[col::FW_RETIRE_NS] = 2_000_000;
        d[col::PRESENT] = 60;
        let mut l = LineBuf::default();
        let mut h = LineBuf::default();
        format_line(
            &mut h,
            u32::MAX,
            u32::MAX,
            u32::MAX,
            u64::MAX,
            u64::MAX,
            &[u64::MAX; COLS],
        );
        assert!(
            h.len < h.buf.len() && h.as_bytes().ends_with(b"\n"),
            "the largest line fits whole"
        );
        let mut h = LineBuf::default();
        format_line(&mut h, 8, 0, 7, 3, 1_700_000_000, &d);
        assert!(
            h.as_bytes()
                .starts_with(b"boundary: pid=8 wpid=0 app=7 s=3 t=")
        );
        format_line(&mut l, 7, 9, 0, 3, 1_700_000_000, &d);
        let s = core::str::from_utf8(l.as_bytes()).unwrap();
        assert!(
            s.starts_with("boundary: pid=7 wpid=9 s=3 t=1700000000 unix=0 sys=0 srv=0 "),
            "{s}"
        );
        for kv in [
            " srv_us=12345 ",
            " ring_kb=4 ",
            " rb=3 rb_ind=2 rb_map=1 ",
            " fw_us=3500 fw_present_us=1000 fw_mapdyn_us=500 ",
            " fw_other_us=0 fw_retire_us=2000 fw_exec_us=7 ",
            " present=60 ",
        ] {
            assert!(s.contains(kv), "{kv} in {s}");
        }
        assert!(s.contains(" gpuproc=0 vk_cmds=0 "));
        assert!(s.contains(" vk_arena_kb=0 vk_present=0 pw_pace_us=0 "));
        assert!(s.contains(" pw_sync0=0 present_drop=0 fq_copies=0 fq_render_waits=0 fq_fb_no_wait=0 fq_fb_staged=0 gl_present_copies=0 gl_present_wait_us=0 present_layer=0 present_link=0 d12par=0 d12ser=0 d12splice_kb=0 d12spwait_us=0 d11dl_par=0 d11dl_ser=0 d11dl_kb=0 exec_sync=0 "));
        assert!(s.contains(" srv_pipe=0 srv_pipe_us=0 x64ec=0 "));
        assert!(s.contains(" jit_lock_wait_us=0 disp_lock_waits=0 disp_lock_wait_us=0 "));
        assert!(s.contains(" dyn_wait_unsub=0 dyn_wait_sub=0 fw_d9lock_us=0 q9_wait_us=0 "));
        assert!(s.contains(" rb_d12_pred=0 rb_d12_tex=0 qdrain_us=0 pw_d12q_us=0 ring_full=0 "));
        assert!(s.contains(" qsettle_us=0 rb_d12_copy=0 wait12_fw_present=0 wait25_fw_present=0 "));
        assert!(s.contains(" wait12_srv=0 wait25_srv=0 disp_frames=0 disp_drop=0 p2d_us=0 "));
        assert!(s.contains(" copy_init_kb=0 copy_update_kb=0 copy_cb_kb=0 copy_rename_kb=0 "));
        assert!(
            s.contains(" d12_inplace=0 d12_inplace_refused=0 use_res_ids=0 air_libs=0 "),
            "{s}"
        );
        assert!(
            s.ends_with(
                " loop_budget_hits=0 d12n_groups=0 d12n_lists=0 d12n_coalesced=0 d12n_qbar=0 d12n_ebar=0 d12n_bar_elided=0\n"
            ),
            "{s}"
        );
        assert!(s.contains(" gd_polls=0 gd_flushes=0 lock_takes_d11=0 cb=0 enc=0 "));
        assert!(s.len() < 4096);
    }

    /// CNT1: D3D9 Lock waits are a part of `fw_us` (moved out of `fw_other_us`); the query
    /// wait is not a fence wait of the recorder and stays out of it.
    #[test]
    fn d9_lock_and_query_waits_on_the_line() {
        let mut d = [0u64; COLS];
        d[col::FW_OTHER_NS] = 1_000_000;
        d[col::FW_D9LOCK_NS] = 4_000_000;
        d[col::Q9_WAIT_NS] = 2_000_000;
        let v = line_values(&d);
        let get = |k: &str| v.iter().find(|e| e.0 == k).map(|e| e.1);
        assert_eq!(get("fw_us"), Some(5_000));
        assert_eq!(get("fw_other_us"), Some(1_000));
        assert_eq!(get("fw_d9lock_us"), Some(4_000));
        assert_eq!(get("q9_wait_us"), Some(2_000));
    }

    #[test]
    fn a_layout_mismatch_is_named() {
        let (mem, t) = fresh();
        assert_eq!(t.found_version(), Some(VERSION));
        let mut l = LineBuf::default();
        format_mismatch(&mut l, b"the process's counters", Some(2));
        let s = core::str::from_utf8(l.as_bytes()).unwrap();
        assert!(s.starts_with("vmmate-bstats: boundary counters off for the process's counters: layout version 2 met, this module has 5 ("), "{s}");
        assert!(s.ends_with(")\n"));
        format_mismatch(&mut l, b"x", None);
        assert!(
            core::str::from_utf8(l.as_bytes())
                .unwrap()
                .contains("version older met")
        );
        let mut other = mem.clone();
        other[1] = (other[1] & !0xffff_ffff) | 2; // version 2 in the header
        // SAFETY: SIZE bytes, 8-aligned, outlive the table.
        let o = unsafe { Table::from_raw(other.as_mut_ptr().cast()) };
        assert!(!o.valid());
        assert_eq!(o.found_version(), Some(2));
        let mut junk = std::vec![0u64; 16];
        // SAFETY: only the 64 header bytes are read.
        let j = unsafe { Table::from_raw(junk.as_mut_ptr().cast()) };
        assert_eq!(j.found_version(), None);
    }

    #[test]
    fn stall_counters_sum_their_parts() {
        let mut d = [0u64; COLS];
        d[col::EXEC_SYNC] = 14;
        d[col::EXEC_SYNC_NS] = 7_000_000;
        d[col::EXEC_SYNC_LATE_NS] = 700_000;
        d[col::LOCK_WAITS_D11] = 2;
        d[col::LOCK_WAITS_D9] = 1;
        d[col::LOCK_WAIT_D11_NS] = 3_000;
        d[col::LOCK_WAIT_D12_NS] = 4_000;
        d[col::SUBMIT_RB] = 14;
        d[col::SUBMIT_PRESENT] = 1;
        d[col::GD_POLLS] = 40;
        d[col::SRV_PIPE] = 3;
        d[col::SRV_PIPE_NS] = 30_000;
        let mut l = LineBuf::default();
        format_line(&mut l, 1, 2, 0, 3, 4, &d);
        let s = core::str::from_utf8(l.as_bytes()).unwrap();
        for kv in [
            " exec_sync=14 exec_sync_us=7000 exec_sync_late_us=700 ",
            " lock_waits=3 lock_wait_us=7 lock_waits_d11=2 lock_wait_d11_us=3 ",
            " submit=15 submit_rb=14 ",
            " gd_polls=40 ",
            " srv_pipe=3 srv_pipe_us=30 ",
        ] {
            assert!(s.contains(kv), "{kv} in {s}");
        }
        let mut sat = [u64::MAX; COLS];
        sat[col::PRESENT] = 1;
        let v = line_values(&sat);
        assert!(
            v.iter().any(|&(k, x)| k == "submit" && x == u64::MAX),
            "saturating"
        );
    }

    #[test]
    fn sites_claim_count_rank_and_overflow() {
        let (_mem, t) = fresh();
        let mut out = [Site::EMPTY; SITES_SHOWN];
        assert_eq!(t.sites_top(&mut out), 0);
        let a = site_key(&[b"Map(READ) tex", b"res 7"]);
        let b = site_key(&[b"indirect args", b"res 9"]);
        assert_ne!(a, b);
        assert_ne!(site_key(&[b"ab", b"c"]), site_key(&[b"a", b"bc"]));
        t.site(a, b"Map(READ) tex res 7 1920x1080x1", 8 << 20, 2_000_000);
        t.site(b, b"indirect args res 9", 20, 500_000);
        t.site(b, b"ignored: the first label stays", 20, 600_000);
        t.site(b, b"", 20, 600_000);
        assert_eq!(t.sites_top(&mut out), 2);
        assert_eq!(
            (out[0].count, out[0].ns, out[0].bytes),
            (1, 2_000_000, 8 << 20)
        );
        assert_eq!((out[1].count, out[1].ns, out[1].bytes), (3, 1_700_000, 60));
        assert!(out[1].label.starts_with(b"indirect args res 9\0"));
        let mut l = LineBuf::default();
        format_site(&mut l, 5, 6, 1, &out[0]);
        assert_eq!(
            l.as_bytes(),
            b"boundary-site: pid=5 wpid=6 rank=1 n=1 us=2000 kb=8192 site=Map(READ) tex res 7 1920x1080x1\n"
        );
        // fill every slot: the rest go to the last slot, labelled other
        for i in 0..100u64 {
            t.site(site_key(&[&i.to_le_bytes()[..]]), b"x\x01\xff", 1, 1);
        }
        let mut all = [Site::EMPTY; SITES];
        assert_eq!(t.sites_top(&mut all), SITES);
        let other = all
            .iter()
            .find(|s| s.label.starts_with(b"other\0"))
            .unwrap();
        assert_eq!(other.count, 100 - (SITES as u64 - 3));
        let x = all.iter().find(|s| s.label.starts_with(b"x")).unwrap();
        format_site(&mut l, 1, 0, 2, x);
        assert!(l.as_bytes().ends_with(b" site=x??\n"), "sanitised");
        // a label longer than the slot is cut, NUL-terminated
        let (_mem2, t2) = fresh();
        t2.site(1, &[b'a'; 300], 0, 0);
        t2.sites_top(&mut out);
        assert_eq!(out[0].label[SITE_LABEL - 1], 0);
    }

    #[test]
    fn thread_top_ranks_per_key() {
        let (_mem, t) = fresh();
        let a = t.claim(100, module::D3D);
        let b = t.claim(200, module::DISPLAY);
        let c = t.claim(300, module::XTAJIT);
        let mut prev = std::boxed::Box::new([[0u64; TOP_VALS]; ROWS]);
        a.add(col::RB_BUF, 2);
        a.add(col::RB_NS, 5_000_000);
        b.add(col::RB_MAP, 9);
        b.add(col::RB_NS, 1_000_000);
        b.add(col::KICK, 16);
        c.add(col::X64EC, 50);
        a.add(col::FW, 1);
        a.add(col::FW_PRESENT_NS, 2_000);
        t.overflow().add(col::KICK_SYNC, 1);
        let mut top = Top::default();
        t.thread_top(&mut prev, &mut top);
        let mut l = LineBuf::default();
        format_top(&mut l, 7, 9, 3, &top);
        assert_eq!(
            core::str::from_utf8(l.as_bytes()).unwrap(),
            "boundary-top: pid=7 wpid=9 s=3 rb=100@d3d:2:5000,200@disp:9:1000 fw=100@d3d:1:2 kick=200@disp:16,0@0:1 x64ec=300@xt:50\n"
        );
        // the next sample shows deltas only: nothing changed, nothing shown
        let mut top = Top::default();
        t.thread_top(&mut prev, &mut top);
        assert!(top.is_empty());
        format_top(&mut l, 7, 9, 4, &top);
        assert!(l.as_bytes().ends_with(b" rb=- fw=- kick=- x64ec=-\n"));
        // more than TOP_N threads: the largest stay, in order
        let mut top = Top::default();
        for (i, k) in [5u64, 1, 9, 7, 3].iter().enumerate() {
            let mut v = [0u64; TOP_VALS];
            v[4] = *k;
            top.offer(ThreadRow {
                tid: i as u64,
                module: 250,
                v,
            });
        }
        assert_eq!(top.n[2], TOP_N);
        let ks: std::vec::Vec<u64> = top.rows[2].iter().map(|r| r.v[4]).collect();
        assert_eq!(ks, [9, 7, 5]);
        format_top(&mut l, 1, 0, 1, &top);
        assert!(
            core::str::from_utf8(l.as_bytes())
                .unwrap()
                .contains(" kick=2@250:9,3@250:7,0@250:5 ")
        );
        // a hostile row (counts below the last sample's) shows nothing, never wraps
        let mut prev = std::boxed::Box::new([[u64::MAX; TOP_VALS]; ROWS]);
        let mut top = Top::default();
        t.thread_top(&mut prev, &mut top);
        assert!(top.is_empty());
        let mut big = Top::default();
        for k in 0..4 {
            big.n[k] = TOP_N;
            big.rows[k] = [ThreadRow {
                tid: u64::MAX >> 8,
                module: 255,
                v: [u64::MAX; TOP_VALS],
            }; TOP_N];
        }
        format_top(&mut l, u32::MAX, u32::MAX, u64::MAX, &big);
        assert!(l.as_bytes().ends_with(b"\n") && l.len < 1024);
    }
}
