//! The persistent translated-code cache (x86-emulator.md 10.10, increment 2): blocks translated
//! from PE images are saved at process exit, one file per (image, load base) under a directory
//! per codegen key ([`super::tcfile`]), and loaded by later processes instead of translated.
//!
//! Files are authenticated (x86-emulator.md 10.16) under the environment's secret
//! (`VMMATE_X86_TC_KEY`, from the controller); without a secret the cache is off. Format 7 (the
//! default, 10.32) maps each file read-only and shared, so the processes of an environment share
//! one copy in the page cache, and verifies each record's tag on its private copy when it is
//! loaded; a header whose tag does not verify makes the file missing, a record whose tag does not
//! makes that block a miss (recorded again, replacing it at the next write).
//! `VMMATE_X86_TC_FORMAT=6` keeps format 6: whole files read into memory, one MAC over each.
//!
//! `VMMATE_X86_TC` (x86-emulator.md 10.14):
//! - unset: on (`load`) for x64 guests in an environment (`WINEPREFIX` or a test root set),
//!   off for i386 guests and outside an environment;
//! - `0` (or any other unknown value): off;
//! - `save`: record and save (no loads);
//! - `verify`: save, and on a lookup miss compare the cached block, relocated, with a fresh
//!   translation (which is the one used); differences are counted and the first printed;
//! - `1` / `load`: save and load (step 3), x64 and i386.
//!
//! The root is the environment's `$WINEPREFIX/.vmmate-x86tc` ([`root`]; `VMMATE_X86_TC_DIR`
//! overrides it for tests), capped at `VMMATE_X86_TC_CAP_MIB` (default 1024) by evicting the
//! least recently used files when one is written ([`tcfile::evict`]). `VMMATE_X86_TC_STATS=1`:
//! a summary line at exit.
//!
//! Off in every debug or diagnostic mode: interpreter-only, trace_blocks, count_insns, count_ind,
//! x87_splits, the
//! helper-op list, the JIT dump, the dry run, the scanner and the perturbation (lockprof only
//! measures: allowed).
//!
//! What a block depends on besides its own bytes, and how a load checks it:
//! - the guest bytes the translation read (its instructions, live_in's look-ahead, native entry
//!   windows, the system-call stub): stored, compared with memory;
//! - the exits and native bindings in the images those bytes lie in: a per-image digest,
//!   stored per block, compared with the current one;
//! - HeapT0's layout (the inline heap paths): stored, compared;
//! - the native-code predicate (ARM64EC pages): re-evaluated for every page read;
//! - process-wide host addresses come from the data area; per-block ones are relocated
//!   (translate::HostRel), stub branches by stub id.
//!
//! Not saved: blocks with a byte outside a PE image, from rebased images, from pages that
//! were writable when translated or have been written since (smc), with a direct call
//! predicted from a register, with a branch to anything but a stub.

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed, Ordering::SeqCst};

use super::tcfile::{self, ImageId};
use super::{AddrMap, Config, Jit, code_avail, translate, xcopy};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    Off,
    Save,
    Verify,
    Load,
}

/// `VMMATE_X86_TC` as set; None when unset or empty (the default applies, [`default_mode`]).
fn setting() -> Option<Mode> {
    static M: std::sync::OnceLock<Option<Mode>> = std::sync::OnceLock::new();
    *M.get_or_init(|| setting_from(std::env::var_os("VMMATE_X86_TC").as_deref()))
}

/// [`setting`] for this value of the variable.
fn setting_from(v: Option<&std::ffi::OsStr>) -> Option<Mode> {
    let v = v.filter(|v| !v.is_empty())?;
    Some(match v.to_str() {
        Some("save") => Mode::Save,
        Some("verify") => Mode::Verify,
        Some("1") | Some("load") => Mode::Load,
        _ => Mode::Off,
    })
}

/// The mode without a setting: `load` for x64 guests inside an environment (the controller
/// sets `WINEPREFIX` for every confined process; an operator's test root counts too), off for
/// i386 guests (x86-emulator.md 10.14: not measured as a win yet) unless ahead-of-time
/// translation is on (`ahead`: its staged records are cache records, x86-emulator.md 10.50),
/// and off outside an environment (no cache in `~/.wine` from a stray run or a cargo test).
fn default_mode(bits32: bool, in_env: bool, ahead: bool) -> Mode {
    if in_env && (!bits32 || ahead) {
        Mode::Load
    } else {
        Mode::Off
    }
}

fn in_env() -> bool {
    std::env::var_os("WINEPREFIX").is_some_and(|v| !v.is_empty()) || test_root().is_some()
}

/// `VMMATE_X86_TC_DIR` when set to an absolute path (empty or relative: not set).
fn test_root() -> Option<std::path::PathBuf> {
    let d = std::path::PathBuf::from(std::env::var_os("VMMATE_X86_TC_DIR")?);
    d.is_absolute().then_some(d)
}

/// The cache file format this process reads and writes: `VMMATE_X86_TC_FORMAT=6` the format
/// read whole into memory (x86-emulator.md 10.16), anything else format 7, mapped with a tag per
/// record (10.32). The codegen key covers it, so the two never share a directory.
pub(crate) fn format() -> u32 {
    static F: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *F.get_or_init(|| format_from(std::env::var_os("VMMATE_X86_TC_FORMAT").as_deref()))
}

/// [`format`] for this value of the variable.
fn format_from(v: Option<&std::ffi::OsStr>) -> u32 {
    match v.and_then(|v| v.to_str()) {
        Some("6") => tcfile::VERSION,
        _ => tcfile::V7,
    }
}

/// The process's mode for guests of this width: off without the environment's secret.
fn mode_for(bits32: bool) -> Mode {
    if secret().is_none() {
        return Mode::Off;
    }
    setting().unwrap_or_else(|| default_mode(bits32, in_env(), super::ahead::explicit()))
}

/// The environment's cache secret (`VMMATE_X86_TC_KEY`, 64 hex digits; x86-emulator.md
/// 10.16): every file carries an HMAC under it ([`tcfile::seal`]). The controller makes one
/// per environment, outside anything the sandbox can read. None (no cache): unset or
/// malformed.
pub(crate) fn secret() -> Option<&'static [u8; 32]> {
    static S: std::sync::OnceLock<Option<[u8; 32]>> = std::sync::OnceLock::new();
    S.get_or_init(|| secret_from(std::env::var_os("VMMATE_X86_TC_KEY").as_deref()))
        .as_ref()
}

/// [`secret`] for this value.
fn secret_from(v: Option<&std::ffi::OsStr>) -> Option<[u8; 32]> {
    let v = v?.to_str()?.as_bytes();
    if v.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (k, b) in out.iter_mut().enumerate() {
        let h = |c: u8| (c as char).to_digit(16);
        *b = (h(v[2 * k])? * 16 + h(v[2 * k + 1])?) as u8;
    }
    Some(out)
}

/// The process's mode: that of its cache-enabled Jit (a process makes one shared Jit, and the
/// first one sets the codegen key, [`init`]); [`Mode::Off`] when no Jit uses the cache.
pub(crate) fn mode() -> Mode {
    *ACTIVE.get().unwrap_or(&Mode::Off)
}

/// The mode of the Jit that set [`KEY`] (set together with it, in [`init`]).
static ACTIVE: std::sync::OnceLock<Mode> = std::sync::OnceLock::new();

/// `VMMATE_X86_TC_STATS`: `1` (stderr) or an absolute directory (`tc-<pid>.log` there: the
/// controller's sandbox keeps stderr; the cache root is writable when the cache is on).
fn stats_dest() -> &'static Option<Option<std::path::PathBuf>> {
    static S: std::sync::OnceLock<Option<Option<std::path::PathBuf>>> = std::sync::OnceLock::new();
    S.get_or_init(|| match std::env::var_os("VMMATE_X86_TC_STATS") {
        Some(v) if v == "1" => Some(None),
        Some(v) if std::path::Path::new(&v).is_absolute() => Some(Some(v.into())),
        _ => None,
    })
}

fn stats_on() -> bool {
    stats_dest().is_some()
}

/// A statistics or diagnostics line (see [`stats_dest`]; stderr when it is not a directory).
fn report(line: &str) {
    if let Some(Some(dir)) = stats_dest() {
        use std::io::Write;
        let path = dir.join(format!("tc-{}.log", std::process::id()));
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(f, "{line}");
            return;
        }
    }
    eprintln!("{line}");
}

/// Is the cache on for a Jit with `cfg` (never in a debug or diagnostic mode, never for
/// single-step code)?
pub(crate) fn enabled_for(cfg: &Config) -> bool {
    mode_for(cfg.bits32) != Mode::Off
        && !cfg.single_step
        && !cfg.interp_only
        && !cfg.trace_blocks
        && !cfg.count_insns
        && !cfg.x87_splits
        && cfg.block_spin == 0
        && !cfg.count_ind
        && !cfg.x87_count_joins
        && std::env::var_os("VMMATE_X86_HELPER_OPS").is_none()
        && std::env::var_os("VMMATE_X86_JIT_DUMP").is_none()
        && !super::probe::any()
        && !super::tcdry::on()
        // (a test's broken translations never reach a cache)
        && super::MUTATE.load(std::sync::atomic::Ordering::Relaxed) == 0
        && !super::hostscan::on()
        && !super::hostscan::perturb_on()
        // (cached blocks carry no cause tags: x86-emulator.md 10.46)
        && !super::profile::wall_tags_on()
        && !super::profile::tags_check_on()
}

// ---- the codegen key ----

/// Build-time emitter fingerprint (`build.rs`, 32 lowercase hex digits).
pub(crate) const EMITTER_FP: &str = env!("VMMATE_X86_EMITTER_FP");

#[cfg(feature = "test-hooks")]
thread_local! {
    static TEST_BUILD_ID: std::cell::Cell<Option<[u8; 16]>> = const { std::cell::Cell::new(None) };
    static TEST_STABLE_KEY: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Test hook: override `build_id()` on the current thread (`None`: real image build id).
#[cfg(feature = "test-hooks")]
pub(crate) fn test_set_build_id(id: Option<[u8; 16]>) {
    TEST_BUILD_ID.with(|c| c.set(id));
}

/// Test hook: override `VMMATE_X86_TC_STABLEKEY` on the current thread (`None`: env).
#[cfg(feature = "test-hooks")]
pub(crate) fn test_set_stable_key(on: Option<bool>) {
    TEST_STABLE_KEY.with(|c| c.set(on));
}

/// `VMMATE_X86_TC_STABLEKEY=1` (read once, default off).
pub(crate) fn stable_key_on() -> bool {
    #[cfg(feature = "test-hooks")]
    if let Some(v) = TEST_STABLE_KEY.with(|c| c.get()) {
        return v;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| stable_key_from(std::env::var_os("VMMATE_X86_TC_STABLEKEY").as_deref()))
}

fn stable_key_from(v: Option<&std::ffi::OsStr>) -> bool {
    v.and_then(|s| s.to_str()) == Some("1")
}

fn effective_build_id() -> [u8; 16] {
    #[cfg(feature = "test-hooks")]
    if let Some(id) = TEST_BUILD_ID.with(|c| c.get()) {
        return id;
    }
    build_id()
}

/// The ELF image holding this code (Linux: the test executables, a Linux build): the first 16
/// bytes of its NT_GNU_BUILD_ID, else a hash of its executable segment (marked as the Mach-O
/// fallback is, byte 15 = 1).
#[cfg(target_os = "linux")]
fn build_id() -> [u8; 16] {
    struct Find {
        pc: usize,
        id: [u8; 16],
    }
    unsafe extern "C" fn each(
        info: *mut libc::dl_phdr_info,
        _size: libc::size_t,
        data: *mut libc::c_void,
    ) -> libc::c_int {
        // SAFETY: the loader's record of a loaded object and our Find; its program headers and
        // the segments they describe are mapped while the callback runs.
        unsafe {
            let f = &mut *(data as *mut Find);
            let info = &*info;
            let base = info.dlpi_addr as usize;
            if info.dlpi_phdr.is_null() || info.dlpi_phnum == 0 {
                return 0;
            }
            let ph = std::slice::from_raw_parts(info.dlpi_phdr, info.dlpi_phnum as usize);
            let seg = |p: &libc::Elf64_Phdr| {
                base + p.p_vaddr as usize..base + (p.p_vaddr + p.p_memsz) as usize
            };
            if !ph
                .iter()
                .any(|p| p.p_type == libc::PT_LOAD && seg(p).contains(&f.pc))
            {
                return 0;
            }
            for p in ph.iter().filter(|p| p.p_type == libc::PT_NOTE) {
                let notes = std::slice::from_raw_parts(
                    (base + p.p_vaddr as usize) as *const u8,
                    p.p_filesz as usize,
                );
                if let Some(id) = gnu_build_id(notes, p.p_align as usize) {
                    let n = id.len().min(16);
                    f.id[..n].copy_from_slice(&id[..n]);
                    return 1;
                }
            }
            // no build id: a hash of the executable segment
            if let Some(p) = ph
                .iter()
                .find(|p| p.p_type == libc::PT_LOAD && p.p_flags & libc::PF_X != 0)
            {
                let t = std::slice::from_raw_parts(
                    (base + p.p_vaddr as usize) as *const u8,
                    p.p_filesz as usize,
                );
                f.id[..4].copy_from_slice(&tcfile::crc32c(&[t]).to_le_bytes());
                f.id[4..12].copy_from_slice(&p.p_filesz.to_le_bytes());
                f.id[15] = 1;
            }
            1
        }
    }
    let mut f = Find {
        pc: build_id as *const () as usize,
        id: [0; 16],
    };
    // SAFETY: the callback only reads the loader's records and writes `f`.
    unsafe { libc::dl_iterate_phdr(Some(each), &mut f as *mut Find as *mut libc::c_void) };
    f.id
}

/// The descriptor of the NT_GNU_BUILD_ID note in an ELF note area (`notes`, from a segment
/// aligned to `align`: its notes are padded to max(4, align)), if there is one.
#[cfg(target_os = "linux")]
fn gnu_build_id(notes: &[u8], align: usize) -> Option<&[u8]> {
    let u32_at = |o: usize| -> Option<usize> {
        Some(u32::from_le_bytes(notes.get(o..o + 4)?.try_into().ok()?) as usize)
    };
    let a = if align.is_power_of_two() {
        align.max(4)
    } else {
        4
    };
    let pad = |n: usize| n.checked_add(a - 1).map(|v| v & !(a - 1));
    let mut o = 0usize;
    while o + 12 <= notes.len() {
        let (namesz, descsz, kind) = (u32_at(o)?, u32_at(o + 4)?, u32_at(o + 8)?);
        // (as glibc's ELF_NOTE_DESC_OFFSET / ELF_NOTE_NEXT_OFFSET: padded from the note's start)
        let name = o + 12;
        let desc = o.checked_add(pad(namesz.checked_add(12)?)?)?;
        let end = o.checked_add(pad(desc.checked_add(descsz)? - o)?)?;
        if kind == 3 && notes.get(name..name.checked_add(namesz)?)? == b"GNU\0" {
            return notes.get(desc..desc.checked_add(descsz)?);
        }
        o = end;
    }
    None
}

/// The Mach-O image (this dylib) holding this code: its LC_UUID, else a hash of its __TEXT.
#[cfg(not(target_os = "linux"))]
fn build_id() -> [u8; 16] {
    // SAFETY: dladdr of our own function; the Mach-O header of a loaded image is mapped and
    // its load commands follow it; __TEXT is mapped readable.
    unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        if libc::dladdr(build_id as *const libc::c_void, &mut info) == 0 || info.dli_fbase.is_null()
        {
            return [0; 16];
        }
        let base = info.dli_fbase as u64;
        let ncmds = *((base + 16) as *const u32);
        let mut lc = base + 32;
        let mut text = None;
        for _ in 0..ncmds {
            let cmd = *(lc as *const u32);
            let size = *((lc + 4) as *const u32) as u64;
            if cmd == 0x1b {
                // LC_UUID
                let mut u = [0u8; 16];
                u.copy_from_slice(std::slice::from_raw_parts((lc + 8) as *const u8, 16));
                return u;
            }
            if cmd == 0x19 {
                let name = std::slice::from_raw_parts((lc + 8) as *const u8, 16);
                if name.starts_with(b"__TEXT\0") {
                    text = Some((*((lc + 24) as *const u64), *((lc + 32) as *const u64)));
                }
            }
            lc += size;
        }
        // no LC_UUID: a hash of the text (mapped at the header, the start of __TEXT)
        let (_, size) = text.unwrap_or((0, 0));
        let t = std::slice::from_raw_parts(base as *const u8, size as usize);
        let c = tcfile::crc32c(&[t]);
        let mut u = [0u8; 16];
        u[..4].copy_from_slice(&c.to_le_bytes());
        u[4..12].copy_from_slice(&size.to_le_bytes());
        u[15] = 1;
        u
    }
}

/// The codegen key: the emulator build, the code-shaping configuration (every field of
/// `Config` through its Debug text: `fp_exceptions`, `fault_flags` and `split_lock_exact`
/// among them), the format, the host CPU features the emitters test (a prefix moved or
/// restored from an M2 to an M1, or `VMMATE_X86_ECV` flipped, gets another key and so
/// another directory: audit B4), and with `Config::fp_exceptions` at 1 the hardware path's
/// trap enables the stubs arm (x87 zones test MXCSR's masks only where they are armed).
pub(super) fn codegen_key(cfg: &Config) -> [u8; 16] {
    // (the cache holds canonical translations only: TIER3 option A, jit/unitrt.rs; and the
    // code cache's size, XPERF-CC128, shapes no generated word: records are position
    // independent and reach stubs and slots through the data area)
    // (CALLINL's caps shape nothing while the switch is off)
    // (OCTANE-JIT's smc_trim and park_range shape nothing: they change what a drop forgets)
    // (RING-KEEP shapes no generated word: it only picks where a run's ring cursor starts)
    // (XPERF-XLATECUT shapes nothing here: the code-buffer pool never does, and its Jcc
    // switch acts only through STATEMAP records, which canonical translations have none of;
    // both at their defaults, so the default Config is its own canonical one)
    // (STAGE-JIT shapes nothing: it moves where a translation is made, not what it is)
    // (PRELOCK shapes nothing: it translates atomic-adjacent blocks ahead, not differently)
    // (IND_PROBE shapes nothing persisted: it adds words to the stubs, never to a block)
    let d = Config::default();
    let cfg = &Config {
        cc128: false,
        stage_jit: false,
        prelock: false,
        ind_probe: false,
        bcond_exact: false,
        leaf_poll: false,
        // (J4 IC-CALLINL never shapes persisted canonical blocks: speculative targets are inlined
        // only live on ic_fill; J3b ic_miss_trim DOES shape ic_tails words, so it stays in the key)
        ic_callinl: false,
        ic_callinl_deopt: d.ic_callinl_deopt,
        smc_trim: d.smc_trim,
        park_range: d.park_range,
        ring_keep: false,
        xlate_pool: d.xlate_pool,
        xlate_jcc: d.xlate_jcc,
        // (OPT-OCTANE-FLAGS S-2: acts only under STATEMAP+FLAGS2; canonical translations have
        // neither, D6)
        lazy_fault_flags: d.lazy_fault_flags,
        // (FALLSB_CHURN shapes nothing persisted: image code keeps FALLSB's shape, and a
        // stand-down is limited, tc verify)
        fallsb_churn: d.fallsb_churn,
        call_inline_max: if cfg.call_inline {
            cfg.call_inline_max
        } else {
            super::CALL_INLINE_DEFAULT
        },
        // (tier 2's function threshold and invocation count shape no word)
        t2func_hot: d.t2func_hot,
        t2func_k: d.t2func_k,
        call_inline_big: if cfg.call_inline {
            cfg.call_inline_big
        } else {
            0
        },
        call_inline_tail: cfg.call_inline && cfg.call_inline_big > 0 && cfg.call_inline_tail,
        maddubs_keep_wide: cfg.maddubs_keep && cfg.maddubs_keep_wide,
        // (CARRIER_DYN_EXT shapes carrier_dynamic only while NZCV-CARRIER is on)
        carrier_dyn_ext: cfg.nzcv_carrier && cfg.carrier_dyn_ext,
        // (CARRIER_EDGE_TRIM trims redundant carrier mrs/msr only while NZCV-CARRIER is on)
        carrier_edge_trim: cfg.nzcv_carrier && cfg.carrier_edge_trim,
        ..super::unitrt::canonical(*cfg)
    };
    let hw = if cfg.fp_exceptions == crate::fpx::Switch::On {
        super::hw_enables()
    } else {
        0
    };
    codegen_key_for(cfg, super::host_features(), hw)
}

fn codegen_key_for(cfg: &Config, host: super::HostFeatures, hw: u32) -> [u8; 16] {
    codegen_key_with(
        cfg,
        host,
        hw,
        stable_key_on(),
        effective_build_id(),
        EMITTER_FP,
        cfg!(feature = "test-hooks"),
    )
}

fn codegen_key_with(
    cfg: &Config,
    host: super::HostFeatures,
    hw: u32,
    stable: bool,
    bid: [u8; 16],
    emitter_fp: &str,
    test_hooks: bool,
) -> [u8; 16] {
    use std::hash::{Hash, Hasher};
    let parts = if stable {
        // (distinct domain `sk1|` so stable-key and legacy build-id directories never collide;
        // Config part stays identical to today, only `build_id()` is replaced by the emitter
        // fingerprint and `cfg!(feature = "test-hooks")`)
        format!(
            "sk1|{:?}|fp:{}|th:{}|v{}|slots{}|data{}|faults{}|page{}|dbg{}|pic2|ics1|conts1|{:?}|nds{}|hw{:x}",
            cfg,
            emitter_fp,
            test_hooks,
            format(),
            super::HostSlot::COUNT,
            super::data::SIZE,
            super::fault::guest_faults_on(),
            super::smc::page_size(),
            cfg!(debug_assertions),
            host,
            super::translate::defer::max_saves(),
            hw
        )
    } else {
        format!(
            "{:?}|{:x?}|v{}|slots{}|data{}|faults{}|page{}|dbg{}|pic2|ics1|conts1|{:?}|nds{}|hw{:x}",
            cfg,
            bid,
            format(),
            super::HostSlot::COUNT,
            super::data::SIZE,
            super::fault::guest_faults_on(),
            super::smc::page_size(),
            cfg!(debug_assertions),
            host,
            super::translate::defer::max_saves(),
            hw
        )
    };
    let mut k = [0u8; 16];
    for (i, half) in k.chunks_mut(8).enumerate() {
        // (SipHash with fixed keys: the same in every process of this build)
        #[allow(
            deprecated,
            reason = "SipHasher with fixed keys gives the same hash in every process of a build; std has no stable replacement"
        )]
        let mut h = std::hash::SipHasher::new_with_keys(0x6d76_6d78_7463 + i as u64, 0x2);
        parts.hash(&mut h);
        half.copy_from_slice(&h.finish().to_le_bytes());
    }
    k
}

// ---- images ----

#[derive(Clone, Copy)]
pub(crate) struct Image {
    pub id: ImageId,
    /// The image's cache-file identity: `id` with the base replaced by a hash of the header
    /// page (ImageBase zeroed: the loader writes the load base there), top bit set
    /// ([`file_identity`]). Every base of the image shares this file (x86-tso-cache.md).
    pub fid: ImageId,
    /// The file of its base-bound records at this base ([`bound_identity`]): blocks that
    /// cannot move (an address outside the image, a native binding) or whose bytes differ
    /// from the shared record's here (a relocated absolute address, patched code).
    pub bfid: ImageId,
    pub end: u64,
    pub rebased: bool,
}

/// The cache-file identity of the image whose 4 KiB header page is `hdr` (`id`'s identity
/// fields, the header page's hash in place of the base). The ImageBase field is zeroed first;
/// nothing else in the header depends on where the image is.
/// Only the headers are hashed (`SizeOfHeaders`, at most the page): with a section alignment
/// under 4 KiB the page also holds section data the loader may relocate. None when the ImageBase
/// field is not inside them (the identity would depend on the base).
pub(crate) fn file_identity(
    id: ImageId,
    hdr: &[u8; 4096],
    lfanew: usize,
    pe64: bool,
    size_of_headers: usize,
) -> Option<ImageId> {
    let mut h = *hdr;
    let (at, n) = if pe64 {
        (lfanew + 24 + 24, 8)
    } else {
        (lfanew + 24 + 28, 4)
    };
    if at + n > h.len() {
        return None;
    }
    // (a header size that does not cover the optional header is malformed: hash that far)
    let len = size_of_headers.min(h.len()).max(at + n);
    h[at..at + n].fill(0);
    let c = tcfile::crc32c(&[&h[..len]]) as u64;
    let c2 = tcfile::crc32c(&[&h[..len], b"vmm-x86tc-hdr"]) as u64;
    Some(ImageId {
        base: 1 << 63 | c << 32 | c2,
        ..id
    })
}

/// The identity of the file of `fid`'s base-bound records at `base`: the header hash mixed with
/// the base, top bit clear (never a [`file_identity`], whose top bit is set), the base's 64 KiB
/// granule in the low half. Each base of an image has its own, so a base-bound record never
/// keeps another base from saving its own (x86-tso-cache.md 6.4).
pub(crate) fn bound_identity(fid: ImageId, base: u64) -> ImageId {
    let h = tcfile::crc32c(&[
        &fid.base.to_le_bytes(),
        &base.to_le_bytes(),
        b"vmm-x86tc-bound",
    ]) as u64;
    ImageId {
        base: (h & 0x7fff_ffff) << 32 | (base >> 16) & 0xffff_ffff,
        ..fid
    }
}

/// Is `id` a shared (position-independent) file's identity, not a base-bound one's?
fn shared_file(id: &ImageId) -> bool {
    id.base >> 63 == 1
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

/// Images by 64 KiB granule (memoized PE header scans).
#[derive(Default)]
pub(crate) struct Images {
    granules: AddrMap<Option<Image>>,
}

impl Images {
    /// The image containing `a`, scanning for a PE header at 64 KiB boundaries below (at most
    /// 32 MiB), memoized per granule. Reads only readable pages.
    pub fn of(&mut self, a: u64) -> Option<Image> {
        self.of_within(a, 512)
    }

    /// [`Self::of`], scanning at most `granules` 64 KiB granules below `a`.
    pub fn of_within(&mut self, a: u64, granules: u32) -> Option<Image> {
        let g = a >> 16;
        if let Some(r) = self.granules.get(&g) {
            return r.filter(|im| a < im.end);
        }
        let mut visited = Vec::new();
        let mut found = None;
        let mut base = a & !0xffff;
        // (left > 0 after the scan: it ended on a known granule, an unmapped one, a header or the
        // bottom of the address space)
        let mut left = granules;
        while left > 0 {
            if let Some(r) = self.granules.get(&(base >> 16)) {
                found = r.filter(|im| a < im.end);
                break;
            }
            // (an unmapped granule is not remembered: an image may be mapped there later)
            if code_avail(base) < 2 {
                break;
            }
            visited.push(base >> 16);
            if let Some(mz) = xcopy::read::<64>(base)
                && mz[..2] == *b"MZ"
            {
                let lfanew = u32_at(&mz, 60) as u64;
                if lfanew < 0x1000
                    && code_avail(base + lfanew) >= 15
                    && code_avail(base + lfanew + 0x77 - 14) >= 15
                    && let Some(pe) = xcopy::read::<0x78>(base + lfanew)
                    && pe[..4] == *b"PE\0\0"
                {
                    let opt = 24;
                    let magic = u16::from_le_bytes([pe[opt], pe[opt + 1]]);
                    let image_base = if magic == 0x20b {
                        u64::from_le_bytes(pe[opt + 24..opt + 32].try_into().unwrap())
                    } else {
                        u32_at(&pe, opt + 28) as u64
                    };
                    let size = u32_at(&pe, opt + 56);
                    let id = ImageId {
                        stamp: u32_at(&pe, 8),
                        size,
                        checksum: u32_at(&pe, opt + 64),
                        base,
                    };
                    // (the header page: an image's first page is always mapped and readable)
                    let fid = if code_avail(base) >= 15 && code_avail(base + 4095 - 14) >= 15 {
                        xcopy::read::<4096>(base).and_then(|h| {
                            file_identity(
                                id,
                                &h,
                                lfanew as usize,
                                magic == 0x20b,
                                u32_at(&pe, opt + 60) as usize,
                            )
                        })
                    } else {
                        None
                    };
                    let Some(fid) = fid else {
                        break;
                    };
                    let im = Image {
                        id,
                        fid,
                        bfid: bound_identity(fid, base),
                        end: base + size as u64,
                        rebased: image_base != base,
                    };
                    if size != 0 {
                        for k in (base >> 16)..=((im.end - 1) >> 16) {
                            self.granules.insert(k, Some(im));
                        }
                        found = (a < im.end).then_some(im);
                    }
                }
                break;
            }
            if base < 0x10000 {
                break;
            }
            base -= 0x10000;
            left -= 1;
        }
        // (a scan that ran out of granules says nothing: a header may lie further down)
        if left > 0 {
            for v in visited {
                self.granules.entry(v).or_insert(None);
            }
        }
        found
    }

    /// `[addr, addr+len)` changed (Jit::in_image's memo): forget its granules outside images,
    /// and the images whose header (base) it covers. A view is unmapped whole, so a write or a
    /// protection change elsewhere in an image keeps it (no scan back to its header after each
    /// self-modifying write).
    pub fn forget_views(&mut self, addr: u64, len: u64) {
        if len == 0 || self.granules.is_empty() {
            return;
        }
        let end = addr.saturating_add(len - 1);
        let (lo, hi) = (addr >> 16, end >> 16);
        let gone = |im: &Option<Image>| im.is_none_or(|im| (addr..=end).contains(&im.id.base));
        if hi - lo < 4096 {
            for g in lo..=hi {
                if !self.granules.get(&g).is_some_and(gone) {
                    continue;
                }
                if let Some(Some(im)) = self.granules.remove(&g) {
                    for k in (im.id.base >> 16)..=((im.end - 1) >> 16) {
                        self.granules.remove(&k);
                    }
                }
            }
        } else {
            self.granules.retain(|&g, im| match im {
                None => !(lo..=hi).contains(&g),
                Some(im) => !(addr..=end).contains(&im.id.base),
            });
        }
    }

    /// `[addr, addr+len)` may have been unmapped or remapped: forget its granules.
    pub fn forget(&mut self, addr: u64, len: u64) {
        if len == 0 || self.granules.is_empty() {
            return;
        }
        let (lo, hi) = (addr >> 16, addr.saturating_add(len - 1) >> 16);
        if hi - lo < 4096 {
            for g in lo..=hi {
                // an image covering the range loses all its granules
                if let Some(Some(im)) = self.granules.remove(&g) {
                    let b = im.id.base;
                    for k in (b >> 16)..=((im.end - 1) >> 16) {
                        self.granules.remove(&k);
                    }
                }
            }
        } else {
            self.granules.retain(|&g, im| {
                !(g >= lo && g <= hi)
                    && !im.is_some_and(|im| im.id.base >> 16 <= hi && (im.end - 1) >> 16 >= lo)
            });
        }
    }
}

// ---- digests ----

fn mix(h: u64, v: u64) -> u64 {
    (h ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(29)
}

/// Order-independent digest of the exits and native bindings inside `im` (sum of per-entry
/// hashes), with nothing particular to this process: a binding's function as its offset in
/// this dylib (or its stable binding identity under `VMMATE_X86_TC_STABLEKEY=1`), whether it
/// has an aux word (relocated), not its context (relocated).
pub(crate) fn digest(jit: &Jit, im: &Image) -> u64 {
    digest_range(jit, im.id.base, im.end)
}

/// Order-independent exit/binding digest over `[base, end)`, shared with [`super::tcdry`].
pub(crate) fn digest_range(jit: &Jit, base: u64, end: u64) -> u64 {
    digest_range_for(jit, base, end, stable_key_on())
}

#[cfg(test)]
fn digest_for(jit: &Jit, im: &Image, stable: bool) -> u64 {
    digest_range_for(jit, im.id.base, im.end, stable)
}

pub(crate) fn digest_range_for(jit: &Jit, base: u64, end: u64, stable: bool) -> u64 {
    let mut d = 0u64;
    for &e in jit.exits.iter() {
        if e >= base && e < end {
            d = d.wrapping_add(mix(1, e - base));
        }
    }
    let me = digest as *const () as usize as u64;
    for (&a, nb) in jit.natives.iter() {
        if a >= base && a < end {
            let mut h = mix(2, a - base);
            h = mix(
                h,
                nb.f.map_or(0, |f| {
                    if stable && nb.stable_id != 0 {
                        nb.stable_id
                    } else {
                        (f as usize as u64).wrapping_sub(me)
                    }
                }),
            );
            h = mix(h, nb.intrinsic as u64);
            h = mix(h, nb.leaf as u64);
            h = mix(h, (nb.aux != 0) as u64);
            h = mix(h, nb.head as u64);
            h = mix(h, (nb.head >> 64) as u64);
            h = mix(h, nb.keep as u64);
            h = mix(h, (nb.keep >> 64) as u64);
            // an import thunk's binding: its slot and the export it stands for, image-relative
            // when inside this image (blocks that relied on one are not saved: `thunk_ok`
            // reads another image; this keeps the digest a full identity of the binding)
            let rel = |v: u64| {
                if v >= base && v < end {
                    mix(3, v - base)
                } else {
                    mix(4, (v != 0) as u64)
                }
            };
            h = mix(h, rel(nb.thunk));
            h = mix(h, rel(nb.thunk_expect));
            d = d.wrapping_add(h);
        }
    }
    d
}

/// HeapT0's layout as generated code sees it, or in an x64 process the x64 heap binding's ABI
/// while vmmate-heap's descriptor is enabled (every block saved then carries it, so a
/// run with the binding off loads none of them and a run with it on loads no block translated
/// without it); 0: neither. No addresses: bound sites load them from the data area.
pub(crate) fn heap_layout() -> u64 {
    match super::native::HEAP_T0.get() {
        None => match super::native::X64_HEAP.get().and_then(|h| h.leaves()) {
            None => 0,
            // 0x65: N1 inline-hook safety (leaf-miss restore reads immutable *_ORIG table slots)
            Some(_) => mix(0x65, super::native::X64_HEAP_ABI as u64) | 1,
        },
        Some(h) => {
            mix(
                mix(
                    mix(
                        mix(mix(0x48, h.hfb_off as u64), h.way_size as u64),
                        h.ways as u64,
                    ),
                    h.gen_stride as u64,
                ),
                (h.gens != 0) as u64,
            ) | 1
        }
    }
}

// ---- state ----

/// Blocks recorded for one image this run.
struct SaveImg {
    id: ImageId,
    /// The image's full identity (`fid`, `bfid`, `id.base`, `rebased`) for `hotprof` cold checks
    /// and deterministic lowest-base-first ordering.
    hot_im: Option<Image>,
    /// Monotonic creation sequence within [`State`] so `retired`/`bfid`/`fid` entries for the same
    /// image keep first-translation order when folded into `hotprof`.
    hot_seq: u64,
    blob: Vec<u8>,
    recs: Vec<(u32, u32, u32)>,
    rvas: HashSet<u32>,
    /// When a checkpoint first left these blocks for later ([`plan_deferrals`]; None: never).
    deferred_at: Option<std::time::Instant>,
}

impl SaveImg {
    fn new(id: ImageId, hot_im: Option<Image>, hot_seq: u64) -> SaveImg {
        SaveImg {
            id,
            hot_im,
            hot_seq,
            blob: Vec::new(),
            recs: Vec::new(),
            rvas: HashSet::new(),
            deferred_at: None,
        }
    }

    /// Take `other`'s records (the same image's) into this one; the earlier deferral time stays.
    fn absorb(&mut self, other: SaveImg) {
        debug_assert!(other.id == self.id);
        self.hot_im = self.hot_im.or(other.hot_im);
        self.hot_seq = self.hot_seq.min(other.hot_seq);
        let shift = self.blob.len() as u32;
        self.blob.extend_from_slice(&other.blob);
        self.recs.extend(
            other
                .recs
                .iter()
                .map(|&(rva, at, len)| (rva, at + shift, len)),
        );
        self.rvas.extend(other.rvas);
        self.deferred_at = match (self.deferred_at, other.deferred_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }
}

#[derive(Default)]
pub(crate) struct State {
    pub images: Images,
    /// digest per image, as of a DIGEST_VERSION
    digests: AddrMap<(ImageId, u64, u64)>,
    save: AddrMap<SaveImg>,
    save_bytes: usize,
    hot_seq: u64,
    /// rvas this process wrote to this image's file (checkpoints): not recorded again (the
    /// rvas of the file it read are looked up in that file).
    pub known: AddrMap<(ImageId, HashSet<u32>)>,
    /// each image's file, once looked for (by base)
    files: AddrMap<FileState>,
    /// (base, rva) of records refused as malformed or failing their tag: recorded again, and the
    /// new record replaces the file's ([`tcfile::write7`])
    bad: HashSet<(u64, u32)>,
    /// (file identity, rva) of records bound to another image base than this process's: not
    /// looked up again ([`wants`]).
    elsewhere: HashSet<(u64, u32)>,
    /// (shared file identity, rva) of position-independent records refused here for their bytes:
    /// this base records its own, base-bound ([`record`]).
    rebound: HashSet<(u64, u32)>,
    /// Blocks of an image that another one replaced at the same base (unmapped and mapped
    /// again): written by the next checkpoint or the exit, never deferred.
    retired: Vec<SaveImg>,
    /// [`finish`] took the blocks: a checkpoint's unwritten blocks are dropped (counted in
    /// [`CKPT_DROPPED_BLOCKS`]), not put back where nobody writes them again.
    finished: bool,
}

#[derive(Clone)]
enum FileState {
    /// no (valid) file for this image
    Missing(ImageId),
    Loaded(std::sync::Arc<tcfile::File>),
}

impl State {
    /// `im`'s digest now (cached per DIGEST_VERSION).
    pub fn digest(&mut self, jit: &Jit, im: &Image) -> u64 {
        let v = super::tcdry::DIGEST_VERSION.load(Relaxed);
        if let Some(&(id, ver, d)) = self.digests.get(&im.id.base)
            && id == im.id
            && ver == v
        {
            return d;
        }
        let d = digest(jit, im);
        self.digests.insert(im.id.base, (im.id, v, d));
        d
    }
}

pub(crate) static STATE: Mutex<Option<State>> = Mutex::new(None);

/// `[addr, addr+len)` changed mapping or protection (invalidation): forget its images.
pub(crate) fn forget(addr: u64, len: u64) {
    {
        let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(st) = g.as_mut() {
            st.images.forget(addr, len);
        }
    }
    super::ahead::forget(addr, len);
}

/// At most this much recorded per process (the rest is not saved).
const MAX_SAVE_BYTES: usize = 256 << 20;

/// What a translation read ([`record`]): the (address, length) runs and their bytes as read,
/// in order; its direct ARM64EC targets; a direct call predicted from a register; its extent
/// limited by an unverified page; something not recordable.
pub(crate) struct Reads<'a> {
    pub runs: &'a [(u64, u32)],
    pub bytes: &'a [u8],
    pub ec: &'a [u64],
    pub pred: bool,
    pub limited: bool,
    pub bad: bool,
}

/// Fill `dst` (guest bytes at `a`) from the bytes `r` captured: every byte covered, and
/// overlapping captures agreeing (bytes that changed during the translation: false).
fn from_captured(r: &Reads, dst: &mut [u8], a: u64) -> bool {
    let end = a + dst.len() as u64;
    let mut have = vec![false; dst.len()];
    let mut off = 0usize;
    for &(ra, n) in r.runs {
        let src = &r.bytes[off..off + n as usize];
        off += n as usize;
        let (lo, hi) = (ra.max(a), (ra + n as u64).min(end));
        for x in lo..hi {
            let (d, s) = ((x - a) as usize, src[(x - ra) as usize]);
            if have[d] && dst[d] != s {
                return false;
            }
            dst[d] = s;
            have[d] = true;
        }
    }
    have.iter().all(|&h| h)
}

pub(crate) static RECORDED: AtomicU64 = AtomicU64::new(0);
/// Why a translation was not recorded (`VMMATE_X86_TC_STATS`).
#[derive(Clone, Copy)]
enum Skip {
    /// predicted call, unrecordable read, no reads, bytes not as read
    Reads,
    /// a page writable when translated or written since
    Smc,
    /// a branch to something not a stub
    Stub,
    /// not in an image
    Image,
    /// a read outside an image, or in a rebased one
    Images,
    /// rebased, too many images, the record budget spent
    Limit,
    /// not encodable (bounds, bytes)
    Encode,
}
static NOT_SAVED: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// Records saved position-independent ([`Pic`]); the rest are bound to their base.
pub(crate) static RECORDED_PIC: AtomicU64 = AtomicU64::new(0);

fn rel_kinds(h: &[(u32, u8, u64)]) -> Vec<u8> {
    h.iter().map(|x| x.1).collect()
}

/// A block's image when the block can be saved position-independent (x86-tso-cache.md): its
/// translation tagged every rip-derived guest address (64-bit code), it binds no native code,
/// and every guest address it holds or read lies in the image.
pub(crate) struct Pic {
    base: u64,
    end: u64,
}

impl Pic {
    fn of(
        im: &Image,
        out: &translate::Out,
        hkinds: &[u8],
        ec: &[u64],
        reads: &[(u64, u32)],
        nimages: usize,
    ) -> Option<Pic> {
        use tcfile::rel;
        let p = Pic {
            base: im.id.base,
            end: im.end,
        };
        let grelocs = out.grelocs.as_ref()?;
        let inside = |a: u64| a >= p.base && a <= p.end;
        // (a block with STATEMAP records is not saved: the image has no state table)
        let ok = nimages == 1
            && out.states.is_empty()
            && p.base != 0
            && p.end < tcfile::CANON
            && hkinds
                .iter()
                .all(|&k| k == rel::HINST || k == rel::SYSCALL_EC || k == rel::T2_COUNT)
            && inside(out.guest_lo)
            && inside(out.guest_end)
            && out.bounds.iter().all(|b| inside(b.1))
            && out.deps.iter().all(|&d| inside(d))
            && out.slots.iter().all(|s| inside(s.1))
            && out.hrelocs.iter().all(|h| match h.1 {
                translate::HostRel::HInst(a)
                | translate::HostRel::SyscallEc(a)
                | translate::HostRel::T2Count(a) => inside(a),
                _ => false,
            })
            && ec.iter().all(|&a| inside(a))
            && reads
                .iter()
                .all(|&(a, n)| inside(a) && inside(a + n as u64))
            && grelocs.iter().all(|&w| {
                super::a64::mov_imm_fixed48_value(&out.code, w as usize).is_some_and(inside)
            });
        ok.then_some(p)
    }

    fn canon(&self, a: u64) -> u64 {
        a - self.base + tcfile::CANON
    }

    fn uncanon(&self, a: u64) -> u64 {
        a - tcfile::CANON + self.base
    }
}

fn not_saved(r: Skip) {
    NOT_SAVED[r as usize].fetch_add(1, Relaxed);
}

/// A block of `rip` was translated (`out`, placed; `relocs` its stub branches) and published
/// (its pages smc-protected): record it for the image's cache file if it qualifies. `reads`
/// are the guest ranges the translation read, `pred` whether a direct call was predicted
/// from a register. Caller holds the JIT lock.
pub(crate) fn record(
    jit: &Jit,
    rip: u64,
    out: &translate::Out,
    relocs: &[(u32, bool, usize)],
    r: Reads,
) {
    debug_assert!(!jit.cfg.count_insns && !jit.cfg.single_step);
    // (a unit or a block with state records: no record format holds them, stage 1; with a
    // tier-3 switch on, no live translation at all: the cache's records are canonical, staged
    // by the ahead worker, TIER3 option A)
    if !super::unitrt::persistable(out, super::unitrt::Store::Tc)
        || super::unitrt::live_unsaved(&jit.cfg)
    {
        return;
    }
    let reads = r.runs;
    let total: usize = reads.iter().map(|x| x.1 as usize).sum();
    if r.pred || r.bad || reads.is_empty() || total != r.bytes.len() {
        not_saved(Skip::Reads);
        return;
    }
    // smc: every protected page read-only when translated and never written
    let mut clean = true;
    for &(_, g) in &out.bounds {
        clean &= super::smc::clean(g, g + 16);
    }
    for &d in &out.deps {
        let lo = d.saturating_sub(super::native::DEP_PRE);
        let hi = d.saturating_add(super::native::DEP_POST);
        clean &= super::smc::clean(lo, hi);
    }
    if !clean {
        not_saved(Skip::Smc);
        return;
    }
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = g.get_or_insert_with(State::default);
    let Some(p) = plan(jit, rip, out, relocs, &r, st, false) else {
        return;
    };
    let digests: Vec<(ImageId, u64)> = p.images.iter().map(|i| (i.id, st.digest(jit, i))).collect();
    let fk = p.fid.base;
    let si = st.save.entry(fk).or_insert_with(|| {
        st.hot_seq += 1;
        SaveImg::new(p.fid, Some(p.im), st.hot_seq)
    });
    si.hot_im.get_or_insert(p.im);
    if p.pic.is_some() {
        RECORDED_PIC.fetch_add(1, Relaxed);
    }
    let at = si.blob.len();
    if emit(out, &r, &p, &digests, &mut si.blob) {
        let len = si.blob.len() - at;
        si.recs.push((p.rva, at as u32, len as u32));
        si.rvas.insert(p.rva);
        st.save_bytes += len;
        PENDING_BYTES.store(st.save_bytes, Relaxed);
        RECORDED.fetch_add(1, Relaxed);
        start_checkpoints();
    } else {
        not_saved(Skip::Encode);
    }
}

/// What [`record`] and [`encode_staged`] decided under the cache's state lock: the stub-relative
/// branches, host relocations and unplaced code, the images the block read, its rva, whether it
/// is position-independent, the identity of the file it goes in.
struct Planned {
    rel: Vec<(u32, bool, u8)>,
    hrel: Vec<(u32, u8, u64)>,
    code: Vec<u32>,
    images: Vec<Image>,
    im: Image,
    rva: u32,
    pic: Option<Pic>,
    fid: ImageId,
}

/// [`record`]'s checks from the stub check on, under the state lock (`staged`: no counts and no
/// save budget, [`encode_staged`]). None: not recordable, or recorded already.
fn plan(
    jit: &Jit,
    rip: u64,
    out: &translate::Out,
    relocs: &[(u32, bool, usize)],
    r: &Reads,
    st: &mut State,
    staged: bool,
) -> Option<Planned> {
    let not_saved = |k: Skip| {
        if !staged {
            not_saved(k);
        }
    };
    let reads = r.runs;
    // stub branches by stub id
    let stubs = jit.stubs.list();
    let mut rel = Vec::with_capacity(relocs.len());
    for &(off, bl, to) in relocs {
        match stubs.iter().position(|&s| s == to) {
            Some(k) => rel.push((off, bl, k as u8)),
            None => {
                not_saved(Skip::Stub);
                return None;
            }
        }
    }
    let hrel: Vec<(u32, u8, u64)> = out
        .hrelocs
        .iter()
        .map(|&(off, r)| {
            use tcfile::rel;
            use translate::HostRel as H;
            match r {
                H::HInst(a) => (off, rel::HINST, a),
                H::NativeFn(a) => (off, rel::NATIVE_FN, a),
                H::NativeAux(a) => (off, rel::NATIVE_AUX, a),
                H::BodySlot(a) => (off, rel::BODY_SLOT, a),
                H::SyscallEc(a) => (off, rel::SYSCALL_EC, a),
                H::NativeCtx(a) => (off, rel::NATIVE_CTX, a),
                H::T2Count(a) => (off, rel::T2_COUNT, a),
            }
        })
        .collect();
    // the unplaced code: stub branch words 0
    let mut code = out.code.clone();
    // (a tier-2 function counter as the translator emits it: slot 0, the NOP; this process's
    // slot is resolved again at load, tier2/func.rs)
    for &(off, r) in &out.hrelocs {
        if matches!(r, translate::HostRel::T2Count(_)) {
            let k = off as usize / 4;
            code[k] = super::a64::NOP;
            for j in [k + 2, k + 4] {
                code[j] &= !(0xfff << 10);
            }
        }
    }
    for &(off, _, _) in relocs {
        code[off as usize / 4] = 0;
    }
    let Some(im) = st.images.of(rip) else {
        not_saved(Skip::Image);
        return None;
    };
    let mut images = vec![im];
    for &(a, n) in reads {
        match st.images.of(a) {
            Some(i2) if a + n as u64 <= i2.end && !i2.rebased => {
                if !images.iter().any(|x| x.id == i2.id) {
                    images.push(i2);
                }
            }
            _ => {
                not_saved(Skip::Images);
                return None;
            }
        }
    }
    if im.rebased || images.len() > 8 || (!staged && st.save_bytes > MAX_SAVE_BYTES) {
        not_saved(Skip::Limit);
        return None;
    }
    let rva = (rip - im.id.base) as u32;
    // position-independent when every rip-derived address lies in this one image, and its
    // shared record was not refused here for its bytes (then it is this base's own)
    let pic = Pic::of(&im, out, &rel_kinds(&hrel), r.ec, reads, images.len())
        .filter(|_| !st.rebound.contains(&(im.fid.base, rva)));
    // (the file's state is per file identity: every base of the image shares one file for
    // position-independent records, and each base has its own for base-bound ones)
    let fid = if pic.is_some() { im.fid } else { im.bfid };
    let fk = fid.base;
    if st
        .known
        .get(&fk)
        .is_some_and(|(id, s)| *id == fid && s.contains(&rva))
        || (st.files.get(&fk).is_some_and(|f| match f {
            FileState::Loaded(f) => f.id == fid && f.find(rva).is_some(),
            FileState::Missing(_) => false,
        }) && !st.bad.contains(&(fk, rva)))
        || st
            .save
            .get(&fk)
            .is_some_and(|s| s.id == fid && s.rvas.contains(&rva))
    {
        return None;
    }
    Some(Planned {
        rel,
        hrel,
        code,
        images,
        im,
        rva,
        pic,
        fid,
    })
}

/// The record of the block [`plan`] accepted, appended to `sink` (false: not encodable).
fn emit(
    out: &translate::Out,
    r: &Reads,
    p: &Planned,
    digests: &[(ImageId, u64)],
    sink: &mut Vec<u8>,
) -> bool {
    let Planned {
        rel,
        hrel,
        code,
        im,
        rva,
        pic,
        ..
    } = p;
    let reads = r.runs;
    let canon = |a: u64| pic.as_ref().map_or(a, |p| p.canon(a));
    let mut ccode = code.clone();
    if let Some(p) = &pic {
        for &w in out.grelocs.as_deref().unwrap_or(&[]) {
            let v = super::a64::mov_imm_fixed48_value(&ccode, w as usize).unwrap_or(0);
            if !super::a64::set_mov_imm_fixed48(&mut ccode, w as usize, p.canon(v)) {
                return false;
            }
        }
    }
    let chrel: Vec<(u32, u8, u64)> = hrel.iter().map(|&(o, k, a)| (o, k, canon(a))).collect();
    let cbounds: Vec<(u32, u64)> = out.bounds.iter().map(|&(h, g)| (h, canon(g))).collect();
    let cdeps: Vec<u64> = out.deps.iter().map(|&d| canon(d)).collect();
    let cec: Vec<u64> = r.ec.iter().map(|&d| canon(d)).collect();
    let cslots: Vec<(u32, u64, bool)> = out
        .slots
        .iter()
        .map(|&(o, t, c)| (o, canon(t), c))
        .collect();
    let cdig: Vec<(ImageId, u64)> = digests
        .iter()
        .map(|&(id, d)| {
            (
                ImageId {
                    base: canon(id.base),
                    ..id
                },
                d,
            )
        })
        .collect();
    let creads: Vec<(u64, u32)> = reads.iter().map(|&(a, n)| (canon(a), n)).collect();
    let b = tcfile::BlockIn {
        rva: *rva,
        ninsts: out.ninsts.min(u16::MAX as usize) as u16,
        nhelpers: out.nhelpers.min(u16::MAX as usize) as u16,
        body: out.body,
        limited: r.limited,
        hash: out.hash,
        guest_lo: canon(out.guest_lo),
        guest_end: canon(out.guest_end),
        heap: heap_layout(),
        code: &ccode,
        relocs: rel,
        hrelocs: &chrel,
        grelocs: if pic.is_some() {
            out.grelocs.as_deref().unwrap_or(&[])
        } else {
            &[]
        },
        bound: if pic.is_some() { 0 } else { im.id.base },
        bounds: &cbounds,
        deps: &cdeps,
        ec: &cec,
        slots: &cslots,
        ics: &out.ics,
        conts: &out.conts,
        digests: &cdig,
        runs: &creads,
    };
    // (the bytes as the translation read them, not as memory holds them now)
    let uncanon = |a: u64| pic.as_ref().map_or(a, |p| p.uncanon(a));
    tcfile::encode_block(sink, &b, super::NSTUBS as u8, |d, a| {
        from_captured(r, d, uncanon(a))
    })
}

/// A staging translation ([`super::ahead`]) as a cache record: (file identity, rva,
/// record), or None when it would not be saved. As [`record`], but the pages a block read need
/// not be smc-protected (the guest has not run them): each instruction and native entry window
/// must lie in the image's code (`clean`: executable sections that are not writable), and the
/// load path checks the bytes before and after protecting the pages, as for any record.
pub(crate) fn encode_staged(
    jit: &Jit,
    rip: u64,
    out: &translate::Out,
    r: Reads,
    clean: &dyn Fn(u64) -> bool,
) -> Option<(ImageId, Image, u32, Vec<u8>)> {
    let ok = out.bounds.iter().all(|&(_, g)| clean(g) && clean(g + 15))
        && out.deps.iter().all(|&d| {
            let lo = d.saturating_sub(super::native::DEP_PRE);
            let hi = d.saturating_add(super::native::DEP_POST);
            clean(lo) && clean(hi.saturating_sub(1))
        })
        && (!out.bounds.is_empty() || (clean(out.guest_lo) && clean(out.guest_end - 1)));
    let reads = r.runs;
    let total: usize = reads.iter().map(|x| x.1 as usize).sum();
    if !ok || r.pred || r.bad || reads.is_empty() || total != r.bytes.len() {
        return None;
    }
    let p = {
        let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
        plan(
            jit,
            rip,
            out,
            &out.relocs,
            &r,
            g.get_or_insert_with(State::default),
            true,
        )?
    };
    // (the staging Jit's own bindings, never the shared per-version cache of the live ones;
    // the state lock is not held: guest threads take it at every miss)
    let digests: Vec<(ImageId, u64)> = p.images.iter().map(|i| (i.id, digest(jit, i))).collect();
    let mut rec = Vec::new();
    emit(out, &r, &p, &digests, &mut rec).then_some((p.fid, p.im, p.rva, rec))
}

/// A staged record was published: it joins its image's save set as a translation's
/// record would (unless that rva is saved or known already).
pub(crate) fn adopt(fid: ImageId, im: Image, rva: u32, rec: &[u8]) {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = g.get_or_insert_with(State::default);
    let fk = fid.base;
    if st.finished
        || st.save_bytes > MAX_SAVE_BYTES
        || st
            .known
            .get(&fk)
            .is_some_and(|(id, s)| *id == fid && s.contains(&rva))
        || (st.files.get(&fk).is_some_and(|f| match f {
            FileState::Loaded(f) => f.id == fid && f.find(rva).is_some(),
            FileState::Missing(_) => false,
        }) && !st.bad.contains(&(fk, rva)))
        || st
            .save
            .get(&fk)
            .is_some_and(|s| s.id == fid && s.rvas.contains(&rva))
    {
        return;
    }
    let si = st.save.entry(fk).or_insert_with(|| {
        st.hot_seq += 1;
        SaveImg::new(fid, Some(im), st.hot_seq)
    });
    if si.id != fid {
        return;
    }
    si.hot_im.get_or_insert(im);
    let at = si.blob.len();
    si.blob.extend_from_slice(rec);
    si.recs.push((rva, at as u32, rec.len() as u32));
    si.rvas.insert(rva);
    st.save_bytes += rec.len();
    PENDING_BYTES.store(st.save_bytes, Relaxed);
    ADOPTED.fetch_add(1, Relaxed);
    start_checkpoints();
}

/// Staged records adopted into a save set ([`adopt`]).
pub(crate) static ADOPTED: AtomicU64 = AtomicU64::new(0);

// ---- loading ----

/// Does a lookup miss consult the cache (load or verify mode)?
pub(crate) fn loads_on() -> bool {
    matches!(mode(), Mode::Load | Mode::Verify)
}

/// Why a cached block was not used (`VMMATE_X86_TC_STATS`).
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum Refuse {
    /// a deferred range or a native binding was pending
    Pending,
    /// the image at the block's base is not the file's any more
    Image,
    /// a page it read is not execute-verified yet, or is native (ARM64EC) code
    Pages,
    /// the guest bytes differ
    Bytes,
    /// an exit/binding digest or HeapT0's layout differs
    Digest,
    /// a relocation cannot be resolved (binding gone, no system-call target, undecodable)
    Reloc,
    /// the record does not parse
    Record,
}

const NREFUSE: usize = 7;
static REFUSED: [AtomicU64; NREFUSE] = [const { AtomicU64::new(0) }; NREFUSE];
pub(crate) static LOADED: AtomicU64 = AtomicU64::new(0);
/// Of them loaded as successors of another ([`super::Jit::tc_group`]), and slots patched
/// to a present target at load.
pub(crate) static GROUP_LOADED: AtomicU64 = AtomicU64::new(0);
pub(crate) static PRELINKS: AtomicU64 = AtomicU64::new(0);
/// Loads at a link (under the lock, no precheck).
pub(crate) static LINK_LOADS: AtomicU64 = AtomicU64::new(0);
pub(crate) static VERIFIED: AtomicU64 = AtomicU64::new(0);
pub(crate) static VERIFY_DIFF: AtomicU64 = AtomicU64::new(0);
pub(crate) static VERIFY_SKIPPED: AtomicU64 = AtomicU64::new(0);
pub(crate) static VERIFY_LIMITED: AtomicU64 = AtomicU64::new(0);
static VERIFY_PRINTED: AtomicU64 = AtomicU64::new(0);
pub(crate) static LOAD_NS: AtomicU64 = AtomicU64::new(0);
/// Time in Jit::tc_try (under the lock), loads and refusals.
pub(crate) static LOCKED_NS: AtomicU64 = AtomicU64::new(0);
/// ... by part (`VMMATE_X86_TC_STATS`): the record parsed, the checks, the rebuild, the
/// publication.
static LAP_NS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// A stopwatch for [`LAP_NS`] (only with statistics on).
pub(crate) struct Lap(Option<std::time::Instant>);

impl Lap {
    pub fn new() -> Self {
        Lap(stats_on().then(std::time::Instant::now))
    }
    /// The whole of it into [`LOCKED_NS`].
    pub fn total(&mut self) {
        if let Some(t) = self.0 {
            LOCKED_NS.fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
        }
    }

    pub fn at(&mut self, part: usize) {
        if let Some(t) = self.0 {
            let now = std::time::Instant::now();
            LAP_NS[part].fetch_add((now - t).as_nanos() as u64, Relaxed);
            self.0 = Some(now);
        }
    }
}

pub(crate) fn refuse(r: Refuse) {
    REFUSED[r as usize].fetch_add(1, Relaxed);
}

/// A host relocation resolved for this process: (byte offset, what it stands for, value, the
/// interpreter-helper instruction made for it).
pub(crate) type Resolved = (u32, translate::HostRel, u64, Option<Box<super::HInst>>);

/// A cached block found for a missed rip, its guest bytes and pages checked outside the lock.
pub(crate) struct Ticket {
    pub rip: u64,
    /// the file and entry it is in; None: a staged record ([`super::ahead`], always in `rec`)
    pub file: Option<(std::sync::Arc<tcfile::File>, usize)>,
    /// its record as copied and verified then ([`precheck`]; None: read it under the lock)
    pub rec: Option<tcfile::Record>,
}

/// Under the JIT lock: is a cached block worth checking for `rip` (its image has a file
/// holding the rva, or its file has not been looked for)? No file I/O.
pub(crate) fn wants(rip: u64) -> bool {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = g.get_or_insert_with(State::default);
    let Some(im) = st.images.of(rip) else {
        return false;
    };
    if im.rebased {
        return false;
    }
    let rva = (rip - im.id.base) as u32;
    // this base's base-bound file, then the shared one
    [im.bfid, im.fid]
        .iter()
        .any(|fid| match st.files.get(&fid.base) {
            Some(FileState::Loaded(f)) if f.id == *fid => {
                f.find(rva).is_some() && !st.elsewhere.contains(&(fid.base, rva))
            }
            Some(FileState::Missing(id)) if id == fid => false,
            _ => true,
        })
        || super::ahead::has(rip)
}

/// Format-7 files opened, of them mapped, and their bytes; files read whole (format 6, or
/// format 7 not mapped); records refused for their tag ([`record_of`]).
pub(crate) static OPENED: AtomicU64 = AtomicU64::new(0);
pub(crate) static MAPPED: AtomicU64 = AtomicU64::new(0);
pub(crate) static MAPPED_BYTES: AtomicU64 = AtomicU64::new(0);
pub(crate) static READ_WHOLE: AtomicU64 = AtomicU64::new(0);
pub(crate) static RECORD_MAC_REFUSED: AtomicU64 = AtomicU64::new(0);

/// `im`'s file in this process's format: format 7 opened (mapped when faults in copies are
/// recovered), format 6 read whole and verified. None (counted when its MAC fails) when there
/// is no valid file.
fn open_file(
    dir: &std::path::Path,
    key: &[u8; 16],
    secret: &[u8; 32],
    id: &ImageId,
) -> Option<tcfile::File> {
    let path = dir.join(id.file_name());
    if format() == tcfile::V7 {
        match tcfile::File::open7(&path, key, id, secret, super::fault::copies_recover()) {
            Ok(f) => {
                OPENED.fetch_add(1, Relaxed);
                if f.mapped() {
                    MAPPED.fetch_add(1, Relaxed);
                    MAPPED_BYTES.fetch_add(f.size() as u64, Relaxed);
                } else {
                    READ_WHOLE.fetch_add(1, Relaxed);
                }
                Some(f)
            }
            Err(tcfile::OpenErr::Mac) => {
                MAC_REFUSED.fetch_add(1, Relaxed);
                None
            }
            Err(_) => None,
        }
    } else {
        let f = tcfile::read_private(&path)
            .and_then(|d| unsealed(secret, d))
            .and_then(|d| tcfile::File::parse(d, key, id));
        if f.is_some() {
            READ_WHOLE.fetch_add(1, Relaxed);
        }
        f
    }
}

/// The file `fid` (an image's shared or base-bound file): from memory, else (`io`) opened now
/// (never under the JIT lock).
fn file_of(fid: &ImageId, io: bool) -> Option<std::sync::Arc<tcfile::File>> {
    {
        let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let st = g.get_or_insert_with(State::default);
        match st.files.get(&fid.base) {
            Some(FileState::Loaded(f)) if f.id == *fid => return Some(f.clone()),
            Some(FileState::Missing(id)) if id == fid => return None,
            _ if !io => return None,
            _ => {}
        }
    }
    // (STATE is not held during the open: translations record under it)
    let key = KEY.get()?;
    let secret = secret()?;
    let f = root()
        .and_then(|r| tcfile::key_dir(&r, key))
        .and_then(|d| open_file(&d, key, secret, fid))
        .map(std::sync::Arc::new);
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = g.get_or_insert_with(State::default);
    match &f {
        Some(f) => {
            st.files.insert(fid.base, FileState::Loaded(f.clone()));
        }
        None => {
            st.files.insert(fid.base, FileState::Missing(*fid));
        }
    }
    f
}

/// Block `k` of `file` copied out and verified; a record refused (its tag, a damaged entry, a
/// truncated mapping) is counted and its rva recorded again ([`State::bad`]).
pub(crate) fn record_of(file: &tcfile::File, k: usize) -> Option<tcfile::Record> {
    match file.record(k) {
        Ok(r) => Some(r),
        Err(e) => {
            if e == tcfile::RecErr::Mac {
                RECORD_MAC_REFUSED.fetch_add(1, Relaxed);
            }
            refuse(Refuse::Record);
            if let Some(rva) = file.entry_rva(k) {
                mark_bad(file.id.base, rva);
            }
            None
        }
    }
}

/// The record `rec`, validated, as read for the block at `rip` (its image's base is
/// `rip - rva`: a position-independent record moves there, x86-tso-cache.md); a malformed one
/// (that verified: written so by an emulator) is refused and recorded again. A record bound
/// to another base is refused (Image) and kept: it serves processes that load the image there.
pub(crate) fn view_of<'a>(
    file: &tcfile::File,
    rec: &'a tcfile::Record,
    rip: u64,
) -> Option<tcfile::BlockView<'a>> {
    let Some(v) = rec.view(super::NSTUBS as u8) else {
        refuse(Refuse::Record);
        mark_bad(file.id.base, rec.rva);
        return None;
    };
    let base = rip.wrapping_sub(rec.rva as u64);
    let moved = v.bound == 0;
    match v.at(base) {
        Some(v) => {
            if moved {
                LOADED_PIC.fetch_add(1, Relaxed);
            }
            Some(v)
        }
        None => {
            refuse(Refuse::Image);
            let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
            g.get_or_insert_with(State::default)
                .elsewhere
                .insert((file.id.base, rec.rva));
            None
        }
    }
}

/// Position-independent records read ([`view_of`]).
pub(crate) static LOADED_PIC: AtomicU64 = AtomicU64::new(0);

/// A record of `file` at `rva` was refused for its bytes (another base's relocated address,
/// patched code): a shared one makes this base record its own, base-bound ([`State::rebound`]);
/// a base-bound one is recorded again and replaced (the newest valid record is kept).
pub(crate) fn refused_bytes(file: &tcfile::File, rva: u32) {
    refuse(Refuse::Bytes);
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = g.get_or_insert_with(State::default);
    if shared_file(&file.id) {
        st.rebound.insert((file.id.base, rva));
    } else {
        st.bad.insert((file.id.base, rva));
    }
}

fn mark_bad(base: u64, rva: u32) {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    g.get_or_insert_with(State::default).bad.insert((base, rva));
}

/// Every page `v` read execute-verified, and (`native`, under the lock) none native code.
fn pages_ok(v: &tcfile::BlockView, native: Option<&dyn Fn(u64) -> bool>) -> bool {
    let mut last = u64::MAX;
    for (a, b) in v.runs() {
        let Some(end) = a.checked_add(b.len() as u64 - 1) else {
            return false;
        };
        for pg in (a >> 12)..=(end >> 12) {
            if pg == last {
                continue;
            }
            last = pg;
            if !super::exec::verified(pg << 12) || native.is_some_and(|f| f(pg << 12)) {
                return false;
            }
        }
    }
    true
}

/// Ask about every page `v` reads that is not verified yet (a guest thread, outside the
/// translation lock): true when each may run, remembered as [`super::exec::verify`] and a guest
/// miss do (an unknown but readable page too, as `verify_page`); false at the first that may
/// not. Raises nothing: the guest has not reached those pages (a staged block read them ahead,
/// [`super::ahead`]).
fn verify_pages(v: &tcfile::BlockView) -> bool {
    use super::exec;
    let mut last = u64::MAX;
    for (a, b) in v.runs() {
        let Some(end) = a.checked_add(b.len() as u64 - 1) else {
            return false;
        };
        for pg in (a >> 12)..=(end >> 12) {
            if pg == last || exec::verified(pg << 12) {
                last = pg;
                continue;
            }
            last = pg;
            match exec::verify(pg << 12) {
                exec::OK => {}
                exec::UNKNOWN if super::code_readable(pg << 12) => exec::allow(pg << 12),
                _ => return false,
            }
        }
    }
    true
}

/// Are the guest bytes `v` read what memory holds now? (64 bytes per fault-safe copy; only
/// readable pages: `pages_ok` verified them, which a readable page precedes.)
pub(crate) fn bytes_match(v: &tcfile::BlockView) -> bool {
    let mut c = [0u8; 64];
    for (a, b) in v.runs() {
        let mut done = 0usize;
        while done < b.len() {
            let n = (b.len() - done).min(64);
            let at = a + done as u64;
            if code_avail(at) < n.min(15)
                || !xcopy::copy(&mut c[..n], at)
                || c[..n] != b[done..done + n]
            {
                return false;
            }
            done += n;
        }
    }
    true
}

/// Outside the JIT lock, at a miss of `rip`: the cached block, its file opened if needed, its
/// record copied and verified, its pages verified and bytes equal to memory now.
pub(crate) fn precheck(rip: u64) -> Option<Ticket> {
    let t0 = std::time::Instant::now();
    let im = {
        let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
        g.get_or_insert_with(State::default).images.of(rip)?
    };
    if im.rebased {
        return None;
    }
    let rva = (rip - im.id.base) as u32;
    // this base's base-bound record first, then the shared one
    let mut found = None;
    for fid in [im.bfid, im.fid] {
        let Some(file) = file_of(&fid, true) else {
            continue;
        };
        let Some(k) = file.find(rva) else {
            continue;
        };
        let rec = record_of(&file, k);
        let ok = match rec.as_ref().and_then(|r| view_of(&file, r, rip)) {
            None => false,
            Some(v) if !pages_ok(&v, None) => {
                refuse(Refuse::Pages);
                false
            }
            Some(v) if !bytes_match(&v) => {
                refused_bytes(&file, rva);
                false
            }
            Some(_) => true,
        };
        if ok {
            found = Some(Ticket {
                rip,
                file: Some((file, k)),
                rec,
            });
            break;
        }
    }
    if found.is_none() {
        found = staged_ticket(rip, true, true);
    }
    LOAD_NS.fetch_add(t0.elapsed().as_nanos() as u64, Relaxed);
    found
}

/// A staged record for `rip` ([`super::ahead`]) as a ticket; `check` (outside the lock): its
/// pages verified and its bytes equal to memory now (a record whose bytes differ is dropped).
/// `ask` (a guest thread at its miss): pages not verified yet are asked about as the guest
/// would ask at its own miss there, without a fault ([`verify_pages`]); a record with a page
/// that may not run is dropped. Without `ask` (the worker, which must not call into Wine) the
/// record waits for its pages.
pub(crate) fn staged_ticket(rip: u64, check: bool, ask: bool) -> Option<Ticket> {
    let (rva, buf) = super::ahead::get(rip)?;
    let rec = tcfile::Record::owned(rva, buf);
    if check {
        let v = staged_view(&rec, rip)?;
        if !pages_ok(&v, None) {
            if !ask {
                return None;
            }
            if !verify_pages(&v) {
                super::ahead::refused(rip);
                return None;
            }
            if !pages_ok(&v, None) {
                return None;
            }
        }
        if !bytes_match(&v) {
            super::ahead::refused(rip);
            return None;
        }
    }
    Some(Ticket {
        rip,
        file: None,
        rec: Some(rec),
    })
}

/// A staged record as read for the block at `rip` (None, and the record dropped, when it does
/// not parse or is not for this image base).
pub(crate) fn staged_view(rec: &tcfile::Record, rip: u64) -> Option<tcfile::BlockView<'_>> {
    let v = rec
        .view(super::NSTUBS as u8)
        .and_then(|v| v.at(rip.wrapping_sub(rec.rva as u64)));
    if v.is_none() {
        super::ahead::refused(rip);
    }
    v
}

/// Under the JIT lock, without file I/O: a ticket for `rip` when its image's file is open and
/// holds it (record, pages and bytes not checked: the caller does it all under the lock).
pub(crate) fn ticket_locked(rip: u64) -> Option<Ticket> {
    let im = {
        let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
        g.get_or_insert_with(State::default).images.of(rip)?
    };
    if im.rebased {
        return None;
    }
    let rva = (rip - im.id.base) as u32;
    // this base's base-bound record first, then the shared one
    [im.bfid, im.fid]
        .iter()
        .find_map(|fid| {
            let file = file_of(fid, false)?;
            let k = file.find(rva)?;
            Some(Ticket {
                rip,
                file: Some((file, k)),
                rec: None,
            })
        })
        .or_else(|| staged_ticket(rip, false, false))
}

/// The image of `rip` when the cache has looked for its files and found neither (a
/// first launch of it, [`super::ahead::note_miss`]).
pub(crate) fn unfiled_image(rip: u64) -> Option<Image> {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = g.get_or_insert_with(State::default);
    let im = st.images.of(rip)?;
    let missing = |fid: &ImageId| matches!(st.files.get(&fid.base), Some(FileState::Missing(id)) if id == fid);
    (!im.rebased && missing(&im.bfid) && missing(&im.fid)).then_some(im)
}

/// The image containing `a` (tests; STAGE-MISS's choice of path).
pub(crate) fn image_at(a: u64) -> Option<Image> {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    g.get_or_insert_with(State::default).images.of(a)
}

/// Is `im` still the image at its base?
pub(crate) fn same_image(im: &Image) -> bool {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = g.get_or_insert_with(State::default);
    st.images
        .of(im.id.base)
        .is_some_and(|i| i.id == im.id && i.fid == im.fid)
}

/// Under the JIT lock: the checks of a cached block that read the translation cache's own
/// state (image, digests, HeapT0, native pages, verified pages), and its relocations
/// resolved. `bytes`: check the guest bytes too (a ticket from [`ticket_locked`]).
pub(crate) fn check_locked(
    jit: &mut Jit,
    rip: u64,
    v: &tcfile::BlockView,
    bytes: bool,
) -> Result<Vec<Resolved>, Refuse> {
    if super::deferred::pending() || super::bind_pending() {
        return Err(Refuse::Pending);
    }
    if v.heap != heap_layout() {
        return Err(Refuse::Digest);
    }
    if v.heap != 0 {
        // HeapT0's data-area slots (class table, span map, generation words), or the x64 heap
        // binding's, are filled lazily: a loaded block may be the process's first user of them
        if super::native::HEAP_T0.get().is_some() {
            jit.heap_slots();
        } else if !jit.x64_heap_slots() {
            return Err(Refuse::Digest);
        }
    }
    {
        let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let st = g.get_or_insert_with(State::default);
        let im = st.images.of(rip).ok_or(Refuse::Image)?;
        if im.rebased || im.id.base + v.rva as u64 != rip {
            return Err(Refuse::Image);
        }
        // a position-independent record's guest addresses, moved here, stay in this image
        // (the record said so when it was saved: anything else is a damaged record)
        if v.bound == 0 && v.grelocs().next().is_some() {
            let code: Vec<u32> = v.code().collect();
            for w in v.grelocs() {
                let a =
                    super::a64::mov_imm_fixed48_value(&code, w as usize).ok_or(Refuse::Record)?;
                let g = v.g(a);
                if a < tcfile::CANON || g < im.id.base || g > im.end {
                    return Err(Refuse::Record);
                }
            }
        }
        for (id, d) in v.digests() {
            let i2 = st
                .images
                .of(id.base)
                .filter(|i| i.id == id && !i.rebased)
                .ok_or(Refuse::Image)?;
            if st.digest(jit, &i2) != d {
                return Err(Refuse::Digest);
            }
        }
    }
    {
        let native = jit.native.as_deref();
        let f = |a: u64| native.is_some_and(|n| n(a));
        if !pages_ok(v, Some(&f)) {
            return Err(Refuse::Pages);
        }
        // its direct ARM64EC targets still native code
        if !v.ec().all(f) {
            return Err(Refuse::Pages);
        }
    }
    if bytes && !bytes_match(v) {
        return Err(Refuse::Bytes);
    }
    let mut out = Vec::new();
    for (off, kind, a) in v.hrelocs() {
        use tcfile::rel;
        use translate::HostRel as H;
        let nb = || jit.native_at(a).ok_or(Refuse::Reloc);
        let r = match kind {
            rel::HINST => {
                let n = code_avail(a);
                let mut b = [0u8; 16];
                if n == 0 || !xcopy::copy(&mut b[..n], a) {
                    return Err(Refuse::Reloc);
                }
                let inst = crate::decode::decode_mode(&b[..n], a, jit.cfg.bits32)
                    .map_err(|_| Refuse::Reloc)?;
                let h = Box::new(super::HInst { addr: a, inst });
                let p = &*h as *const super::HInst as u64;
                (off, H::HInst(a), p, Some(h))
            }
            rel::NATIVE_FN => {
                let f = nb()?.f.ok_or(Refuse::Reloc)?;
                (off, H::NativeFn(a), f as usize as u64, None)
            }
            rel::NATIVE_AUX => {
                let aux = nb()?.aux;
                if aux == 0 {
                    return Err(Refuse::Reloc);
                }
                (off, H::NativeAux(a), aux, None)
            }
            rel::NATIVE_CTX => (off, H::NativeCtx(a), nb()?.ctx, None),
            rel::BODY_SLOT => (off, H::BodySlot(a), jit.body_slot(a), None),
            rel::SYSCALL_EC => {
                let ec = jit.syscall_stub_target(a).ok_or(Refuse::Reloc)?;
                (off, H::SyscallEc(a), ec, None)
            }
            // (its slot at publish: Jit::t2f_resolve)
            rel::T2_COUNT if a == rip && off as usize == super::tier2::func::AT => {
                (off, H::T2Count(a), 0, None)
            }
            rel::T2_COUNT => return Err(Refuse::Reloc),
            _ => return Err(Refuse::Record),
        };
        out.push(r);
    }
    Ok(out)
}

/// The cached block `v` as an unplaced translation with its host relocations applied (stub
/// branches by `stubs`, encoded when placed).
pub(crate) fn rebuild(
    v: &tcfile::BlockView,
    hrel: &[Resolved],
    stubs: &[usize; super::NSTUBS],
) -> translate::Out {
    let mut code: Vec<u32> = v.code().collect();
    // (inline caches start empty: whatever the record holds, parse checked the offsets)
    for (_, lit) in v.ics() {
        let k = lit as usize / 4;
        code[k] = super::ic::EMPTY as u32;
        code[k + 1] = (super::ic::EMPTY >> 32) as u32;
    }
    for (off, r, val, _) in hrel {
        if !matches!(r, translate::HostRel::T2Count(_)) {
            super::a64::set_mov_imm_fixed(&mut code, *off as usize / 4, *val);
        }
    }
    // the guest addresses at this image base (parse checked every sequence)
    for w in v.grelocs() {
        let w = w as usize;
        if let Some(a) = super::a64::mov_imm_fixed48_value(&code, w) {
            let moved = super::a64::set_mov_imm_fixed48(&mut code, w, v.g(a));
            debug_assert!(moved);
        }
    }
    // (a direct branch back to the entry: the one loop head a record shows, Config::align)
    let loop_head = (super::cache::back_target(&code) == Some(0)).then_some(0);
    #[cfg(feature = "test-hooks")]
    let fin = (code.len() * 4) as u32;
    let slots: Vec<(u32, u64, bool)> = v.slots().collect();
    // Reconstruct `(slot_off, bcond_off)` for `Config::bcond_exact` from the cached words.
    // Record only real conditional `B.cond` (`cond < 0xe`), never `B.AL` (0xe) or `B.NV` (0xf,
    // `Tr::split_tail`'s `lock_faultsplit` marker), matching `Tr::slot_bcond`.
    let mut bcond_slots = Vec::new();
    for &(s, _, call) in &slots {
        if !call {
            let s_usize = s as usize;
            let end_w = (s_usize / 4).min(code.len());
            for (idx, &w) in code[..end_w].iter().enumerate() {
                let bc = idx * 4;
                if w & 0xf < 0xe && super::a64::bcond_retarget(w, bc, s_usize, s_usize).is_some() {
                    bcond_slots.push((s, bc as u32));
                }
            }
        }
    }
    let mut ic_skips = Vec::new();
    for (slot, _) in v.ics() {
        let s_idx = slot as usize / 4;
        if let Some(&w) = code.get(s_idx)
            && (w & 0x7c00_0000) == 0x1400_0000
        {
            let imm = (((w & 0x03ff_ffff) << 6) as i32 >> 4) as i64;
            let stub = slot as i64 + imm;
            if stub >= 24 && (stub as usize) < code.len() * 4 {
                let stub = stub as usize;
                let chk = stub - 12;
                let go = stub - 20;
                let skip = stub - 24;
                if code[skip / 4] == super::a64::b_word(skip, chk)
                    && matches!(code[go / 4], 0xd63f_0140 | 0xd61f_0140)
                {
                    ic_skips.push((slot, skip as u32));
                }
            }
        }
    }
    translate::Out {
        code,
        #[cfg(feature = "test-hooks")]
        fin,
        ninsts: v.ninsts as usize,
        nhelpers: v.nhelpers as usize,
        flags_calls: false,
        guest_lo: v.guest_lo,
        guest_end: v.guest_end,
        bounds: v.bounds().collect(),
        // (blocks with state records are never cached: TIER3 stage 1)
        states: Vec::new(),
        other_records: false,
        deps: v.deps().collect(),
        body: v.body,
        hash: v.hash,
        // (cached blocks have their own after-protection check: tc::bytes_match)
        hashed: Vec::new(),
        relocs: v
            .relocs()
            .map(|(off, bl, id)| (off, bl, stubs[id as usize]))
            .collect(),
        hrelocs: hrel.iter().map(|(off, r, _, _)| (*off, *r)).collect(),
        slots,
        grelocs: (v.bound == 0).then(|| v.grelocs().collect()),
        tags: Vec::new(),
        // (no express links into or out of cached blocks: their express words stay NOPs, so
        // their exits close the zone on their own paths)
        zone_entry: None,
        zone_x: Vec::new(),
        bcond_slots,
        conts: v.conts().collect(),
        ics: v.ics().collect(),
        ic_skips,
        // (a cached record does not say whether its code branches back to its own entry: taken
        // as looping, so dropping it kicks the running threads)
        loops: true,
        pure_ret_leaf: false,
        loop_head,
        checked: false,
        region: false,
        unit: false,
        // (its big leaves were counted by the run that made it, not by this one)
        inl_big: Vec::new(),
        ic_inl_used: false,
        dead_check_end: 0,
    }
}

/// Verify mode: a cached block, rebuilt, waiting for the fresh translation of its rip.
pub(crate) struct VerifyCase {
    pub rip: u64,
    /// The cached translation was limited by a page not verified then.
    pub limited: bool,
    pub code: Vec<u32>,
    /// (offset, BL, stub id)
    pub relocs: Vec<(u32, bool, u8)>,
    pub hrel: Vec<Resolved>,
    pub out: translate::Out,
}

/// Verify mode: compare the fresh translation `fresh` (placed at `at`; `fresh_limited`: its
/// extent was limited by an unverified page) with the cached one.
pub(crate) fn compare(
    jit: &Jit,
    case: &VerifyCase,
    fresh: &translate::Out,
    at: usize,
    fresh_limited: bool,
) {
    let mut cached = case.code.clone();
    let stubs = jit.stubs.list();
    for &(off, bl, id) in &case.relocs {
        let from = at + off as usize;
        let to = stubs[id as usize];
        cached[off as usize / 4] = if bl {
            super::a64::bl_word(from, to)
        } else {
            super::a64::b_word(from, to)
        };
    }
    let c = &case.out;
    let mut why = Vec::new();
    if c.ninsts != fresh.ninsts || c.nhelpers != fresh.nhelpers {
        why.push(format!(
            "insts {}/{} vs {}/{}",
            c.ninsts, c.nhelpers, fresh.ninsts, fresh.nhelpers
        ));
    }
    if (c.guest_lo, c.guest_end) != (fresh.guest_lo, fresh.guest_end) {
        why.push(format!(
            "span {:#x}..{:#x} vs {:#x}..{:#x}",
            c.guest_lo, c.guest_end, fresh.guest_lo, fresh.guest_end
        ));
    }
    if c.bounds != fresh.bounds {
        why.push("bounds".into());
    }
    if c.deps != fresh.deps || c.body != fresh.body || c.hash != fresh.hash {
        why.push("deps/body/hash".into());
    }
    if c.ics != fresh.ics {
        why.push(format!("inline caches {:x?} vs {:x?}", c.ics, fresh.ics));
    }
    if c.ic_skips != fresh.ic_skips {
        why.push(format!(
            "inline cache skips {:x?} vs {:x?}",
            c.ic_skips, fresh.ic_skips
        ));
    }
    if c.conts != fresh.conts {
        why.push(format!(
            "call continuations {:x?} vs {:x?}",
            c.conts, fresh.conts
        ));
    }
    if c.slots != fresh.slots {
        // (pre-links patch these: a slot list must be exact)
        why.push(format!("slots {:x?} vs {:x?}", c.slots, fresh.slots));
    }
    if c.hrelocs != fresh.hrelocs {
        why.push(format!(
            "relocations {:x?} vs {:x?}",
            c.hrelocs, fresh.hrelocs
        ));
    }
    // host relocations: the interpreter-helper instructions are new heap objects in both,
    // compared by what they hold; every other value must be equal as encoded
    let mut skip = vec![false; cached.len().max(fresh.code.len())];
    for (off, r, _, h) in &case.hrel {
        if let (translate::HostRel::HInst(_), Some(h)) = (r, h) {
            let k = *off as usize / 4;
            let theirs = super::a64::mov_imm_fixed_value(&fresh.code, k);
            // SAFETY: the fresh translation's helper instruction, alive in the arena.
            let same = theirs.is_some_and(|p| unsafe {
                let f = &*(p as *const super::HInst);
                f.addr == h.addr && f.inst == h.inst
            });
            // (and the cached code points at the instruction made for it here)
            let ours = super::a64::mov_imm_fixed_value(&cached, k);
            if !same || ours != Some(&**h as *const super::HInst as u64) {
                why.push(format!("helper instruction at word {k}"));
            }
            for s in skip.iter_mut().skip(k).take(4) {
                *s = true;
            }
        }
    }
    // (a tier-2 function counter's words hold this process's slot, resolved at publish)
    for &(off, r) in &fresh.hrelocs {
        if matches!(r, translate::HostRel::T2Count(_)) {
            for s in skip.iter_mut().skip(off as usize / 4).take(6) {
                *s = true;
            }
        }
    }
    let words: Vec<usize> = (0..cached.len().max(fresh.code.len()))
        .filter(|&k| !skip[k] && cached.get(k) != fresh.code.get(k))
        .collect();
    if !words.is_empty() {
        let k = words[0];
        why.push(format!(
            "{} words differ, first {k}: {:#010x} vs {:#010x} (lengths {} vs {})",
            words.len(),
            cached.get(k).copied().unwrap_or(0),
            fresh.code.get(k).copied().unwrap_or(0),
            cached.len(),
            fresh.code.len()
        ));
    }
    VERIFIED.fetch_add(1, Relaxed);
    // a translation limited by a page not verified when it was made, where the fresh one
    // goes further: the cached instructions must be the fresh one's first ones (explained)
    // (each instruction once: a deferred run's second pass, out of line after the block's
    // instructions, repeats its addresses, x86-emulator.md 10.38)
    let firsts = |b: &[(u32, u64)]| {
        let mut seen = std::collections::HashSet::new();
        b.iter()
            .map(|x| x.1)
            .filter(|g| seen.insert(*g))
            .collect::<Vec<u64>>()
    };
    let cb = firsts(&c.bounds);
    let fb = firsts(&fresh.bounds);
    // Explained: one of the two was limited by a page not execute-verified when it was made
    // (or evicted from the lossy verified set since), and the shorter one's instructions,
    // but for a last jump the longer one threaded, are the longer one's first ones.
    // The common instructions' code may differ in flag handling (another block end, other
    // live-outs), but not in their host relocations: those must agree (kind and value) up to
    // where the shorter one's last common instruction starts.
    let (s, l) = if cb.len() <= fb.len() {
        (&cb, &fb)
    } else {
        (&fb, &cb)
    };
    let prefix = |n: usize| n <= l.len() && s[..n] == l[..n];
    let common = if prefix(s.len()) {
        Some(s.len())
    } else if !s.is_empty() && prefix(s.len() - 1) {
        Some(s.len() - 1)
    } else {
        None
    };
    if !why.is_empty()
        && (case.limited || fresh_limited)
        && s.len() != l.len()
        && let Some(n) = common
    {
        // (to the start of the first instruction after the common ones: their relocations
        // all checked)
        let upto = |b: &[(u32, u64)]| b.get(n).map_or(u32::MAX, |x| x.0);
        let (uc, uf) = (upto(&c.bounds), upto(&fresh.bounds));
        let not_hinst = |r: &translate::HostRel| !matches!(r, translate::HostRel::HInst(_));
        let rc: Vec<_> = case
            .hrel
            .iter()
            .filter(|h| h.0 < uc)
            .map(|h| (h.1, not_hinst(&h.1).then_some(h.2)))
            .collect();
        let rf: Vec<_> = fresh
            .hrelocs
            .iter()
            .filter(|h| h.0 < uf)
            .map(|h| {
                let v = super::a64::mov_imm_fixed_value(&fresh.code, h.0 as usize / 4);
                (h.1, not_hinst(&h.1).then_some(v.unwrap_or(0)))
            })
            .collect();
        if rc == rf {
            VERIFY_LIMITED.fetch_add(1, Relaxed);
            return;
        }
        why.push(format!(
            "relocations of the common instructions {rc:x?} vs {rf:x?}"
        ));
    }
    if !why.is_empty() {
        VERIFY_DIFF.fetch_add(1, Relaxed);
        if VERIFY_PRINTED.fetch_add(1, Relaxed) < 20 {
            // the cached block's last instruction: where the two part
            let last = cb.last().copied().unwrap_or(case.rip);
            let n = code_avail(last);
            let mut bytes = [0u8; 16];
            let tail = if n > 0 && xcopy::copy(&mut bytes[..n], last) {
                match crate::decode::decode_mode(&bytes[..n], last, jit.cfg.bits32) {
                    Ok(i) => format!(
                        "{:?} target {:#x} (exit {} native {} verified {})",
                        i.op,
                        i.target,
                        jit.is_exit(i.target),
                        jit.native_at(i.target).is_some(),
                        super::exec::verified(i.target)
                    ),
                    Err(_) => "undecodable".into(),
                }
            } else {
                "unreadable".into()
            };
            report(&format!(
                "vmmate-x86: tc verify block {:#x}: {}; cached ends at {last:#x}: {tail}; fresh continues {:x?}",
                case.rip,
                why.join("; "),
                &fb[cb.len().min(fb.len())..fb.len().min(cb.len() + 4)]
            ));
        }
    }
}

pub(crate) fn test_reset() {
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    EXITING.store(false, SeqCst);
    super::hotprof::reset();
}

pub(crate) fn test_file_rvas(path: &std::path::Path, cfg: &Config) -> Option<Vec<u32>> {
    let name = path.file_name()?.to_str()?.strip_suffix(".tc")?;
    let mut f = name.split('-');
    let mut hex = || u64::from_str_radix(f.next()?, 16).ok();
    let id = ImageId {
        stamp: hex()? as u32,
        size: hex()? as u32,
        checksum: hex()? as u32,
        base: hex()?,
    };
    let file = tcfile::File::open7(path, &codegen_key(cfg), &id, secret()?, false).ok()?;
    // every record's tag verifies (what a load checks)
    (0..file.len())
        .map(|k| file.record(k).ok().map(|_| file.rva(k)))
        .collect()
}

pub(crate) fn test_counts() -> (u64, [u64; 7], u64, u64) {
    (
        LOADED.load(Relaxed) + (LINK_LOADS.load(Relaxed) << 32),
        std::array::from_fn(|k| REFUSED[k].load(Relaxed)),
        VERIFIED.load(Relaxed),
        VERIFY_DIFF.load(Relaxed),
    )
}

/// The cache's directory inside a Wine prefix (the controller's environment):
/// `<prefix>/.vmmate-x86tc` (policy.rs `X86_TC_DIR`).
pub(crate) const ENV_DIR: &str = ".vmmate-x86tc";

/// The cache root, read once: `VMMATE_X86_TC_DIR` (an operator's test root: the lane's tools,
/// the coverage gate) if set and absolute, else the environment's own `$WINEPREFIX/`[`ENV_DIR`]
/// (Wine's default prefix `~/.wine` without one). Per environment, so one sandbox never reads
/// code another wrote: the controller's sandbox grants only the environment itself
/// (x86-emulator.md 10.13). None (no cache) for a relative path.
pub(crate) fn root() -> Option<std::path::PathBuf> {
    static R: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    R.get_or_init(|| {
        use std::os::unix::fs::DirBuilderExt;
        let r: std::path::PathBuf = match test_root() {
            Some(d) => {
                // (a test root's parents are made here; a prefix is never created)
                if let Some(p) = d.parent() {
                    let _ = std::fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(p);
                }
                d
            }
            None => match std::env::var_os("WINEPREFIX") {
                Some(p) => std::path::Path::new(&p).join(ENV_DIR),
                None => std::path::Path::new(&std::env::var_os("HOME")?)
                    .join(".wine")
                    .join(ENV_DIR),
            },
        };
        r.is_absolute().then_some(r)
    })
    .clone()
}

/// The cap on the root's cache files: `VMMATE_X86_TC_CAP_MIB` (default 1 GiB).
fn cap() -> u64 {
    std::env::var("VMMATE_X86_TC_CAP_MIB")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(tcfile::DEFAULT_CAP, |m| m.saturating_mul(1 << 20))
}

/// The codegen key of this process's translations (set by the first Jit with the cache on).
pub(crate) static KEY: std::sync::OnceLock<[u8; 16]> = std::sync::OnceLock::new();

/// A Jit with `cfg` uses the cache: the process's codegen key is the first one's (a process
/// makes one shared Jit); false for a Jit whose configuration has another key (no cache).
pub(crate) fn init(cfg: &Config) -> bool {
    let k = codegen_key(cfg);
    // (the key covers `bits32`, so the mode, set before the key is visible, is this Jit's)
    *KEY.get_or_init(|| {
        let _ = ACTIVE.set(mode_for(cfg.bits32));
        k
    }) == k
}

/// What [`write_out`] did: files written, new blocks, bytes, the eviction, and the indexes (into
/// its `imgs`) of images whose file lock it did not get (`unlocked`) and of those it did not
/// try (`late`: the exit's deadline passed, or the exit began during a checkpoint); their
/// blocks are still to write.
struct WriteOut {
    files: usize,
    blocks: usize,
    bytes: usize,
    evicted: tcfile::Evicted,
    unlocked: Vec<usize>,
    late: Vec<usize>,
}

/// File-lock tries (10 ms apart) at a checkpoint: a busy file is tried again at the next one.
const LOCK_TRIES_CHECKPOINT: u32 = 100;

/// How [`write_out`] waits.
#[derive(Clone, Copy)]
enum Wait {
    /// A checkpoint: up to [`LOCK_TRIES_CHECKPOINT`] for each file's lock; it stops (files
    /// left `late`) once [`EXITING`] is set, so the exit gets [`CKPT`] soon.
    Checkpoint,
    /// The exit: a locked file is skipped (no wait) and tried again after the other files,
    /// until the deadline; no file is started past it. An app's processes often exit together
    /// and each may rewrite the same big file (VSCodium.exe's ~370 MiB: 0.15-1.3 s a write, and
    /// a sibling's checkpoint up to ~0.9 s): waiting 5 s per file for one another made app
    /// close hang, while dropping every file found locked lost ~260 k blocks per process
    /// after a first launch (tc-exit lane). Blocks left out are translated again.
    Exit(std::time::Instant),
}

/// The whole exit's bound ([`finish`]: the wait for a checkpoint, the state and every file):
/// `VMMATE_X86_TC_EXIT_MS`, default 1.5 s. It runs in the process's
/// termination with signals deferred, so it delays the exit itself.
fn exit_budget() -> std::time::Duration {
    let v = std::env::var("VMMATE_X86_TC_EXIT_MS");
    std::time::Duration::from_millis(
        v.ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(EXIT_BUDGET_MS),
    )
}
const EXIT_BUDGET_MS: u64 = 1500;

/// Set when [`finish`] begins (cleared only by [`test_reset`]): checkpoints stop.
static EXITING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Merge each image's recorded blocks in `imgs` into its file (and touch the files in `used`,
/// for the cap's LRU order); then enforce the cap. Only blocks the file (as it is under the
/// file's lock) lacks are added, so processes writing the same image one after another add
/// each block once. `bad`: records refused in this process (format 7: a new record for one of
/// them replaces the file's). `wait`: how long for a file's lock ([`Wait`]). Takes no lock but
/// each file's own.
fn write_out(
    key: &[u8; 16],
    imgs: &[&SaveImg],
    used: &[ImageId],
    bad: &HashSet<(u64, u32)>,
    wait: Wait,
) -> WriteOut {
    let mut w = WriteOut {
        files: 0,
        blocks: 0,
        bytes: 0,
        evicted: tcfile::Evicted::default(),
        unlocked: Vec::new(),
        late: Vec::new(),
    };
    let Some(secret) = secret() else {
        return w;
    };
    let root = root();
    let Some(dir) = root.as_deref().and_then(|r| tcfile::key_dir(r, key)) else {
        return w;
    };
    for id in used {
        tcfile::touch(&dir.join(id.file_name()));
    }
    let mut todo: Vec<usize> = (0..imgs.len())
        .filter(|&k| !imgs[k].recs.is_empty())
        .collect();
    // (the exit tries the files it found locked again, after the others, until its deadline)
    let mut first = true;
    while !todo.is_empty() {
        let mut locked = Vec::new();
        for k in std::mem::take(&mut todo) {
            let path = dir.join(imgs[k].id.file_name());
            let lock = match wait {
                Wait::Checkpoint if EXITING.load(SeqCst) => {
                    w.late.push(k);
                    continue;
                }
                Wait::Checkpoint => {
                    tcfile::lock_wait(&path, LOCK_TRIES_CHECKPOINT, &|| !EXITING.load(SeqCst))
                }
                Wait::Exit(deadline) if std::time::Instant::now() >= deadline => {
                    // never tried: late; tried and found locked before: locked
                    if first { &mut w.late } else { &mut locked }.push(k);
                    continue;
                }
                Wait::Exit(_) => tcfile::lock_now(&path),
            };
            let Some(_lock) = lock else {
                locked.push(k);
                continue;
            };
            if let Some((b, n)) = write_one(key, secret, &path, imgs[k], bad) {
                w.files += 1;
                w.blocks += n;
                w.bytes += b;
            }
        }
        first = false;
        match wait {
            Wait::Exit(deadline) if !locked.is_empty() => {
                let now = std::time::Instant::now();
                if now >= deadline {
                    w.unlocked = locked;
                    break;
                }
                std::thread::sleep((deadline - now).min(std::time::Duration::from_millis(5)));
                todo = locked;
            }
            _ => w.unlocked = locked,
        }
    }
    // the cap, enforced when writing
    if w.files > 0
        && let Some(r) = &root
    {
        w.evicted = tcfile::evict(r, &dir, cap());
    }
    w
}

// ---- appends (hygiene-3 lane) ----
//
// Format 7 used to rewrite an image's whole file to add blocks: each of an app's processes did
// that at its exit for the few blocks it alone had translated (VSCodium's 5-6 processes rewrote
// VSCodium.exe's 375 MiB file at every close, 1.6 GB written in a 72 s run). New blocks for a
// file that exists are appended to it as one segment ([`tcfile::append7`]); the file is rewritten
// whole (a compaction) only when it has [`tcfile::SEGS_COMPACT`] segments or a quarter of it is
// superseded records, when its index is damaged, or when it is missing.

/// Files given a segment, and files rewritten whole although they existed (compactions).
pub(crate) static APPENDS: AtomicU64 = AtomicU64::new(0);
pub(crate) static COMPACTIONS: AtomicU64 = AtomicU64::new(0);
/// Appends not made (the file changed under the copy opened, or the write failed): not
/// rewritten from that stale copy either.
pub(crate) static APPEND_SKIPPED: AtomicU64 = AtomicU64::new(0);

/// Merge `si`'s blocks into its file at `path` (its lock held): (bytes written, new blocks), or
/// None when nothing was written (no new block, or the write failed).
fn write_one(
    key: &[u8; 16],
    secret: &[u8; 32],
    path: &std::path::Path,
    si: &SaveImg,
    bad: &HashSet<(u64, u32)>,
) -> Option<(usize, usize)> {
    if format() == tcfile::V7 {
        // the file now on disk (another process's, or this one's last checkpoint); its
        // records go into the new file as they are, tags and all (never re-tagged)
        let old =
            match tcfile::File::open7(path, key, &si.id, secret, super::fault::copies_recover()) {
                Ok(f) => Some(f),
                Err(tcfile::OpenErr::Mac) => {
                    MAC_REFUSED.fetch_add(1, Relaxed);
                    None
                }
                Err(_) => None,
            };
        // new blocks: those the file lacks, and those whose record in it was refused
        let mut new: Vec<(u32, &[u8])> = si
            .recs
            .iter()
            .filter(|&&(rva, _, _)| {
                old.as_ref().is_none_or(|f| f.find(rva).is_none())
                    || bad.contains(&(si.id.base, rva))
            })
            .map(|&(rva, at, len)| (rva, &si.blob[at as usize..(at + len) as usize]))
            .collect();
        if new.is_empty() {
            return None;
        }
        // an existing file gets a segment; a missing one, or one due for compaction, is
        // written whole (old records copied with their tags, segments folded in)
        if let Some(f) = &old
            && !f.wants_compaction()
            && f.entries7().is_some()
        {
            match tcfile::append7(path, key, &si.id, secret, f, &mut new) {
                Ok(w) => {
                    APPENDS.fetch_add(1, Relaxed);
                    return Some((w.bytes, w.new));
                }
                // too big for a segment: a compaction may make room
                Err(tcfile::AppendErr::TooBig) => {}
                // the file changed under `old` (replaced, cut) or the write failed: a rewrite
                // from `old` would drop what is there now; these blocks are recorded again
                Err(_) => {
                    APPEND_SKIPPED.fetch_add(1, Relaxed);
                    return None;
                }
            }
        }
        let w = tcfile::write7(path, key, &si.id, secret, old.as_ref(), &mut new)?;
        if old.is_some() {
            COMPACTIONS.fetch_add(1, Relaxed);
        }
        return Some((w.bytes, w.new));
    }
    let old = tcfile::read_private(path)
        .and_then(|d| unsealed(secret, d))
        .and_then(|d| tcfile::File::parse(d, key, &si.id));
    let mut all: Vec<(u32, &[u8])> = Vec::new();
    if let Some(f) = &old {
        for k in 0..f.len() {
            all.push((f.rva(k), f.raw(k)));
        }
    }
    let had = all.len();
    let have: HashSet<u32> = all.iter().map(|b| b.0).collect();
    let mut new = 0;
    for &(rva, at, len) in &si.recs {
        if !have.contains(&rva) {
            all.push((rva, &si.blob[at as usize..(at + len) as usize]));
            new += 1;
        }
    }
    if new == 0 {
        return None;
    }
    let data = tcfile::build(key, &si.id, &mut all)?;
    let data = tcfile::seal(secret, data);
    tcfile::write_private(path, &data).then(|| (data.len(), all.len() - had))
}

// ---- checkpoints before exit ----
//
// The cache is written at a clean exit ([`finish`]). A process that is killed or crashes (a GUI
// app ended by its session, a hung installer) wrote nothing, and its next start was as cold as
// the first (x86-emulator.md 10.14: one program never got a file). A background thread writes
// what was recorded so far once recording has paused (no new block for
// `VMMATE_X86_TC_CHECKPOINT_S` seconds, default 2; 0 or anything but a number: no checkpoints),
// and at the latest every [`CHECKPOINT_MAX_S`] while blocks keep coming. Startup settles, then
// its blocks are on disk; the exit writes the rest. The thread blocks every signal (Wine's
// handlers expect a Wine thread) and touches nothing but the cache state.
//
// [`CKPT`] orders a checkpoint's write against the exit's: a checkpoint took its blocks out of
// the state, so an exit that ran meanwhile and let the process die would lose them. Each
// checkpoint resets the recording cap ([`MAX_SAVE_BYTES`] is per interval now) and rewrites the
// image files it touches whole; blocks whose write fails stay known and are not recorded again
// in this process (as at the exit).

/// Held by a checkpoint from taking the recorded blocks until they are written, and by
/// [`finish`] before it starts.
static CKPT: Mutex<()> = Mutex::new(());

/// A checkpoint at the latest this often (s) while blocks keep being recorded.
const CHECKPOINT_MAX_S: u64 = 60;

/// After the first checkpoint, later ones are at least this far apart (s), the spacing doubling
/// with each one up to [`CHECKPOINT_GAP_MAX_S`]. A checkpoint rewrites the image files it
/// touches whole (read, MAC check, merge, MAC, write): xul.dll's file was 165 MB. An app that
/// keeps translating a few new blocks at idle (a browser's content processes run new paths
/// all the time) paused for 2 s every few seconds and rewrote it each time: 2-3 % of a core
/// per Firefox content process at idle, and the disk writes (app-perf2 lane). Startup's blocks
/// still reach the disk at its first pause; later ones within the spacing, or at exit.
const CHECKPOINT_GAP_S: u64 = 30;
const CHECKPOINT_GAP_MAX_S: u64 = 960;

/// Bytes recorded since the last checkpoint (`State::save_bytes`, readable without the lock).
/// From half of [`MAX_SAVE_BYTES`] a checkpoint ignores the spacing: recording stops at the cap,
/// and those blocks would otherwise never be saved, not even at exit.
static PENDING_BYTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Least seconds between the last checkpoint and the next, after `done` checkpoints.
fn checkpoint_gap(done: u32) -> u64 {
    match done {
        0 => 0,
        n => (CHECKPOINT_GAP_S << (n - 1).min(16)).min(CHECKPOINT_GAP_MAX_S),
    }
}

/// Idle seconds before a checkpoint (None: off).
fn checkpoint_idle() -> Option<u64> {
    match std::env::var("VMMATE_X86_TC_CHECKPOINT_S") {
        Ok(v) => v.parse::<u64>().ok().filter(|&s| s > 0),
        Err(_) => Some(2),
    }
}

/// Start the checkpoint thread once (from [`record`], the first block recorded).
fn start_checkpoints() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let Some(idle) = checkpoint_idle() else {
            return;
        };
        // SAFETY: plain libc signal-mask calls on this thread; the new thread inherits the
        // all-blocked mask, this one gets its own back.
        unsafe {
            let mut all: libc::sigset_t = std::mem::zeroed();
            let mut old: libc::sigset_t = std::mem::zeroed();
            libc::sigfillset(&mut all);
            libc::pthread_sigmask(libc::SIG_BLOCK, &all, &mut old);
            let _ = std::thread::Builder::new()
                .name("vmmate-x86-tc".into())
                .stack_size(256 << 10)
                .spawn(move || checkpoint_loop(idle));
            libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
        }
    });
}

fn checkpoint_loop(idle: u64) {
    let mut seen = RECORDED.load(Relaxed);
    let mut written = 0u64;
    let mut last = std::time::Instant::now();
    let mut done = 0u32;
    let mut last_write = std::time::Instant::now();
    // blocks are left for later (deferred, or their file was locked)
    let mut waiting = false;
    loop {
        std::thread::sleep(std::time::Duration::from_secs(idle));
        let now = RECORDED.load(Relaxed);
        if now == written {
            // nothing new: the interval counts from the next block
            last = std::time::Instant::now();
        }
        let due = last.elapsed().as_secs() >= CHECKPOINT_MAX_S;
        if now != seen && !due {
            seen = now; // still recording: wait for a pause
            continue;
        }
        seen = now;
        let full = PENDING_BYTES.load(Relaxed) >= MAX_SAVE_BYTES / 2;
        // (blocks left for later are tried again after the spacing, at least CHECKPOINT_GAP_S:
        // no stat per tick while only deferred blocks wait)
        let gap = if waiting {
            checkpoint_gap(done).max(CHECKPOINT_GAP_S)
        } else {
            checkpoint_gap(done)
        };
        if (now != written || waiting) && (last_write.elapsed().as_secs() >= gap || full) {
            match checkpoint(full) {
                Ckpt::Busy => {}
                Ckpt::Done { wrote, left } => {
                    written = now;
                    waiting = left > 0;
                    if wrote {
                        done = done.saturating_add(1);
                    }
                    last = std::time::Instant::now();
                    last_write = last;
                }
            }
        }
    }
}

// ---- deferral of small deltas ----
//
// A checkpoint rewrites an image's file whole (format 7 merges old and new records into a new
// file), and each of an app's processes checkpoints by itself. VSCodium.exe's file is ~370 MiB:
// its 5-6 processes rewrote it for a few hundred new blocks at every checkpoint (14 rewrites,
// 5 GB written and 6 s of CPU in 90 s of a later start: the idle lane).
// So a checkpoint leaves an image's new blocks for later while they are under 1/8 of its file,
// within two bounds: the deferred blocks of the whole process stay under [`DEFER_MAX_BYTES`]
// (they are heap memory), and none waits longer than [`DEFER_MAX_AGE_S`] (a process that is
// always killed, an Electron child, still gets its blocks out). Files up to [`SMALL_FILE`],
// missing files, files a delta would push past [`tcfile::MAX_FILE`] and a near-full recording
// cap are written at once. The exit writes everything.

/// Below this file size a rewrite is cheap whatever it adds.
const SMALL_FILE: u64 = 4 << 20;
/// A delta waits while it is under 1/`DELTA_RATIO` of its file.
const DELTA_RATIO: u64 = 8;
/// At most this much of a process's recorded blocks waits (heap memory).
const DEFER_MAX_BYTES: u64 = 24 << 20;
/// No block waits longer than this (s). Long on purpose: when it ends, each of an app's processes rewrites
/// the image's whole file for its few deferred blocks (at 120 s that was 6-7 rewrites of VSCodium.exe's 375 MiB, 2.6 GB
/// and +0.9 % of a core over 60-180 s of a later start); a process killed sooner loses only what it would translate
/// again in well under a second.
const DEFER_MAX_AGE_S: u64 = 900;

/// The deferral's parameters (tests shrink them: [`set_defer_params`]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct DeferParams {
    pub small_file: u64,
    pub ratio: u64,
    pub max_bytes: u64,
    pub max_age_s: u64,
}

static DEFER_PARAMS: Mutex<DeferParams> = Mutex::new(DeferParams {
    small_file: SMALL_FILE,
    ratio: DELTA_RATIO,
    max_bytes: DEFER_MAX_BYTES,
    max_age_s: DEFER_MAX_AGE_S,
});

/// Test hook: the deferral's parameters.
pub(crate) fn set_defer_params(k: DeferParams) {
    *DEFER_PARAMS.lock().unwrap_or_else(|e| e.into_inner()) = k;
}

/// One image's pending blocks at a checkpoint: their bytes, its file's size (0: none), and
/// how long they have waited (s; None: never deferred).
#[derive(Clone, Copy, Debug)]
struct Pending {
    bytes: u64,
    file_len: u64,
    waited_s: Option<u64>,
}

/// Which images a checkpoint leaves for later (true) and which it writes. None when `full`
/// (the recording cap is near); else small deltas to big files that have not waited too long,
/// smallest first, up to the process's bound.
fn plan_deferrals(p: &[Pending], full: bool, k: DeferParams) -> Vec<bool> {
    let mut out = vec![false; p.len()];
    if full {
        return out;
    }
    let mut eligible: Vec<usize> = (0..p.len())
        .filter(|&i| {
            let x = p[i];
            x.file_len > k.small_file
                && x.bytes.saturating_mul(k.ratio) < x.file_len
                && x.file_len.saturating_add(x.bytes) < tcfile::MAX_FILE
                && x.waited_s.is_none_or(|w| w < k.max_age_s)
        })
        .collect();
    eligible.sort_by_key(|&i| p[i].bytes);
    let mut kept = 0u64;
    for i in eligible {
        if kept.saturating_add(p[i].bytes) > k.max_bytes {
            break;
        }
        kept += p[i].bytes;
        out[i] = true;
    }
    out
}

/// `VMMATE_X86_TC_DELTA=0`: checkpoints write every image as before (A/B).
fn deltas_deferred() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_X86_TC_DELTA").as_deref() != Ok("0"))
}

/// What a checkpoint did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ckpt {
    /// The state or the exit was busy: tried again at the next tick.
    Busy,
    /// Done: whether it wrote a file, and how many blocks are still pending (deferred, or
    /// their file was locked).
    Done { wrote: bool, left: usize },
}

/// Put blocks that were taken for a write but not written (their file was locked) back.
fn requeue(st: &mut State, si: SaveImg) {
    st.save_bytes += si.blob.len();
    match st.save.get_mut(&si.id.base) {
        Some(cur) if cur.id == si.id => cur.absorb(si),
        Some(_) => st.retired.push(si),
        None => {
            st.save.insert(si.id.base, si);
        }
    }
}

/// [`requeue`], unless [`finish`] has taken the state (then nobody would write them again):
/// the blocks dropped (0 when requeued).
fn requeue_unless_finished(st: &mut State, si: SaveImg) -> usize {
    if st.finished {
        si.recs.len()
    } else {
        requeue(st, si);
        0
    }
}

/// Blocks still pending in this process (deferred, requeued or retired).
fn pending_blocks() -> usize {
    let g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    g.as_ref().map_or(0, |st| {
        st.save.values().map(|si| si.recs.len()).sum::<usize>()
            + st.retired.iter().map(|si| si.recs.len()).sum::<usize>()
    })
}

/// True iff `si` belongs to a cold (unfiled) image, mirroring [`unfiled_image`]: not rebased and
/// both `im.bfid` and `im.fid` are `FileState::Missing` in `st.files`. Called under `STATE`
/// without cloning `si.recs`.
fn is_cold_for_hotprof(st: &State, si: &SaveImg) -> bool {
    if si.recs.is_empty() {
        return false;
    }
    let Some(im) = si.hot_im else {
        return false;
    };
    if im.rebased {
        return false;
    }
    let missing = |fid: &ImageId| matches!(st.files.get(&fid.base), Some(FileState::Missing(id)) if id == fid);
    missing(&im.bfid) && missing(&im.fid)
}

/// Build capped `hotprof` batches outside `STATE` from the moved-out `SaveImg`s and the cold flags
/// computed under `STATE`. Sorted deterministically by `(load_base, hot_seq)` so lowest bases win
/// the `MAX_IMAGES` cap and `retired`/`bfid`/`fid` entries for the same image keep first-translation
/// order.
fn build_hot_batches(imgs: &[SaveImg], cold: &[bool]) -> Vec<super::hotprof::Batch> {
    if cold.is_empty() {
        return Vec::new();
    }
    let mut picked: Vec<(u64, u64, ImageId, &SaveImg)> = imgs
        .iter()
        .zip(cold)
        .filter_map(|(si, &is_cold)| {
            if !is_cold {
                return None;
            }
            let im = si.hot_im?;
            Some((im.id.base, si.hot_seq, im.fid, si))
        })
        .collect();
    picked.sort_by_key(|&(base, seq, _, _)| (base, seq));
    picked
        .into_iter()
        .map(|(base, _, fid, si)| super::hotprof::Batch {
            base,
            fid,
            rvas: si
                .recs
                .iter()
                .take(super::hotprof::MAX_RVAS)
                .map(|&(rva, _, _)| rva)
                .collect(),
        })
        .collect()
}

/// Write the blocks recorded so far, except those [`plan_deferrals`] leaves for later; they
/// stay known (not recorded again), the exit writes only later ones. `full`: the recording
/// cap is near, write everything.
pub(crate) fn checkpoint(full: bool) -> Ckpt {
    let Some(key) = KEY.get() else {
        return Ckpt::Busy;
    };
    let Ok(_ckpt) = CKPT.try_lock() else {
        return Ckpt::Busy; // the exit is writing
    };
    if EXITING.load(SeqCst) {
        return Ckpt::Busy; // the exit writes (or has written) everything
    }
    let t0 = std::time::Instant::now();
    // never wait on a translating thread
    let try_state = || match STATE.try_lock() {
        Ok(g) => Some(g),
        Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    };
    // 1. what is pending (under the lock), 2. the files' sizes (outside it), 3. the plan
    let mut later: Vec<(u64, ImageId)> = Vec::new();
    if deltas_deferred()
        && let Some(dir) = root().as_deref().and_then(|r| tcfile::key_dir(r, key))
    {
        let pending: Vec<(ImageId, u64, Option<std::time::Instant>)> = {
            let Some(g) = try_state() else {
                return Ckpt::Busy;
            };
            let Some(st) = g.as_ref() else {
                return Ckpt::Busy;
            };
            st.save
                .values()
                .map(|si| (si.id, si.blob.len() as u64, si.deferred_at))
                .collect()
        };
        let p: Vec<Pending> = pending
            .iter()
            .map(|&(id, bytes, at)| Pending {
                bytes,
                file_len: std::fs::symlink_metadata(dir.join(id.file_name()))
                    .map_or(0, |m| m.len()),
                waited_s: at.map(|t| t.elapsed().as_secs()),
            })
            .collect();
        let k = *DEFER_PARAMS.lock().unwrap_or_else(|e| e.into_inner());
        for (i, d) in plan_deferrals(&p, full, k).into_iter().enumerate() {
            if d {
                later.push((pending[i].0.base, pending[i].0));
            }
        }
    }
    // 4. take what is written now (blocks recorded since step 1 go with their image)
    let (imgs, bad, deferred, hot_cold) = {
        let Some(mut g) = try_state() else {
            return Ckpt::Busy;
        };
        let Some(st) = g.as_mut() else {
            return Ckpt::Busy;
        };
        let mut save = std::mem::take(&mut st.save);
        let (mut kept, mut deferred) = (0usize, 0usize);
        for (base, id) in &later {
            let Some(mut si) = save.remove(base) else {
                continue;
            };
            if si.id != *id {
                save.insert(*base, si); // another image there since step 1: written
                continue;
            }
            kept += si.blob.len();
            deferred += 1;
            si.deferred_at.get_or_insert_with(std::time::Instant::now);
            st.save.insert(*base, si);
        }
        let retired = std::mem::take(&mut st.retired);
        st.save_bytes = kept;
        PENDING_BYTES.store(kept, Relaxed);
        let bad = st.bad.clone();
        for (base, si) in save.iter() {
            match st.known.get_mut(base) {
                Some((id, k)) if *id == si.id => k.extend(si.rvas.iter().copied()),
                _ => {
                    st.known.insert(*base, (si.id, si.rvas.clone()));
                }
            }
        }
        let mut imgs: Vec<SaveImg> = save.into_values().collect();
        imgs.extend(retired);
        let hot_cold: Vec<bool> = if super::hotprof::on() {
            imgs.iter().map(|si| is_cold_for_hotprof(st, si)).collect()
        } else {
            Vec::new()
        };
        (imgs, bad, deferred, hot_cold)
    };
    let hot_batches = build_hot_batches(&imgs, &hot_cold);
    let w = {
        let refs: Vec<&SaveImg> = imgs.iter().collect();
        write_out(key, &refs, &[], &bad, Wait::Checkpoint)
    };
    if !hot_batches.is_empty()
        && let (Some(r), Some(sec)) = (root(), secret())
    {
        super::hotprof::write_batches(&r, sec, &hot_batches, LOCK_TRIES_CHECKPOINT, &|| {
            !EXITING.load(SeqCst)
        });
    }
    // 5. blocks whose file was locked (or that the exit stopped) go back: the next checkpoint
    // or the exit writes them; dropped if the exit has taken the state already
    if !w.unlocked.is_empty() || !w.late.is_empty() {
        let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let st = g.get_or_insert_with(State::default);
        let mut dropped = 0;
        for (k, si) in imgs.into_iter().enumerate() {
            if w.unlocked.contains(&k) || w.late.contains(&k) {
                dropped += requeue_unless_finished(st, si);
            }
        }
        PENDING_BYTES.store(st.save_bytes, Relaxed);
        CKPT_DROPPED_BLOCKS.fetch_add(dropped as u64, Relaxed);
    }
    let left = pending_blocks();
    if w.files > 0 {
        CHECKPOINTS.fetch_add(1, Relaxed);
        CHECKPOINT_BLOCKS.fetch_add(w.blocks as u64, Relaxed);
    }
    CHECKPOINT_DEFERRED.fetch_add(deferred as u64, Relaxed);
    if stats_on() {
        report(&format!(
            "vmmate-x86: tc checkpoint: {} new blocks into {} files ({} KiB) in {} ms; {deferred} images ({left} blocks) left for later, {} files locked",
            w.blocks,
            w.files,
            w.bytes / 1024,
            t0.elapsed().as_millis(),
            w.unlocked.len()
        ));
    }
    Ckpt::Done {
        wrote: w.files > 0,
        left,
    }
}

/// A file's content if its MAC verifies under this environment's secret; a file that does
/// not is counted ([`MAC_REFUSED`]) and treated as missing (the next write replaces it).
fn unsealed(secret: &[u8; 32], raw: Vec<u8>) -> Option<Vec<u8>> {
    let r = tcfile::unseal(secret, raw);
    if r.is_none() {
        MAC_REFUSED.fetch_add(1, Relaxed);
    }
    r
}

/// Files refused because their MAC did not verify ([`unsealed`]).
pub(crate) static MAC_REFUSED: AtomicU64 = AtomicU64::new(0);

/// Checkpoints written, and the blocks they added ([`checkpoint`]; in the exit's statistics).
pub(crate) static CHECKPOINTS: AtomicU64 = AtomicU64::new(0);
pub(crate) static CHECKPOINT_BLOCKS: AtomicU64 = AtomicU64::new(0);
/// Images a checkpoint left for a later write ([`plan_deferrals`]; counted at each checkpoint).
pub(crate) static CHECKPOINT_DEFERRED: AtomicU64 = AtomicU64::new(0);
/// Images whose blocks the exit did not write: their file was locked ([`Wait::Exit`]).
pub(crate) static EXIT_LOCKED_OUT: AtomicU64 = AtomicU64::new(0);
/// ... the exit's deadline had passed ([`exit_budget`]).
pub(crate) static EXIT_LATE: AtomicU64 = AtomicU64::new(0);
/// Blocks of those images (dropped: translated again by a later run).
pub(crate) static EXIT_DROPPED_BLOCKS: AtomicU64 = AtomicU64::new(0);
/// Blocks a checkpoint did not write and could not put back: the exit had taken the state
/// while it ran ([`requeue_unless_finished`]).
pub(crate) static CKPT_DROPPED_BLOCKS: AtomicU64 = AtomicU64::new(0);

/// At process exit: merge each image's new blocks into its file.
pub fn finish() {
    if mode() == Mode::Off {
        return;
    }
    let Some(key) = KEY.get() else {
        return;
    };
    let t0 = std::time::Instant::now();
    // one bound for the whole exit: the wait for a running checkpoint, the state, every file
    let deadline = t0 + exit_budget();
    // a running checkpoint stops after its current file (its unwritten blocks go back into the
    // state, taken below) and no new one starts
    EXITING.store(true, SeqCst);
    super::ahead::stop();
    let wait_for = |what: &mut dyn FnMut() -> bool| loop {
        if what() {
            return true;
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep((deadline - now).min(std::time::Duration::from_millis(2)));
    };
    // (a checkpoint's holder never waits on a translating thread; past the deadline the exit
    // goes on: what that checkpoint cannot put back is dropped and counted)
    let mut _ckpt = None;
    wait_for(&mut || match CKPT.try_lock() {
        Ok(x) => {
            _ckpt = Some(x);
            true
        }
        Err(std::sync::TryLockError::Poisoned(e)) => {
            _ckpt = Some(e.into_inner());
            true
        }
        Err(std::sync::TryLockError::WouldBlock) => false,
    });
    // (a thread killed while recording must not hang the exit)
    let mut g = None;
    wait_for(&mut || match STATE.try_lock() {
        Ok(x) => {
            g = Some(x);
            true
        }
        Err(std::sync::TryLockError::Poisoned(e)) => {
            g = Some(e.into_inner());
            true
        }
        Err(std::sync::TryLockError::WouldBlock) => false,
    });
    let Some(mut g) = g else {
        eprintln!("vmmate-x86: tc: state busy at exit, nothing saved");
        return;
    };
    let Some(st) = g.as_mut() else {
        return;
    };
    let save = std::mem::take(&mut st.save);
    let retired = std::mem::take(&mut st.retired);
    let mut imgs: Vec<SaveImg> = save.into_values().collect();
    imgs.extend(retired);
    let hot_cold: Vec<bool> = if super::hotprof::on() {
        imgs.iter().map(|si| is_cold_for_hotprof(st, si)).collect()
    } else {
        Vec::new()
    };
    st.save_bytes = 0;
    st.finished = true;
    let bad = std::mem::take(&mut st.bad);
    // the files loads read: used now (the cap's LRU order)
    let used: Vec<ImageId> = st
        .files
        .values()
        .filter_map(|f| match f {
            FileState::Loaded(f) => Some(f.id),
            FileState::Missing(_) => None,
        })
        .collect();
    drop(g);
    let hot_batches = build_hot_batches(&imgs, &hot_cold);
    // (deferred blocks included; a file another process is writing is tried again after the
    // others, and none is started past the deadline: [`Wait::Exit`])
    let refs: Vec<&SaveImg> = imgs.iter().collect();
    let w = write_out(key, &refs, &used, &bad, Wait::Exit(deadline));
    if !hot_batches.is_empty()
        && let (Some(r), Some(sec)) = (root(), secret())
    {
        super::hotprof::write_batches(&r, sec, &hot_batches, 1, &|| {
            std::time::Instant::now() < deadline
        });
    }
    let (files, blocks, bytes, evicted) = (w.files, w.blocks, w.bytes, w.evicted);
    EXIT_LOCKED_OUT.fetch_add(w.unlocked.len() as u64, Relaxed);
    EXIT_LATE.fetch_add(w.late.len() as u64, Relaxed);
    let dropped: usize = w
        .unlocked
        .iter()
        .chain(&w.late)
        .map(|&k| refs[k].recs.len())
        .sum();
    EXIT_DROPPED_BLOCKS.fetch_add(dropped as u64, Relaxed);
    if stats_on() && loads_on() {
        let r: Vec<u64> = REFUSED.iter().map(|x| x.load(Relaxed)).collect();
        report(&format!(
            "vmmate-x86: tc load: loaded {} ({} as successors, {} pre-links) refused pending {} image {} pages {} bytes {} digest {} reloc {} record {}; checks outside the lock {} ms, under it {} ms (parse {} checks {} rebuild {} publish {}); verify: {} compared, {} differ, {} of another extent (limited by a page not verified), {} not compared (register-predicted call)",
            LOADED.load(Relaxed),
            GROUP_LOADED.load(Relaxed),
            PRELINKS.load(Relaxed),
            r[0],
            r[1],
            r[2],
            r[3],
            r[4],
            r[5],
            r[6],
            LOAD_NS.load(Relaxed) / 1_000_000,
            LOCKED_NS.load(Relaxed) / 1_000_000,
            LAP_NS[0].load(Relaxed) / 1_000_000,
            LAP_NS[1].load(Relaxed) / 1_000_000,
            LAP_NS[2].load(Relaxed) / 1_000_000,
            LAP_NS[3].load(Relaxed) / 1_000_000,
            VERIFIED.load(Relaxed),
            VERIFY_DIFF.load(Relaxed),
            VERIFY_LIMITED.load(Relaxed),
            VERIFY_SKIPPED.load(Relaxed)
        ));
    }
    if stats_on() && super::ahead::on() {
        report(&super::ahead::summary());
    }
    if stats_on() {
        let s = super::stage::summary();
        if !s.is_empty() {
            report(&s);
        }
    }
    if stats_on() {
        report(&super::ahead::guest_summary());
    }
    if stats_on()
        && let Some(line) = super::funcseed::stats_line()
    {
        report(&line);
    }
    if stats_on() {
        report(&format!(
            "vmmate-x86: tc save: recorded {} ({} position-independent; {} such loads) not saved {:?} (reads, smc, stub, image, images, limit, encode) -> {} new blocks into {} files ({} KiB) in {} ms; evicted {} files ({} KiB) and {} stale temporaries, {} KiB kept; {} checkpoints wrote {} blocks before ({} deferrals); exit dropped {} blocks ({} files locked, {} past the {} ms bound), checkpoints {} (exit overlap); {} files refused (MAC); {} appends ({} skipped), {} compactions; format {}: {} files opened, {} mapped ({} KiB), {} read whole, {} records refused (tag); hotprof: {} saved, {} loaded, {} refused",
            RECORDED.load(Relaxed),
            RECORDED_PIC.load(Relaxed),
            LOADED_PIC.load(Relaxed),
            NOT_SAVED
                .iter()
                .map(|x| x.load(Relaxed))
                .collect::<Vec<_>>(),
            blocks,
            files,
            bytes / 1024,
            t0.elapsed().as_millis(),
            evicted.files,
            evicted.bytes / 1024,
            evicted.tmps,
            evicted.kept / 1024,
            CHECKPOINTS.load(Relaxed),
            CHECKPOINT_BLOCKS.load(Relaxed),
            CHECKPOINT_DEFERRED.load(Relaxed),
            EXIT_DROPPED_BLOCKS.load(Relaxed),
            EXIT_LOCKED_OUT.load(Relaxed),
            EXIT_LATE.load(Relaxed),
            exit_budget().as_millis(),
            CKPT_DROPPED_BLOCKS.load(Relaxed),
            MAC_REFUSED.load(Relaxed),
            APPENDS.load(Relaxed),
            APPEND_SKIPPED.load(Relaxed),
            COMPACTIONS.load(Relaxed),
            format(),
            OPENED.load(Relaxed),
            MAPPED.load(Relaxed),
            MAPPED_BYTES.load(Relaxed) / 1024,
            READ_WHOLE.load(Relaxed),
            RECORD_MAC_REFUSED.load(Relaxed),
            super::hotprof::SAVED.load(Relaxed),
            super::hotprof::LOADED.load(Relaxed),
            super::hotprof::REFUSED.load(Relaxed)
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Linux: the build id is the test executable's NT_GNU_BUILD_ID as the file holds it (read
    /// here from /proc/self/exe's program headers), the same at every call.
    #[cfg(target_os = "linux")]
    #[test]
    fn build_id_is_the_elf_note() {
        let f = std::fs::read("/proc/self/exe").expect("read our executable");
        let u16_at = |o: usize| u16::from_le_bytes(f[o..o + 2].try_into().unwrap()) as usize;
        let u64_at = |o: usize| u64::from_le_bytes(f[o..o + 8].try_into().unwrap()) as usize;
        let (phoff, phentsize, phnum) = (u64_at(0x20), u16_at(0x36), u16_at(0x38));
        let mut from_file = None;
        for k in 0..phnum {
            let p = phoff + k * phentsize;
            if u32::from_le_bytes(f[p..p + 4].try_into().unwrap()) == libc::PT_NOTE {
                let (off, size, align) = (u64_at(p + 8), u64_at(p + 32), u64_at(p + 48));
                if let Some(id) = gnu_build_id(&f[off..off + size], align) {
                    from_file = Some(id.to_vec());
                }
            }
        }
        let id = build_id();
        assert_eq!(id, build_id());
        match from_file {
            Some(want) => {
                let n = want.len().min(16);
                assert_eq!(&id[..n], &want[..n]);
                assert!(want.len() >= 16 || id[n..].iter().all(|&b| b == 0));
            }
            // linked without --build-id: the executable segment's hash
            None => assert_eq!(id[15], 1),
        }
        assert_ne!(id, [0; 16]);
        // note areas of 4- and 8-aligned segments: one foreign note (its descriptor needs the
        // segment's padding), then the build id
        for align in [4usize, 8] {
            let mut notes = Vec::new();
            for (name, kind, desc) in [
                (&b"XYZ\0"[..], 3u32, &[9u8; 5][..]),
                (b"GNU\0", 3, &[7; 20]),
            ] {
                notes.extend((name.len() as u32).to_le_bytes());
                notes.extend((desc.len() as u32).to_le_bytes());
                notes.extend(kind.to_le_bytes());
                notes.extend(name);
                notes.resize(notes.len().next_multiple_of(align), 0);
                notes.extend(desc);
                notes.resize(notes.len().next_multiple_of(align), 0);
            }
            assert_eq!(gnu_build_id(&notes, align), Some(&[7u8; 20][..]), "{align}");
            assert_eq!(gnu_build_id(&notes[..notes.len() - 8], align), None);
        }
        assert_eq!(gnu_build_id(&[0xff; 16], 4), None);
        assert_eq!(gnu_build_id(&[0xff; 16], 3), None);
    }

    /// The first checkpoint comes at startup's pause; later ones 30, 60, 120 ... s apart, at
    /// most 16 min.
    #[test]
    fn checkpoint_spacing_grows() {
        let g: Vec<u64> = (0..9).map(checkpoint_gap).collect();
        assert_eq!(g, [0, 30, 60, 120, 240, 480, 960, 960, 960]);
        assert_eq!(checkpoint_gap(u32::MAX), CHECKPOINT_GAP_MAX_S);
    }

    /// A checkpoint writes new blocks to a missing or small file at once, to a big one only
    /// once they are an eighth of it, and everything when the recording cap is near.
    #[test]
    fn checkpoint_defers_small_deltas_to_big_files() {
        let mib = 1u64 << 20;
        let k = DeferParams {
            small_file: SMALL_FILE,
            ratio: DELTA_RATIO,
            max_bytes: DEFER_MAX_BYTES,
            max_age_s: DEFER_MAX_AGE_S,
        };
        let one = |bytes, file_len, full| {
            plan_deferrals(
                &[Pending {
                    bytes,
                    file_len,
                    waited_s: None,
                }],
                full,
                k,
            )[0]
        };
        // missing and small files: always written
        assert!(!one(1, 0, false));
        assert!(!one(1, SMALL_FILE, false));
        // a 370 MiB file (VSCodium.exe's): a few hundred blocks wait, an eighth goes
        assert!(one(mib, 370 * mib, false));
        assert!(!one(370 * mib / 8, 370 * mib, false));
        // the cap is near: written whatever the size
        assert!(!one(1, 370 * mib, true));
        // a file the delta would push past MAX_FILE: written (a later write could not add it)
        assert!(!one(mib, tcfile::MAX_FILE - mib / 2, false));
        // no overflow
        assert!(!one(u64::MAX, u64::MAX, false));
    }

    /// The process's deferred bytes stay under its bound (smallest deltas wait first), and a
    /// delta that has waited its time goes out.
    #[test]
    fn deferral_is_bounded_in_bytes_and_age() {
        let mib = 1u64 << 20;
        let k = DeferParams {
            small_file: SMALL_FILE,
            ratio: DELTA_RATIO,
            max_bytes: 24 * mib,
            max_age_s: 120,
        };
        let p = |bytes, waited_s| Pending {
            bytes,
            file_len: 370 * mib,
            waited_s,
        };
        // 10 + 12 MiB fit under 24 MiB; the 20 MiB one is written
        let v = [p(20 * mib, None), p(10 * mib, None), p(12 * mib, Some(5))];
        assert_eq!(plan_deferrals(&v, false, k), [false, true, true]);
        // waited 120 s: written; the others still wait
        let v = [p(mib, Some(120)), p(mib, Some(119)), p(mib, None)];
        assert_eq!(plan_deferrals(&v, false, k), [false, true, true]);
        // a bound of 0: nothing waits
        let z = DeferParams { max_bytes: 0, ..k };
        assert_eq!(plan_deferrals(&v, false, z), [false, false, false]);
    }

    /// Requeued blocks join the image's newer ones (offsets shifted); another image's go to
    /// the retired list; the earlier deferral time stays.
    #[test]
    fn requeue_merges_or_retires() {
        let id = ImageId {
            stamp: 1,
            size: 0x1000,
            checksum: 2,
            base: 0x1_8000_0000,
        };
        let other = ImageId { stamp: 3, ..id };
        let img = |id, rva: u32, bytes: &[u8], at| {
            let mut s = SaveImg::new(id, None, 0);
            s.blob.extend_from_slice(bytes);
            s.recs.push((rva, 0, bytes.len() as u32));
            s.rvas.insert(rva);
            s.deferred_at = at;
            s
        };
        let t0 = std::time::Instant::now();
        let mut st = State::default();
        st.save.insert(id.base, img(id, 0x20, b"new", None));
        requeue(&mut st, img(id, 0x10, b"old!", Some(t0)));
        let cur = &st.save[&id.base];
        assert_eq!(cur.blob, b"newold!");
        assert_eq!(cur.recs, [(0x20, 0, 3), (0x10, 3, 4)]);
        assert!(cur.rvas.contains(&0x10) && cur.rvas.contains(&0x20));
        assert_eq!(cur.deferred_at, Some(t0));
        assert_eq!(st.save_bytes, 4);
        // another image at the base now: retired, written by the next checkpoint or the exit
        requeue(&mut st, img(other, 0x30, b"x", None));
        assert_eq!(st.retired.len(), 1);
        assert_eq!(st.retired[0].id, other);
        // nothing there: inserted
        let mut st = State::default();
        requeue(&mut st, img(id, 0x10, b"y", None));
        assert_eq!(st.save[&id.base].recs, [(0x10, 0, 1)]);
        // once the exit has taken the state: dropped and counted, not put back
        assert_eq!(
            requeue_unless_finished(&mut st, img(id, 0x40, b"z", None)),
            0
        );
        assert_eq!(st.save[&id.base].recs.len(), 2);
        st.finished = true;
        assert_eq!(
            requeue_unless_finished(&mut st, img(id, 0x50, b"w", None)),
            1
        );
        assert_eq!(st.save[&id.base].recs.len(), 2);
        assert_eq!(st.save_bytes, 2);
    }

    #[test]
    fn digest_mixing_is_order_independent() {
        let a = mix(1, 0x10).wrapping_add(mix(1, 0x20));
        let b = mix(1, 0x20).wrapping_add(mix(1, 0x10));
        assert_eq!(a, b);
        assert_ne!(mix(1, 0x10), mix(2, 0x10));
    }

    #[test]
    fn secret_is_64_hex_digits() {
        use std::ffi::OsStr;
        let k = "00112233445566778899aabbccddeeff00112233445566778899AABBCCDDEEFF";
        let s = secret_from(Some(OsStr::new(k))).unwrap();
        assert_eq!(s[0], 0x00);
        assert_eq!(s[1], 0x11);
        assert_eq!(s[31], 0xff);
        assert!(secret_from(None).is_none());
        assert!(secret_from(Some(OsStr::new(&k[..62]))).is_none());
        assert!(secret_from(Some(OsStr::new(&format!("{k}0")))).is_none());
        assert!(secret_from(Some(OsStr::new(&k.replace('0', "g")))).is_none());
        assert!(secret_from(Some(OsStr::new(&k.replace('0', "+")))).is_none());
    }

    #[test]
    fn on_by_default_for_x64_in_an_environment_only() {
        use std::ffi::OsStr;
        let set = |v: &str| setting_from(Some(OsStr::new(v)));
        // unset or empty: the default (x64 in an environment: load; i386 or no environment: off)
        assert_eq!(setting_from(None), None);
        assert_eq!(set(""), None);
        assert_eq!(default_mode(false, true, false), Mode::Load);
        assert_eq!(default_mode(true, true, false), Mode::Off);
        assert_eq!(default_mode(false, false, false), Mode::Off);
        assert_eq!(default_mode(true, false, false), Mode::Off);
        // ahead-of-time translation on: i386 in an environment loads too, nothing outside one
        assert_eq!(default_mode(true, true, true), Mode::Load);
        assert_eq!(default_mode(false, true, true), Mode::Load);
        assert_eq!(default_mode(true, false, true), Mode::Off);
        // explicit values win for both widths; 0 and unknown values are off
        assert_eq!(set("0"), Some(Mode::Off));
        assert_eq!(set("off"), Some(Mode::Off));
        assert_eq!(set("yes"), Some(Mode::Off));
        assert_eq!(set("1"), Some(Mode::Load));
        assert_eq!(set("load"), Some(Mode::Load));
        assert_eq!(set("save"), Some(Mode::Save));
        assert_eq!(set("verify"), Some(Mode::Verify));
    }

    #[test]
    fn codegen_key_depends_on_the_config() {
        let c = Config::default();
        let d = Config {
            bits32: true,
            ..Config::default()
        };
        // `x64_flags_calls` changes which flag stores x64 blocks keep
        let e = Config {
            x64_flags_calls: false,
            ..Config::default()
        };
        // XPERF-AVX's VMMATE_X86_AVXQ levers each shape the code
        let fa = Config {
            avxq: super::super::AVXQ_FORMS,
            ..Config::default()
        };
        let g = Config {
            avxq: super::super::AVXQ_ALL,
            ..Config::default()
        };
        assert_eq!(codegen_key(&c), codegen_key(&c));
        assert_ne!(codegen_key(&c), codegen_key(&d));
        assert_ne!(codegen_key(&c), codegen_key(&e));
        // audit F3's switch changes which flag stores every block keeps
        let f = Config {
            fault_flags: true,
            ..Config::default()
        };
        assert_ne!(codegen_key(&c), codegen_key(&f));
        // XPERF-T2I386's switch changes 32-bit self-loops (their back edge becomes a link slot)
        let t2 = Config {
            bits32: true,
            tier2: 32,
            ..Config::default()
        };
        let t2i = Config {
            tier2_i386: true,
            ..t2
        };
        assert_ne!(codegen_key(&t2), codegen_key(&t2i));
        assert_ne!(codegen_key(&c), codegen_key(&fa));
        assert_ne!(codegen_key(&fa), codegen_key(&g));
        // XPERF-MMXLAZY's switch drops the MMX writes' doubles and adds the x87 prologue check
        let ml = Config {
            mmx_lazy: true,
            ..Config::default()
        };
        assert_ne!(codegen_key(&c), codegen_key(&ml));
        // XPERF-FLAGINL's switch changes flag code
        let fi = Config {
            flag_inline: true,
            ..Config::default()
        };
        assert_ne!(codegen_key(&c), codegen_key(&fi));
        // XLAT-2X PUSHIDX's switch changes PUSH/POP code
        let pi = Config {
            push_index: true,
            ..Config::default()
        };
        assert_ne!(codegen_key(&c), codegen_key(&pi));
        // XLAT-2X SHUF1's switch changes shuffle and aligned-access code
        let s1 = Config {
            shuf_single: true,
            ..Config::default()
        };
        assert_ne!(codegen_key(&c), codegen_key(&s1));
        // NAN-HW (VMMATE_X86_NAN_HW) clears exact_nan under hardware TSO: no NaN
        // checks, so another key, for x64 and i386 alike
        for bits32 in [false, true] {
            let hw = Config {
                bits32,
                tso: super::super::Tso::Hardware,
                ..Config::default()
            };
            let nh = Config {
                exact_nan: false,
                ..hw
            };
            assert_ne!(codegen_key(&hw), codegen_key(&nh), "bits32 {bits32}");
        }
        // FLAGX's switch changes which flag records stay pending
        let fx = Config {
            flagx: true,
            ..Config::default()
        };
        assert_ne!(codegen_key(&c), codegen_key(&fx));
        // NZCV-CARRIER's switch changes the flag contract at every block edge
        let nc = Config {
            nzcv_carrier: true,
            ..Config::default()
        };
        assert_ne!(codegen_key(&c), codegen_key(&nc));
        // OPT-X64 B2.1 / unit_heat: units are never persisted, so canonical() resets both and
        // codegen_key stays invariant across toggles.
        let uf2 = Config {
            unit_flags2: true,
            unit_heat: crate::jit::UNIT_HEAT_DEFAULT,
            ..Config::default()
        };
        assert_eq!(codegen_key(&c), codegen_key(&uf2));
        // OPT-X64 CARRIER_DYN_EXT changes carrier_dynamic only with NZCV-CARRIER on
        let cde = Config {
            carrier_dyn_ext: true,
            ..nc
        };
        assert_ne!(codegen_key(&nc), codegen_key(&cde));
        let off_cde = Config {
            carrier_dyn_ext: true,
            ..Config::default()
        };
        assert_eq!(codegen_key(&c), codegen_key(&off_cde));
        // OPT-X64 CARRIER_EDGE_TRIM changes carrier edges only with NZCV-CARRIER on
        let cet = Config {
            carrier_edge_trim: true,
            ..nc
        };
        assert_ne!(codegen_key(&nc), codegen_key(&cet));
        let off_cet = Config {
            carrier_edge_trim: true,
            ..Config::default()
        };
        assert_eq!(codegen_key(&c), codegen_key(&off_cet));
        // OPT-X64 MADDKEEP's switch changes PMADDUBSW code
        let mk = Config {
            maddubs_keep: true,
            ..Config::default()
        };
        assert_ne!(codegen_key(&c), codegen_key(&mk));
        // OPT-X64 REPCHUNK's switch changes REP MOVS / STOS code
        let rc = Config {
            rep_chunk: true,
            ..Config::default()
        };
        assert_ne!(codegen_key(&c), codegen_key(&rc));
        // OPT-X64 MMXV's switch changes MMX code
        let mv = Config {
            mmxv: true,
            ..Config::default()
        };
        assert_ne!(codegen_key(&c), codegen_key(&mv));
        // OPT-X64 SHUF2's switch changes two-source SHUFPS code
        let s2 = Config {
            shuf_two: true,
            ..Config::default()
        };
        assert_ne!(codegen_key(&c), codegen_key(&s2));
        // OPT-X64 BLENDM's and INTFAST's switches change blend, count and DIV code
        for f in [
            Config {
                blend_mask: true,
                ..Config::default()
            },
            Config {
                int_fast: true,
                ..Config::default()
            },
            // ZEROIDIOM's switch changes XOR/SUB r,r and PXOR x,x code
            Config {
                zero_idiom: true,
                ..Config::default()
            },
        ] {
            assert_ne!(codegen_key(&c), codegen_key(&f));
        }
        // OPT-REPSTR REPBULK's switch changes REP MOVS / STOS code
        let rb = Config {
            rep_bulk: true,
            ..Config::default()
        };
        assert_ne!(codegen_key(&c), codegen_key(&rb));
        // OPT-NANACC2's switch changes deferred runs' code and their table
        let na = Config {
            nan_acc2: true,
            ..Config::default()
        };
        assert_ne!(codegen_key(&c), codegen_key(&na));
        // OPT-X64 MMXWB's switch changes MMX code too
        let mw = Config {
            mmxv: true,
            mmxwb: true,
            ..Config::default()
        };
        assert_ne!(codegen_key(&mv), codegen_key(&mw));
        // OPT-X64 MMXWARM's switch changes MMX loops' back edges
        let warm = Config {
            mmx_warm: true,
            ..Config::default()
        };
        assert_ne!(codegen_key(&Config::default()), codegen_key(&warm));
        // OPT-X64 MMXR's too
        let mr = Config { mmxr: true, ..mw };
        assert_ne!(codegen_key(&mw), codegen_key(&mr));
        // OPT-X64 MMXLOOP's too
        let ml = Config {
            mmx_loop: true,
            mmx_warm: true,
            ..mr
        };
        assert_ne!(
            codegen_key(&Config {
                mmx_warm: true,
                ..mr
            }),
            codegen_key(&ml)
        );
        // OPT-X64 S1 VRA's switch changes YCache pool allocation
        let vr = Config { vra: true, ..c };
        assert_ne!(codegen_key(&c), codegen_key(&vr));
        // SPLIT-ASYM's switch changes the stubs' DMBs on returns from native code
        let sa = Config {
            split_asym: true,
            ..Config::default()
        };
        assert_ne!(codegen_key(&c), codegen_key(&sa));
        // XPERF-CC128's switch changes only the code cache's size: the same records serve both
        let cc = Config {
            cc128: true,
            ..Config::default()
        };
        assert_eq!(codegen_key(&c), codegen_key(&cc));
        // RING-KEEP's switch only picks where a run's ring cursor starts: the same records
        let rk = Config {
            ring_keep: true,
            ..Config::default()
        };
        assert_eq!(codegen_key(&c), codegen_key(&rk));
        // XPERF-ADDR32FOLD's switch changes i386 addressing (and is set only with its guard)
        let b32 = Config {
            bits32: true,
            ..Config::default()
        };
        let af = Config {
            addr32_fold: true,
            ..b32
        };
        assert_ne!(codegen_key(&b32), codegen_key(&af));
        // ADDR32CARRY's switch changes i386 addressing too
        let ac = Config {
            addr32_carry: true,
            ..af
        };
        assert_ne!(codegen_key(&af), codegen_key(&ac));
        // CALLINL's switch and its cap change which calls a block holds inline
        let ci = Config {
            call_inline: true,
            ..Config::default()
        };
        assert_ne!(codegen_key(&c), codegen_key(&ci));
        // i386 translations key on call_inline too
        let ci32 = Config {
            call_inline: true,
            ..b32
        };
        assert_ne!(codegen_key(&b32), codegen_key(&ci32));
        let ci8 = Config {
            call_inline_max: 8,
            ..ci
        };
        assert_ne!(codegen_key(&ci), codegen_key(&ci8));
        let off8 = Config {
            call_inline_max: 8,
            ..Config::default()
        };
        assert_eq!(codegen_key(&c), codegen_key(&off8));
        // and its big-leaf cap, only with the switch
        let big = Config {
            call_inline_big: super::super::CALL_INLINE_BIG,
            ..ci
        };
        assert_ne!(codegen_key(&ci), codegen_key(&big));
        let off_big = Config {
            call_inline_big: super::super::CALL_INLINE_BIG,
            ..Config::default()
        };
        assert_eq!(codegen_key(&c), codegen_key(&off_big));
        // OPT-X64 CALLINL_TAIL: in the key only when call_inline and call_inline_big are on
        let tail = Config {
            call_inline_tail: true,
            ..big
        };
        assert_ne!(codegen_key(&big), codegen_key(&tail));
        let off_tail = Config {
            call_inline_tail: true,
            ..ci
        };
        assert_eq!(codegen_key(&ci), codegen_key(&off_tail));
        // OPT-X64 MADDKEEP_WIDE: in the key only when maddubs_keep is on
        let mk = Config {
            maddubs_keep: true,
            ..c
        };
        let mkw = Config {
            maddubs_keep_wide: true,
            ..mk
        };
        assert_ne!(codegen_key(&mk), codegen_key(&mkw));
        let off_mkw = Config {
            maddubs_keep_wide: true,
            ..c
        };
        assert_eq!(codegen_key(&c), codegen_key(&off_mkw));
        // OPT-X64 AVX2_FAST: in the codegen key
        let af = Config {
            avx2_fast: true,
            ..c
        };
        assert_ne!(codegen_key(&c), codegen_key(&af));
        // OPT-X64 SAVECF_STUB: in the codegen key
        let sc = Config {
            save_cf_stub: true,
            ..c
        };
        assert_ne!(codegen_key(&c), codegen_key(&sc));
        // CALLINL-U's and CALLINL-X87's switches are in the key too
        for s in [
            Config {
                call_inline_unit: true,
                ..Config::default()
            },
            Config {
                call_inline_x87: true,
                ..Config::default()
            },
            // HOT-TIER stage B's: its counters are in the code
            Config {
                tier2_func: true,
                ..Config::default()
            },
        ] {
            assert_ne!(codegen_key(&c), codegen_key(&s));
        }
        // (its threshold and invocation count are not: they shape no word)
        let hot = Config {
            t2func_hot: 7,
            t2func_k: 3,
            ..Config::default()
        };
        assert_eq!(codegen_key(&c), codegen_key(&hot));
        // SIMDLOWER changes RCP/RSQRT's code and bits
        let sl = Config {
            simd_lower: true,
            ..Config::default()
        };
        assert_ne!(codegen_key(&c), codegen_key(&sl));
        assert_ne!(build_id(), [0; 16]);
    }

    /// TIER3 option A (jit/unitrt.rs): the cache keys the canonical Config, so each tier-3
    /// switch leaves the key as it is with all four off (a warm start with FUNC on finds the
    /// records the ahead worker made, and FUNC off finds them too), and the rest of the Config
    /// still counts.
    #[test]
    fn codegen_key_is_the_canonical_configs() {
        let off = Config {
            statemap: false,
            flags2: false,
            ywb: false,
            unit_cap: 0,
            ..Config::default()
        };
        let on = [
            Config {
                statemap: true,
                ..off
            },
            Config {
                statemap: true,
                flags2: true,
                ywb: true,
                ..off
            },
            Config {
                unit_cap: super::super::UNIT_CAP_DEFAULT,
                ..off
            },
            Config {
                statemap: true,
                xlate_pool: false,
                xlate_jcc: false,
                ..off
            },
        ];
        for c in on {
            assert_eq!(codegen_key(&c), codegen_key(&off), "{c:?}");
            assert_ne!(
                codegen_key(&Config { bits32: true, ..c }),
                codegen_key(&off),
                "{c:?}"
            );
        }
    }

    /// Audit B4: every host feature an emitter tests is in the key, so the 32 feature sets
    /// have 32 keys (an M1 without ECV never opens the directory an M2 wrote; FEAT_AFP,
    /// splits M4+ from M1-M3), and the key in use is this host's.
    #[test]
    fn codegen_key_depends_on_the_host_features() {
        let c = Config::default();
        let sets: Vec<crate::jit::HostFeatures> = (0..32)
            .map(|k| crate::jit::HostFeatures {
                ecv: k & 1 != 0,
                aes: k & 2 != 0,
                pmull: k & 4 != 0,
                frintts: k & 8 != 0,
                afp: k & 16 != 0,
            })
            .collect();
        let keys: std::collections::HashSet<[u8; 16]> =
            sets.iter().map(|&h| codegen_key_for(&c, h, 0)).collect();
        assert_eq!(keys.len(), 32);
        // (the stubs' trap enables are in it too: this host's under fp_exceptions, on by default)
        let hw = if c.fp_exceptions == crate::fpx::Switch::On {
            crate::jit::hw_enables()
        } else {
            0
        };
        assert_eq!(
            codegen_key(&c),
            codegen_key_for(&c, crate::jit::host_features(), hw)
        );
        // a file written under one set is refused by the other's key (what a load does first)
        let dir = std::env::temp_dir().join(format!("vmm-tckey-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        let id = ImageId {
            stamp: 1,
            size: 0x2000,
            checksum: 3,
            base: 0x1_4000_0000,
        };
        let secret = [0x5e; 32];
        let (m1, m2) = (
            codegen_key_for(&c, sets[6], 0),
            codegen_key_for(&c, sets[7], 0),
        );
        let path = dir.join(id.file_name());
        let body = [0u8; 64];
        tcfile::write7(
            &path,
            &m2,
            &id,
            &secret,
            None,
            &mut vec![(0x1000, &body[..])],
        )
        .expect("written");
        assert!(tcfile::File::open7(&path, &m2, &id, &secret, false).is_ok());
        assert!(tcfile::File::open7(&path, &m1, &id, &secret, false).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Audit D4, F3 and B5: a cache written with VMMATE_X86_FP_EXCEPTIONS off is refused with
    /// it at 1 or interp, one written with VMMATE_X86_FAULT_FLAGS or
    /// VMMATE_X86_SPLIT_LOCK_EXACT at its default is refused with it flipped, and the other way
    /// round; under fp_exceptions at 1 so is a cache written
    /// where the stubs armed other trap enables (the x87 zones' code differs).
    #[test]
    fn a_cache_is_not_loaded_across_the_fault_switches() {
        use crate::fpx::Switch;
        let c = Config {
            fp_exceptions: Switch::Off,
            ..Config::default()
        };
        let host = crate::jit::host_features();
        let all = crate::fpx::FPCR_IOE | crate::fpx::FPCR_DZE | crate::fpx::FPCR_OFE;
        let on = |s: Switch| Config {
            fp_exceptions: s,
            ..c
        };
        let pairs = [
            ("fp_exceptions 1", (c, 0), (on(Switch::On), all)),
            ("fp_exceptions 1, no enables", (c, 0), (on(Switch::On), 0)),
            ("fp_exceptions interp", (c, 0), (on(Switch::Interp), 0)),
            (
                "fp_exceptions 1 vs interp",
                (on(Switch::Interp), 0),
                (on(Switch::On), 0),
            ),
            (
                "fp_exceptions 1, enables",
                (on(Switch::On), 0),
                (on(Switch::On), all),
            ),
            (
                "fault_flags",
                (c, 0),
                (
                    Config {
                        fault_flags: !c.fault_flags,
                        ..c
                    },
                    0,
                ),
            ),
            (
                "split_lock_exact",
                (c, 0),
                (
                    Config {
                        split_lock_exact: !c.split_lock_exact,
                        ..c
                    },
                    0,
                ),
            ),
        ];
        let dir = std::env::temp_dir().join(format!("vmm-tcsw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        let id = ImageId {
            stamp: 2,
            size: 0x2000,
            checksum: 5,
            base: 0x1_4000_0000,
        };
        let secret = [0x5e; 32];
        let body = [0u8; 64];
        let mut bad = Vec::new();
        for (what, (a, ha), (b, hb)) in pairs {
            let (ka, kb) = (codegen_key_for(&a, host, ha), codegen_key_for(&b, host, hb));
            for (from, to, dir_) in [(ka, kb, "off -> on"), (kb, ka, "on -> off")] {
                let path = dir.join(id.file_name());
                let _ = std::fs::remove_file(&path);
                tcfile::write7(
                    &path,
                    &from,
                    &id,
                    &secret,
                    None,
                    &mut vec![(0x1000, &body[..])],
                )
                .expect("written");
                if tcfile::File::open7(&path, &from, &id, &secret, false).is_err() {
                    bad.push(format!("{what} {dir_}: not loaded under its own key"));
                }
                if tcfile::File::open7(&path, &to, &id, &secret, false).is_ok() {
                    bad.push(format!("{what} {dir_}: loaded under the other key"));
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    #[test]
    fn image_granules_are_forgotten() {
        // a fake PE image in our own memory, 64 KiB aligned
        let layout = std::alloc::Layout::from_size_align(0x30000, 0x10000).unwrap();
        // SAFETY: freshly allocated, freed below.
        let p = unsafe { std::alloc::alloc_zeroed(layout) };
        let base = p as u64;
        // SAFETY: inside the allocation.
        unsafe {
            *p = b'M';
            *p.add(1) = b'Z';
            *(p.add(60) as *mut u32) = 0x80;
            let pe = p.add(0x80);
            pe.copy_from([b'P', b'E', 0, 0].as_ptr(), 4);
            *(pe.add(8) as *mut u32) = 0x1234;
            *(pe.add(24) as *mut u16) = 0x20b;
            *(pe.add(24 + 24) as *mut u64) = base;
            *(pe.add(24 + 56) as *mut u32) = 0x20000;
        }
        let mut im = Images::default();
        let i = im.of(base + 0x1_2345).expect("image");
        assert_eq!(
            (i.id.base, i.id.stamp, i.end, i.rebased),
            (base, 0x1234, base + 0x20000, false)
        );
        assert!(im.of(base + 0x2_0000).is_none_or(|i| i.id.base != base));
        im.forget(base + 0x1_0000, 1);
        assert!(!im.granules.contains_key(&(base >> 16)));
        // SAFETY: as allocated above.
        unsafe { std::alloc::dealloc(p, layout) };
    }

    /// A scan that runs out of granules before the header memoizes nothing: a later scan with
    /// a larger budget, or from nearer the header, still finds the image.
    #[test]
    fn a_scan_out_of_granules_memoizes_nothing() {
        // a fake PE image of 8 granules in our own memory, 64 KiB aligned
        let layout = std::alloc::Layout::from_size_align(0x80000, 0x10000).unwrap();
        // SAFETY: freshly allocated, freed below.
        let p = unsafe { std::alloc::alloc_zeroed(layout) };
        let base = p as u64;
        // SAFETY: inside the allocation.
        unsafe {
            *p = b'M';
            *p.add(1) = b'Z';
            *(p.add(60) as *mut u32) = 0x80;
            let pe = p.add(0x80);
            pe.copy_from([b'P', b'E', 0, 0].as_ptr(), 4);
            *(pe.add(24) as *mut u16) = 0x20b;
            *(pe.add(24 + 24) as *mut u64) = base;
            *(pe.add(24 + 56) as *mut u32) = 0x80000;
            *(pe.add(24 + 60) as *mut u32) = 0x400;
        }
        let mut im = Images::default();
        let top = base + 0x7_0010;
        assert!(
            im.of_within(top, 4).is_none(),
            "the header is 8 granules down"
        );
        assert!(
            im.granules.is_empty(),
            "an exhausted scan memoized {:?}",
            im.granules.keys()
        );
        assert_eq!(
            im.of_within(base + 0x5_0000, 8).map(|i| i.id.base),
            Some(base)
        );
        assert_eq!(im.of_within(top, 4).map(|i| i.id.base), Some(base));
        // SAFETY: as allocated above.
        unsafe { std::alloc::dealloc(p, layout) };
    }

    /// J2b review fix: `tc::rebuild` must reconstruct the exact same `bcond_slots` as fresh
    /// translation (`Tr::slot_bcond`), ignoring `B.NV` (`Tr::split_tail`'s `lock_faultsplit`
    /// marker, cond 0xf) and `B.AL` (cond 0xe) even when they jump directly to a fall-through
    /// exit slot, while still recording real conditional `B.cond` (`cond < 0xe`) exits.
    #[test]
    fn rebuild_bcond_slots_ignores_b_nv_and_b_al() {
        let roundtrip = |cfg: Config, bytes: &[u8]| -> (translate::Out, translate::Out) {
            let mut jit = super::super::Jit::new(cfg);
            let rip = bytes.as_ptr() as u64;
            jit.add_exit(rip + bytes.len() as u64);
            let fresh = super::super::translate::translate(&mut jit, rip).expect("translate");
            let b = tcfile::BlockIn {
                rva: 0,
                ninsts: fresh.ninsts as u16,
                nhelpers: fresh.nhelpers as u16,
                body: fresh.body,
                limited: false,
                hash: fresh.hash,
                guest_lo: fresh.guest_lo,
                guest_end: fresh.guest_end,
                heap: 0,
                code: &fresh.code,
                relocs: &[],
                hrelocs: &[],
                grelocs: &[],
                bound: rip,
                bounds: &fresh.bounds,
                deps: &fresh.deps,
                ec: &[],
                slots: &fresh.slots,
                ics: &fresh.ics,
                conts: &fresh.conts,
                digests: &[],
                runs: &[(rip, bytes.len() as u32)],
            };
            let mut buf = Vec::new();
            assert!(tcfile::encode_block(
                &mut buf,
                &b,
                super::super::NSTUBS as u8,
                |dst, a| {
                    let off = (a - rip) as usize;
                    dst.copy_from_slice(&bytes[off..off + dst.len()]);
                    true
                }
            ));
            let rec = tcfile::Record::owned(0, buf);
            let view = rec
                .view(super::super::NSTUBS as u8)
                .and_then(|v| v.at(rip))
                .expect("view");
            let rebuilt = rebuild(&view, &[], &jit.stubs.list());
            (fresh, rebuilt)
        };

        // Helper: decode B.cond / B.AL / B.NV target byte offset from word `w` at `from`.
        let branch_target = |w: u32, from: usize| -> Option<(u32, usize)> {
            if w & 0xff00_0010 != 0x5400_0000 {
                return None;
            }
            let off = (((w >> 5) & 0x7ffff) << 13) as i32 >> 11;
            Some((w & 0xf, (from as i64 + off as i64) as usize))
        };

        // Case 1: `lock add dword ptr [rbx], eax` as the last instruction before a fall-through
        // slot under `lock_faultsplit: true` -> `Tr::split_tail` emits `B.NV` (cond 0xf) directly
        // targeting the fall-through slot.
        let lock_add: [u8; 3] = [0xf0, 0x01, 0x03];
        let cfg_nv = Config {
            lock_inline: true,
            lock_faultsplit: true,
            unit_cap: 0,
            ..Config::default()
        };
        let (fresh_nv, rebuilt_nv) = roundtrip(cfg_nv, &lock_add);
        let slot_nv = fresh_nv.slots[0].0 as usize;
        // (a forced lever such as nzcv_carrier puts exit words between the B.NV and the slot)
        let forced = std::env::var_os("VMMATE_X86_LEVERS_FORCE").is_some();
        assert!(
            forced
                || fresh_nv
                    .code
                    .iter()
                    .enumerate()
                    .any(|(i, &w)| branch_target(w, i * 4) == Some((0xf, slot_nv))),
            "expected split_tail B.NV targeting fall-through slot {slot_nv} in {:x?}",
            fresh_nv.code
        );
        assert!(fresh_nv.bcond_slots.is_empty());
        assert_eq!(
            rebuilt_nv.bcond_slots, fresh_nv.bcond_slots,
            "tc::rebuild must not record split_tail's B.NV marker as a bcond_slot"
        );

        // Case 2: same `lock add` with `lock_faultsplit: false` -> inline fast path skips the
        // split-lock helper with `B.AL` (cond 0xe) directly targeting the fall-through slot.
        let cfg_al = Config {
            lock_inline: true,
            lock_faultsplit: false,
            unit_cap: 0,
            ..Config::default()
        };
        let (fresh_al, rebuilt_al) = roundtrip(cfg_al, &lock_add);
        let slot_al = fresh_al.slots[0].0 as usize;
        assert!(
            forced
                || fresh_al
                    .code
                    .iter()
                    .enumerate()
                    .any(|(i, &w)| branch_target(w, i * 4) == Some((0xe, slot_al))),
            "expected B.AL targeting fall-through slot {slot_al} in {:x?}",
            fresh_al.code
        );
        assert!(fresh_al.bcond_slots.is_empty());
        assert_eq!(
            rebuilt_al.bcond_slots, fresh_al.bcond_slots,
            "tc::rebuild must not record B.AL as a bcond_slot"
        );

        // Case 3: real conditional Jcc (`cmp eax, 0; jz +0x10`) -> rebuilt bcond_slots must still
        // match the non-empty fresh set.
        let mut jcc_buf = [0x90u8; 32];
        jcc_buf[..5].copy_from_slice(&[0x83, 0xf8, 0x00, 0x74, 0x10]);
        let cfg_jcc = Config {
            unit_cap: 0,
            fallsb: false,
            bcond_exact: true,
            ..Config::default()
        };
        let (fresh_jcc, rebuilt_jcc) = roundtrip(cfg_jcc, &jcc_buf[..5]);
        assert!(
            !fresh_jcc.bcond_slots.is_empty(),
            "expected conditional B.cond slot for cmp; jz"
        );
        assert_eq!(rebuilt_jcc.bcond_slots, fresh_jcc.bcond_slots);
    }

    /// J3b (`ic_miss_trim`) & J4 (`ic_callinl`): `codegen_key` must vary with `ic_miss_trim`
    /// (changes `ic_tails` words) and stay invariant with `ic_callinl` (canonical blocks never
    /// inline speculative IC targets); `tc::rebuild` must reconstruct `ic_skips` identically to
    /// fresh translation for both `ic_miss_trim: true` and `false`.
    #[test]
    fn rebuild_ic_skips_and_codegen_key() {
        let base = Config::default();
        assert_ne!(
            codegen_key(&base),
            codegen_key(&Config {
                ic_miss_trim: true,
                ..base
            }),
            "ic_miss_trim shapes ic_tails words and must change codegen_key"
        );
        assert_eq!(
            codegen_key(&base),
            codegen_key(&Config {
                ic_callinl: true,
                ..base
            }),
            "ic_callinl never shapes canonical TC blocks"
        );
        assert_eq!(
            codegen_key(&base),
            codegen_key(&Config {
                ic_callinl_deopt: 0,
                ..base
            }),
            "ic_callinl_deopt never shapes canonical TC blocks"
        );
        assert_eq!(
            codegen_key(&base),
            codegen_key(&Config {
                ic_callinl_deopt: 128,
                ..base
            }),
            "ic_callinl_deopt threshold never shapes canonical TC blocks"
        );

        // `call rax; ret` (ff d0 c3) and `jmp rax` (ff e0)
        for code_bytes in [&[0xffu8, 0xd0, 0xc3][..], &[0xffu8, 0xe0][..]] {
            for trim in [false, true] {
                let mut jit = super::super::Jit::new(Config {
                    ic_calls: true,
                    ic_jumps: true,
                    ic_miss_trim: trim,
                    link: true,
                    unit_cap: 0,
                    ..Config::default()
                });
                let rip = code_bytes.as_ptr() as u64;
                jit.add_exit(rip + code_bytes.len() as u64);
                let fresh =
                    super::super::translate::translate(&mut jit, rip).expect("translate ic block");
                assert_eq!(fresh.ics.len(), 1);
                assert_eq!(fresh.ic_skips.len(), usize::from(trim));
                let relocs: Vec<(u32, bool, u8)> = fresh
                    .relocs
                    .iter()
                    .map(|&(off, bl, addr)| {
                        let id = jit
                            .stubs
                            .list()
                            .iter()
                            .position(|&s| s == addr)
                            .expect("stub id") as u8;
                        (off, bl, id)
                    })
                    .collect();
                let b = tcfile::BlockIn {
                    rva: 0,
                    ninsts: fresh.ninsts as u16,
                    nhelpers: fresh.nhelpers as u16,
                    body: fresh.body,
                    limited: false,
                    hash: fresh.hash,
                    guest_lo: fresh.guest_lo,
                    guest_end: fresh.guest_end,
                    heap: 0,
                    code: &fresh.code,
                    relocs: &relocs,
                    hrelocs: &[],
                    grelocs: &[],
                    bound: rip,
                    bounds: &fresh.bounds,
                    deps: &fresh.deps,
                    ec: &[],
                    slots: &fresh.slots,
                    ics: &fresh.ics,
                    conts: &fresh.conts,
                    digests: &[],
                    runs: &[(rip, code_bytes.len() as u32)],
                };
                let mut buf = Vec::new();
                assert!(tcfile::encode_block(
                    &mut buf,
                    &b,
                    super::super::NSTUBS as u8,
                    |dst, a| {
                        let off = (a - rip) as usize;
                        dst.copy_from_slice(&code_bytes[off..off + dst.len()]);
                        true
                    }
                ));
                let rec = tcfile::Record::owned(0, buf);
                let view = rec
                    .view(super::super::NSTUBS as u8)
                    .and_then(|v| v.at(rip))
                    .expect("view");
                let rebuilt = rebuild(&view, &[], &jit.stubs.list());
                assert_eq!(
                    rebuilt.ic_skips, fresh.ic_skips,
                    "tc::rebuild ic_skips mismatch for trim={trim}"
                );
            }
        }
    }

    /// Under STABLEKEY, a build_id change keeps the key; with STABLEKEY off, the key
    /// equals today's legacy build-id key byte for byte and changes when build_id changes; the
    /// two domains never collide; rmw_pend, test-hooks and emitter_fp all change the stable key.
    #[test]
    fn stable_key_invariants() {
        let c = Config::default();
        let host = crate::jit::host_features();
        let bid1 = [0x11u8; 16];
        let bid2 = [0x22u8; 16];

        // Legacy (STABLEKEY off): build_id change changes key; matches literal pre-change
        // format+SipHash golden vector independently for fixed Config, host, hw and build_id.
        let fixed_host = crate::jit::HostFeatures {
            ecv: true,
            aes: true,
            pmull: true,
            frintts: true,
            afp: false,
        };
        let fixed_hw = 0x1234_5678u32;
        let golden_parts = format!(
            "{:?}|{:x?}|v{}|slots{}|data{}|faults{}|page{}|dbg{}|pic2|ics1|conts1|{:?}|nds{}|hw{:x}",
            c,
            bid1,
            format(),
            crate::jit::HostSlot::COUNT,
            crate::jit::data::SIZE,
            crate::jit::fault::guest_faults_on(),
            crate::jit::smc::page_size(),
            cfg!(debug_assertions),
            fixed_host,
            crate::jit::translate::defer::max_saves(),
            fixed_hw
        );
        let mut golden = [0u8; 16];
        for (i, half) in golden.chunks_mut(8).enumerate() {
            use std::hash::{Hash, Hasher};
            #[allow(
                deprecated,
                reason = "pinning pre-change SipHasher golden vector independently"
            )]
            let mut h = std::hash::SipHasher::new_with_keys(0x6d76_6d78_7463 + i as u64, 0x2);
            golden_parts.hash(&mut h);
            half.copy_from_slice(&h.finish().to_le_bytes());
        }
        assert_eq!(
            codegen_key_with(&c, fixed_host, fixed_hw, false, bid1, "deadbeef", true),
            golden,
            "legacy key must match independent pre-change golden vector"
        );
        assert_eq!(
            codegen_key_with(&c, fixed_host, fixed_hw, false, bid1, "00000000", false),
            golden,
            "legacy key must ignore emitter_fp and test_hooks"
        );

        let leg1 = codegen_key_with(&c, host, 0, false, bid1, EMITTER_FP, true);
        let leg2 = codegen_key_with(&c, host, 0, false, bid2, EMITTER_FP, true);
        assert_ne!(leg1, leg2, "legacy key must track build_id");

        // Stable (STABLEKEY on): build_id change keeps the key; disjoint domain from legacy.
        let sk1 = codegen_key_with(&c, host, 0, true, bid1, EMITTER_FP, true);
        let sk2 = codegen_key_with(&c, host, 0, true, bid2, EMITTER_FP, true);
        assert_eq!(sk1, sk2, "stable key must survive build_id change");
        assert_ne!(sk1, leg1, "stable key and legacy key must never collide");

        // rmw_pend flip changes the stable key (no extra Config canonicalisation).
        let rmw = Config {
            rmw_pend: !c.rmw_pend,
            ..c
        };
        let sk_rmw = codegen_key_with(&rmw, host, 0, true, bid1, EMITTER_FP, true);
        assert_ne!(sk1, sk_rmw, "rmw_pend flip must change stable key");

        // cfg!(feature = "test-hooks") is carried in the runtime key.
        let sk_no_th = codegen_key_with(&c, host, 0, true, bid1, EMITTER_FP, false);
        assert_ne!(sk1, sk_no_th, "test-hooks flag must change stable key");

        // Emitter fingerprint change changes the stable key.
        let mut other_fp = EMITTER_FP.to_string();
        let first = if other_fp.starts_with('0') { "1" } else { "0" };
        other_fp.replace_range(0..1, first);
        let sk_fp = codegen_key_with(&c, host, 0, true, bid1, &other_fp, true);
        assert_ne!(
            sk1, sk_fp,
            "emitter fingerprint change must change stable key"
        );

        // Switch parser: default off, exact "1" turns it on.
        use std::ffi::OsStr;
        assert!(!stable_key_from(None));
        assert!(!stable_key_from(Some(OsStr::new("0"))));
        assert!(!stable_key_from(Some(OsStr::new(""))));
        assert!(stable_key_from(Some(OsStr::new("1"))));

        // Thread-local build_id override hook simulates an unrelated-crate rebuild.
        #[cfg(feature = "test-hooks")]
        {
            test_set_stable_key(Some(true));
            test_set_build_id(Some(bid1));
            let a = codegen_key(&c);
            test_set_build_id(Some(bid2));
            let b = codegen_key(&c);
            assert_eq!(a, b, "STABLEKEY=1 must keep key across overridden build_id");

            test_set_stable_key(Some(false));
            test_set_build_id(Some(bid1));
            let la = codegen_key(&c);
            test_set_build_id(Some(bid2));
            let lb = codegen_key(&c);
            assert_ne!(
                la, lb,
                "STABLEKEY=0 must change key across overridden build_id"
            );
            assert_ne!(a, la, "stable and legacy keys must never collide");

            test_set_build_id(None);
            test_set_stable_key(None);
        }
    }

    /// Build.rs emitter fingerprint tracks source bytes, CARGO_FEATURE_*, rustc -vV,
    /// OPT_LEVEL, PROFILE, target features, LTO, and PGO-on/off, while ignoring PGO profdata path.
    #[test]
    fn emitter_fingerprint_tracks_features_and_profile_flags() {
        use super::super::tc_fp::{BuildEnv, compute_hex32};

        assert_eq!(EMITTER_FP.len(), 32);
        assert!(
            EMITTER_FP
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );

        let base_files: &[(&str, &[u8])] = &[
            ("crates/vmmate-x86/src/jit/tc.rs", b"fn a() {}"),
            ("crates/vmmate-hostcaps/src/lib.rs", b"pub fn h() {}"),
        ];
        let base_cfgs: &[(&str, &str)] = &[
            ("CARGO_CFG_PANIC", "abort"),
            ("CARGO_CFG_TARGET_ARCH", "aarch64"),
            ("CARGO_CFG_TARGET_FEATURE", "lse,neon"),
            ("CARGO_CFG_TARGET_OS", "macos"),
            ("CARGO_CFG_TARGET_VENDOR", "apple"),
        ];
        let base_env = BuildEnv {
            rustc_vv: "rustc 1.99.0",
            opt_level: "3",
            profile: "release",
            debug: "false",
            target: "aarch64-apple-darwin",
            encoded_rustflags: "-C\x1flto=fat\x1f-Cprofile-use=/tmp/run1/p.profdata\x1f-Cllvm-args=-no-pgo-warn-mismatch",
            cfgs: base_cfgs,
            features: &[],
        };
        let fp0 = compute_hex32(base_files, &base_env);
        assert_eq!(fp0.len(), 32);

        // Changing only the profdata path keeps the fingerprint identical.
        let pgo_path2 = BuildEnv {
            encoded_rustflags: "-C\x1flto=fat\x1f-C\x1fprofile-use=/var/other/q.profdata\x1f-Cllvm-args=-no-pgo-warn-mismatch",
            ..base_env
        };
        assert_eq!(fp0, compute_hex32(base_files, &pgo_path2));

        // Turning PGO off changes the fingerprint.
        let no_pgo = BuildEnv {
            encoded_rustflags: "-C\x1flto=fat\x1f-Cllvm-args=-no-pgo-warn-mismatch",
            ..base_env
        };
        assert_ne!(fp0, compute_hex32(base_files, &no_pgo));

        // Changing LTO, OPT_LEVEL, PROFILE, rustc -vV, CARGO_CFG_*, or CARGO_FEATURE_TEST_HOOKS changes it.
        assert_ne!(
            fp0,
            compute_hex32(
                base_files,
                &BuildEnv {
                    encoded_rustflags: "-C\x1flto=thin\x1f-Cprofile-use=/tmp/run1/p.profdata\x1f-Cllvm-args=-no-pgo-warn-mismatch",
                    ..base_env
                }
            )
        );
        assert_ne!(
            fp0,
            compute_hex32(
                base_files,
                &BuildEnv {
                    opt_level: "2",
                    ..base_env
                }
            )
        );
        assert_ne!(
            fp0,
            compute_hex32(
                base_files,
                &BuildEnv {
                    profile: "debug",
                    ..base_env
                }
            )
        );
        assert_ne!(
            fp0,
            compute_hex32(
                base_files,
                &BuildEnv {
                    rustc_vv: "rustc 2.0.0",
                    ..base_env
                }
            )
        );
        assert_ne!(
            fp0,
            compute_hex32(
                base_files,
                &BuildEnv {
                    cfgs: &[
                        ("CARGO_CFG_PANIC", "abort"),
                        ("CARGO_CFG_TARGET_ARCH", "aarch64"),
                        ("CARGO_CFG_TARGET_FEATURE", "lse,neon,aes"),
                        ("CARGO_CFG_TARGET_OS", "macos"),
                        ("CARGO_CFG_TARGET_VENDOR", "apple"),
                    ],
                    ..base_env
                }
            )
        );
        assert_ne!(
            fp0,
            compute_hex32(
                base_files,
                &BuildEnv {
                    features: &[("CARGO_FEATURE_TEST_HOOKS", "1")],
                    ..base_env
                }
            )
        );

        // Changing 1 byte in a path dep changes the fingerprint.
        let dep_changed: &[(&str, &[u8])] = &[
            ("crates/vmmate-x86/src/jit/tc.rs", b"fn a() {}"),
            ("crates/vmmate-hostcaps/src/lib.rs", b"pub fn h() { }"),
        ];
        assert_ne!(fp0, compute_hex32(dep_changed, &base_env));
    }

    /// Under STABLEKEY, native-binding digest uses `stable_id` (inside
    /// `nb.f.map_or`) instead of `f - digest`, so shifting the host function pointer preserves
    /// the digest while different identities or `nb.f == None` still differ.
    #[test]
    fn native_binding_digest_uses_stable_id_under_stablekey() {
        use super::super::native::{Intrinsic, NativeBind, NativeRet};
        unsafe extern "C" fn fn1(
            _: *mut crate::CpuState,
            _: u64,
            _: u64,
            _: u64,
            _: u64,
        ) -> NativeRet {
            NativeRet::ret(1, 0)
        }
        unsafe extern "C" fn fn2(
            _: *mut crate::CpuState,
            _: u64,
            _: u64,
            _: u64,
            _: u64,
        ) -> NativeRet {
            NativeRet::ret(2, 0)
        }
        let id = ImageId {
            stamp: 1,
            size: 0x10000,
            checksum: 0,
            base: 0x1000_0000,
        };
        let im = Image {
            id,
            fid: id,
            bfid: id,
            end: id.base + id.size as u64,
            rebased: false,
        };
        let sid = NativeBind::stable_id_of("provider", "ntdll.dll!RtlTest", 5, 0, false);
        let sid_other = NativeBind::stable_id_of("provider", "ntdll.dll!RtlOther", 5, 0, false);
        assert_ne!(sid, 0);
        assert_ne!(sid, sid_other);

        let make = |f: Option<super::super::native::NativeFn>, stable_id: u64| {
            let mut j = Jit::new(Config::default());
            j.bind_native(
                im.id.base + 0x1000,
                NativeBind {
                    f,
                    ctx: 0,
                    intrinsic: Intrinsic::None,
                    leaf: true,
                    head: 0x1234,
                    keep: u128::MAX,
                    aux: 0,
                    thunk: 0,
                    thunk_expect: 0,
                    stable_id,
                },
            );
            j
        };
        let j1 = make(Some(fn1), sid);
        let j2 = make(Some(fn2), sid);
        let j_other = make(Some(fn2), sid_other);
        let j_none = make(None, sid);
        let j_anon1 = make(Some(fn1), 0);
        let j_anon2 = make(Some(fn2), 0);

        // Legacy (STABLEKEY off): shifted host fn address changes digest (Refuse::Digest).
        assert_ne!(digest_for(&j1, &im, false), digest_for(&j2, &im, false));
        // STABLEKEY on: shifted host fn address with same stable_id keeps digest!
        assert_eq!(digest_for(&j1, &im, true), digest_for(&j2, &im, true));
        // Different binding identity changes digest.
        assert_ne!(digest_for(&j1, &im, true), digest_for(&j_other, &im, true));
        // nb.f == None mixes 0 even if stable_id != 0, so it differs from Some(f).
        assert_ne!(digest_for(&j1, &im, true), digest_for(&j_none, &im, true));
        // Anonymous bindings (stable_id == 0) fall back to function offset.
        assert_ne!(
            digest_for(&j_anon1, &im, true),
            digest_for(&j_anon2, &im, true)
        );
    }

    /// Hotprof cold check mirrors `unfiled_image` (both `bfid` and `fid`
    /// Missing and `!rebased`), so a warm `bfid` image recording a new PIC block (`si.id == fid`)
    /// is never treated as cold and cannot clobber `<shared-fid>.hp`. Also verifies deterministic
    /// lowest-base-first ordering and `MAX_RVAS` capping outside `STATE`.
    #[test]
    fn hotprof_cold_check_skips_warm_bfid_and_orders_deterministically() {
        let base = 0x1_8000_0000u64;
        let id = ImageId {
            stamp: 0x484,
            size: 0x20000,
            checksum: 0x12,
            base,
        };
        let fid = ImageId {
            base: (1u64 << 63) | 0xaaaa,
            ..id
        };
        let bfid = bound_identity(fid, base);
        let im = Image {
            id,
            fid,
            bfid,
            end: base + id.size as u64,
            rebased: false,
        };
        let mut si_pic = SaveImg::new(fid, Some(im), 2);
        si_pic.recs.push((0x1000, 0, 16));
        si_pic.recs.push((0x2000, 16, 16));

        // 1. Neither file looked up yet: NOT cold (mirrors unfiled_image).
        let mut st = State::default();
        assert!(!is_cold_for_hotprof(&st, &si_pic));

        // 2. Only fid Missing (bfid not Missing): NOT cold.
        st.files.insert(fid.base, FileState::Missing(fid));
        assert!(!is_cold_for_hotprof(&st, &si_pic));

        // 3. Warm bfid (Loaded) + Missing fid, recording a PIC block (si.id == fid): NOT cold!
        let root = std::env::temp_dir().join(format!("vmm-tc-warmbfid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let key = [0x42u8; 16];
        let secret = [0x24u8; 32];
        let path = root.join(bfid.file_name());
        let mut recs: Vec<(u32, &[u8])> = vec![(0x1000, b"dummy")];
        assert!(tcfile::write7(&path, &key, &bfid, &secret, None, &mut recs).is_some());
        let loaded = tcfile::File::open7(&path, &key, &bfid, &secret, false).unwrap();
        st.files
            .insert(bfid.base, FileState::Loaded(std::sync::Arc::new(loaded)));
        assert!(
            !is_cold_for_hotprof(&st, &si_pic),
            "warm bfid with missing fid must NOT be treated as cold"
        );
        let _ = std::fs::remove_dir_all(&root);

        // 4. Both bfid and fid Missing, not rebased: cold!
        st.files.insert(bfid.base, FileState::Missing(bfid));
        assert!(is_cold_for_hotprof(&st, &si_pic));

        // 5. Rebased image is never cold.
        let mut si_rebased = SaveImg::new(
            fid,
            Some(Image {
                rebased: true,
                ..im
            }),
            3,
        );
        si_rebased.recs.push((0x1000, 0, 16));
        assert!(!is_cold_for_hotprof(&st, &si_rebased));

        // 6. build_hot_batches orders deterministically (lowest base first, then hot_seq) and
        // caps RVAs at MAX_RVAS.
        let mut si_bfid = SaveImg::new(bfid, Some(im), 1);
        si_bfid.recs.push((0x3000, 0, 16));
        for k in 0..(crate::jit::hotprof::MAX_RVAS as u32 + 50) {
            si_pic.recs.push((0x4000 + k * 4, 0, 4));
        }
        let imgs = vec![si_pic, si_bfid];
        let batches = build_hot_batches(&imgs, &[true, true]);
        assert_eq!(batches.len(), 2);
        // si_bfid had hot_seq=1 < si_pic's hot_seq=2, so it comes first.
        assert_eq!(batches[0].rvas, vec![0x3000]);
        assert_eq!(batches[1].rvas.len(), crate::jit::hotprof::MAX_RVAS);
        assert_eq!(batches[1].rvas[0], 0x1000);
    }
}
